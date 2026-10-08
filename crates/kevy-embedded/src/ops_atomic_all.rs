//! Cross-shard read-modify-write closure:
//! `Store::atomic_all_shards`.
//!
//! `atomic_all_shards(|tx| { ... })` holds a write lock on every
//! shard for the closure body. Operations inside the closure are
//! routed to their owning shards, and AOF writes are batched
//! per-shard with one fsync per shard at commit time.
//!
//! Heavier than [`Store::atomic`](crate::Store::atomic): every
//! reader and writer on the affected shards blocks until the
//! closure returns. Use it only when the closure genuinely needs
//! more than one shard and atomicity across them is required.

use crate::KevyResult;
use std::sync::RwLockWriteGuard;

use crate::shard::shard_idx;
use crate::store::{Inner, Store, store_err};

use crate::store::ensure_writable;

/// One key's pre-transaction state, plus the shard it lives on.
/// `None` prior = the key did not exist.
pub(crate) type ShardUndoEntry = (usize, Vec<u8>, Option<(kevy_store::Value, Option<u64>)>);

/// Context handed to the `atomic_all_shards` closure body. Methods
/// route to the right shard by hashing the key.
///
/// ```
/// use kevy_embedded::{Config, Store};
/// let s = Store::open(Config::default().with_shards(4))?;
/// s.set(b"alice", b"10")?;
/// // a transfer between keys that may live on different shards
/// s.atomic_all_shards(|tx| {
///     tx.incr_by(b"alice", -3)?;
///     tx.incr_by(b"bob", 3)
/// })?;
/// assert_eq!((s.get(b"alice")?, s.get(b"bob")?), (Some(b"7".to_vec()), Some(b"3".to_vec())));
/// # Ok::<(), kevy_embedded::KevyError>(())
/// ```
#[derive(Debug)]
pub struct AtomicAllShards<'a> {
    pub(crate) guards: Vec<RwLockWriteGuard<'a, Inner>>,
    /// (shard_idx, serialised RESP-frame parts) queued for AOF commit.
    pub(crate) log: Vec<(usize, Vec<Vec<u8>>)>,
    /// `(shard_idx, key, prior)` captured on first touch; `None` prior
    /// means the key did not exist. See [`Store::atomic`] — same
    /// rollback contract, and worse to get wrong here because a
    /// rejected transaction would otherwise diverge several shards at
    /// once.
    pub(crate) undo: Vec<ShardUndoEntry>,
    pub(crate) touched: std::collections::HashSet<Vec<u8>>,
    /// A key's prior state could not be read back: the transaction rolls
    /// back whatever its closure returns.
    pub(crate) unreadable: bool,
    /// The index catalog, for the transaction-scoped index reads in
    /// `ops_atomic_all_index.rs`. Held as a handle rather than reached
    /// through `Store` because those reads must use the guards above,
    /// not take the shard locks again.
    #[cfg(feature = "index")]
    pub(crate) indexes: std::sync::Arc<crate::ops_index::IndexReg>,
}

impl<'a> AtomicAllShards<'a> {
    pub(crate) fn idx(&self, key: &[u8]) -> usize {
        shard_idx(key, self.guards.len())
    }

    /// Record `key`'s prior state, once, before its first mutation. A
    /// cold value that cannot be read back is refused: the mutation does
    /// not happen, and the transaction rolls back when it ends.
    fn snap(&mut self, key: &[u8]) -> KevyResult<()> {
        if self.touched.contains(key) {
            return Ok(());
        }
        let i = self.idx(key);
        let prior = match self.guards[i].store.try_clone_with_deadline(key) {
            Ok(prior) => prior,
            Err(e) => {
                self.unreadable = true;
                return Err(store_err(e));
            }
        };
        self.touched.insert(key.to_vec());
        self.undo.push((i, key.to_vec(), prior));
        Ok(())
    }

    fn log_arg(&mut self, idx: usize, parts: &[&[u8]]) {
        self.log.push((idx, parts.iter().map(|p| p.to_vec()).collect()));
    }

    // ---- string ops -----------------------------------------------

    /// `SET key value` — always succeeds.
    pub fn set(&mut self, key: &[u8], value: &[u8]) -> bool {
        if self.snap(key).is_err() {
            return false;
        }
        let i = self.idx(key);
        let ok =
            self.guards[i].store.set(key, value.to_vec(), None, kevy_store::SetCondition::Always);
        self.log_arg(i, &[b"SET", key, value]);
        ok
    }

    /// `GET key`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn get(&mut self, key: &[u8]) -> KevyResult<Option<Vec<u8>>> {
        let i = self.idx(key);
        self.guards[i]
            .store
            .get(key)
            .map(|opt| opt.as_deref().map(<[u8]>::to_vec))
            .map_err(store_err)
    }

    /// `INCR key`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type,
    /// `NotInteger` when its value is not a base-10 integer, and `Overflow`
    /// when the result leaves the `i64` range.
    pub fn incr(&mut self, key: &[u8]) -> KevyResult<i64> {
        self.snap(key)?;
        let i = self.idx(key);
        let n = self.guards[i].store.incr_by(key, 1).map_err(store_err)?;
        self.log_arg(i, &[b"INCR", key]);
        Ok(n)
    }

    /// `INCRBY key delta`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type,
    /// `NotInteger` when its value is not a base-10 integer, and `Overflow`
    /// when the result leaves the `i64` range.
    pub fn incr_by(&mut self, key: &[u8], delta: i64) -> KevyResult<i64> {
        self.snap(key)?;
        let i = self.idx(key);
        let n = self.guards[i].store.incr_by(key, delta).map_err(store_err)?;
        let s = format!("{delta}");
        self.log_arg(i, &[b"INCRBY", key, s.as_bytes()]);
        Ok(n)
    }

    // ---- hash ops --------------------------------------------------

    /// `HSET key field value [field value ...]`. Returns count newly
    /// added (existing fields are overwritten but not counted).
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn hset(&mut self, key: &[u8], pairs: &[(&[u8], &[u8])]) -> KevyResult<usize> {
        self.snap(key)?;
        let i = self.idx(key);
        let n = self.guards[i].store.hset(key, pairs).map_err(store_err)?;
        let mut parts: Vec<&[u8]> = Vec::with_capacity(2 + pairs.len() * 2);
        parts.push(b"HSET");
        parts.push(key);
        for (f, v) in pairs {
            parts.push(f);
            parts.push(v);
        }
        self.log_arg(i, &parts);
        Ok(n)
    }

    /// `HINCRBY key field delta` — returns the field's new value.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type,
    /// `NotInteger` when the field's value is not a base-10 integer, and
    /// `Overflow` when the result leaves the `i64` range.
    pub fn hincrby(&mut self, key: &[u8], field: &[u8], delta: i64) -> KevyResult<i64> {
        self.snap(key)?;
        let i = self.idx(key);
        let n = self.guards[i].store.hincrby(key, field, delta).map_err(store_err)?;
        let s = format!("{delta}");
        self.log_arg(i, &[b"HINCRBY", key, field, s.as_bytes()]);
        Ok(n)
    }

    // ---- zset ops --------------------------------------------------

    /// `ZADD key score member [score member ...]`. Returns count newly
    /// added (score updates of existing members are not counted).
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn zadd(&mut self, key: &[u8], pairs: &[(f64, &[u8])]) -> KevyResult<usize> {
        self.snap(key)?;
        let i = self.idx(key);
        let n = self.guards[i].store.zadd(key, pairs).map_err(store_err)?;
        let score_strs: Vec<Vec<u8>> =
            pairs.iter().map(|(s, _)| format!("{s}").into_bytes()).collect();
        let mut parts: Vec<&[u8]> = Vec::with_capacity(2 + pairs.len() * 2);
        parts.push(b"ZADD");
        parts.push(key);
        for (j, (_, m)) in pairs.iter().enumerate() {
            parts.push(&score_strs[j]);
            parts.push(m);
        }
        self.log_arg(i, &parts);
        Ok(n)
    }

    /// `ZINCRBY key delta member` — returns the member's new score.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type,
    /// and `ScoreIsNan` when the new score would not be a number.
    pub fn zincrby(&mut self, key: &[u8], delta: f64, member: &[u8]) -> KevyResult<f64> {
        self.snap(key)?;
        let i = self.idx(key);
        let n = self.guards[i].store.zincrby(key, delta, member).map_err(store_err)?;
        let s = format!("{delta}");
        self.log_arg(i, &[b"ZINCRBY", key, s.as_bytes(), member]);
        Ok(n)
    }

    // ---- keyspace ops (Pipeline write parity) ----------------------

    /// `DEL key [key ...]` — keys may span shards; each key's delete
    /// is applied and AOF-logged on its own shard.
    pub fn del(&mut self, keys: &[&[u8]]) -> usize {
        for k in keys {
            if self.snap(k).is_err() {
                return 0;
            }
        }
        let mut n = 0;
        for k in keys {
            let i = self.idx(k);
            if self.guards[i].store.del(&[k]) > 0 {
                n += 1;
                self.log_arg(i, &[b"DEL", k]);
            }
        }
        n
    }

    /// `EXISTS key [key ...]` — count of the given keys that exist.
    pub fn exists(&mut self, keys: &[&[u8]]) -> usize {
        keys.iter()
            .filter(|k| {
                let i = self.idx(k);
                self.guards[i].store.key_exists(k)
            })
            .count()
    }

    // ---- hash ops --------------------------------------------------

    /// `HDEL key field [field ...]`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn hdel(&mut self, key: &[u8], fields: &[&[u8]]) -> KevyResult<usize> {
        self.snap(key)?;
        let i = self.idx(key);
        let removed = self.guards[i].store.hdel(key, fields).map_err(store_err)?;
        if removed > 0 {
            let mut argv: Vec<&[u8]> = Vec::with_capacity(2 + fields.len());
            argv.push(b"HDEL");
            argv.push(key);
            argv.extend_from_slice(fields);
            self.log_arg(i, &argv);
        }
        Ok(removed)
    }

    // ---- set ops ---------------------------------------------------

    /// `SADD key member [member ...]`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn sadd(&mut self, key: &[u8], members: &[&[u8]]) -> KevyResult<usize> {
        self.snap(key)?;
        let i = self.idx(key);
        let added = self.guards[i].store.sadd(key, members).map_err(store_err)?;
        if added > 0 {
            let mut argv: Vec<&[u8]> = Vec::with_capacity(2 + members.len());
            argv.push(b"SADD");
            argv.push(key);
            argv.extend_from_slice(members);
            self.log_arg(i, &argv);
        }
        Ok(added)
    }

    /// `SREM key member [member ...]`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn srem(&mut self, key: &[u8], members: &[&[u8]]) -> KevyResult<usize> {
        self.snap(key)?;
        let i = self.idx(key);
        let removed = self.guards[i].store.srem(key, members).map_err(store_err)?;
        if removed > 0 {
            let mut argv: Vec<&[u8]> = Vec::with_capacity(2 + members.len());
            argv.push(b"SREM");
            argv.push(key);
            argv.extend_from_slice(members);
            self.log_arg(i, &argv);
        }
        Ok(removed)
    }

    // ---- list ops --------------------------------------------------

    /// `LPUSH key value [value ...]` — returns the new list length.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn lpush(&mut self, key: &[u8], values: &[&[u8]]) -> KevyResult<usize> {
        self.snap(key)?;
        let i = self.idx(key);
        let len = self.guards[i].store.lpush(key, values).map_err(store_err)?;
        let mut argv: Vec<&[u8]> = Vec::with_capacity(2 + values.len());
        argv.push(b"LPUSH");
        argv.push(key);
        argv.extend_from_slice(values);
        self.log_arg(i, &argv);
        Ok(len)
    }

    /// `RPUSH key value [value ...]` — returns the new list length.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn rpush(&mut self, key: &[u8], values: &[&[u8]]) -> KevyResult<usize> {
        self.snap(key)?;
        let i = self.idx(key);
        let len = self.guards[i].store.rpush(key, values).map_err(store_err)?;
        let mut argv: Vec<&[u8]> = Vec::with_capacity(2 + values.len());
        argv.push(b"RPUSH");
        argv.push(key);
        argv.extend_from_slice(values);
        self.log_arg(i, &argv);
        Ok(len)
    }

    // ---- zset ops --------------------------------------------------

    /// `ZREM key member [member ...]`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn zrem(&mut self, key: &[u8], members: &[&[u8]]) -> KevyResult<usize> {
        self.snap(key)?;
        let i = self.idx(key);
        let removed = self.guards[i].store.zrem(key, members).map_err(store_err)?;
        if removed > 0 {
            let mut argv: Vec<&[u8]> = Vec::with_capacity(2 + members.len());
            argv.push(b"ZREM");
            argv.push(key);
            argv.extend_from_slice(members);
            self.log_arg(i, &argv);
        }
        Ok(removed)
    }

    /// Flags-aware `ZADD`. AOF logs the applied pairs as plain
    /// `ZADD` — the effect, never the condition (deterministic replay).
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type,
    /// and `ScoreIsNan` when an `INCR` would leave a score that is not a
    /// number.
    pub fn zadd_flags(
        &mut self,
        key: &[u8],
        pairs: &[(f64, &[u8])],
        flags: kevy_store::ZaddFlags,
    ) -> KevyResult<kevy_store::ZaddReport> {
        self.snap(key)?;
        let i = self.idx(key);
        let rep = self.guards[i].store.zadd_flags(key, pairs, flags).map_err(store_err)?;
        if !rep.applied.is_empty() {
            let score_strs: Vec<Vec<u8>> =
                rep.applied.iter().map(|(s, _)| format!("{s}").into_bytes()).collect();
            let mut parts: Vec<&[u8]> = Vec::with_capacity(2 + rep.applied.len() * 2);
            parts.push(b"ZADD");
            parts.push(key);
            for (j, (_, m)) in rep.applied.iter().enumerate() {
                parts.push(&score_strs[j]);
                parts.push(m);
            }
            self.log_arg(i, &parts);
        }
        Ok(rep)
    }
}

impl Store {
    /// Run `body` as a transaction holding write locks on EVERY
    /// shard for the closure's duration. Reads inside the closure
    /// see prior writes (full read-modify-write). On closure
    /// return, AOF writes commit with one fsync per shard.
    ///
    /// It takes the same locks as [`Store::atomic`] on a store with
    /// more than one shard, and its context can also read indexes
    /// (`idx_count`, `idx_query`).
    ///
    /// Cost: blocks every other writer + reader on this Store for
    /// the closure body. Use it for invariants that span shards or
    /// need an index read.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after `Store::shutdown` and
    /// `KevyError::ReadOnly` on a replica, before `body` runs; the error
    /// `body` returns, after its writes are rolled back; and `KevyError::Io`
    /// when the AOF append at commit fails.
    pub fn atomic_all_shards<R>(
        &self,
        body: impl FnOnce(&mut AtomicAllShards<'_>) -> KevyResult<R>,
    ) -> KevyResult<R> {
        ensure_writable(self)?;
        let mut ctx = AtomicAllShards::new(self, self.lock_all());
        let outcome = body(&mut ctx);
        ctx.finish(outcome)
    }

    /// Every shard's write lock, taken in shard-index order (one order
    /// for every caller, so two transactions cannot deadlock).
    pub(crate) fn lock_all(&self) -> Vec<RwLockWriteGuard<'_, Inner>> {
        self.shards.iter().map(|s| crate::store_glue::lock_write(s)).collect()
    }
}

/// Parity manifest: command names `AtomicAllShards` implements.
/// Must stay identical to `ops_atomic::ATOMIC_OPS`; a test compares them.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const ATOMIC_ALL_OPS: &[&str] = &[
    "SET",
    "GET",
    "INCR",
    "INCRBY",
    "HSET",
    "HGET",
    "HINCRBY",
    "ZADD",
    "ZINCRBY",
    "ZSCORE",
    "DEL",
    "EXISTS",
    "HDEL",
    "HGETALL",
    "HMGET",
    "HEXISTS",
    "SADD",
    "SREM",
    "LPUSH",
    "RPUSH",
    "ZREM",
    "ZCARD",
    "SMEMBERS",
    "SISMEMBER",
    "LRANGE",
    "LLEN",
    "SCARD",
    "ZRANGEBYSCORE",
];
