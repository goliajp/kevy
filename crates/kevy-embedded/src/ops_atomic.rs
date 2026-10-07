//! Read-modify-write closure: `Store::atomic`.
//!
//! `atomic(|tx| { ... })` holds the store's write lock for the closure
//! body: the one shard's in the default single-shard layout, every
//! shard's (taken in shard order) when the store has more. Each
//! operation goes to its key's own shard. Reads inside the closure see
//! prior writes inside the same closure, so read-modify-write loops
//! work as expected. AOF writes are deferred and committed as one group
//! per shard written.

use crate::KevyResult;

use crate::ops_atomic_all::AtomicAllShards;
use crate::store::{Store, ensure_writable};

/// Handle passed to the `atomic` closure body. Methods mirror the
/// equivalent `Store` ops but operate on the already-held write
/// locks, so reads inside the block see the closure's own writes.
///
/// ```
/// let s = kevy_embedded::Store::open(kevy_embedded::Config::default())?;
/// s.set(b"stock", b"0")?;
/// let refused = s.atomic(|tx| match tx.incr_by(b"stock", -1)? {
///     n if n < 0 => Err(kevy_embedded::KevyError::InvalidInput("sold out".into())),
///     n => Ok(n),
/// });
/// assert!(refused.is_err());
/// assert_eq!(s.get(b"stock")?.as_deref(), Some(&b"0"[..]), "the decrement rolled back");
/// # Ok::<(), kevy_embedded::KevyError>(())
/// ```
#[derive(Debug)]
pub struct AtomicCtx<'a> {
    all: AtomicAllShards<'a>,
}

impl AtomicCtx<'_> {
    /// `SET key value`. Returns `true` (SET always succeeds without
    /// `NX`/`XX` veto).
    pub fn set(&mut self, key: &[u8], value: &[u8]) -> bool {
        self.all.set(key, value)
    }

    /// `GET key`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn get(&mut self, key: &[u8]) -> KevyResult<Option<Vec<u8>>> {
        self.all.get(key)
    }

    /// `INCR key` — by 1.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type,
    /// `NotInteger` when its value is not a base-10 integer, and `Overflow`
    /// when the result leaves the `i64` range.
    pub fn incr(&mut self, key: &[u8]) -> KevyResult<i64> {
        self.all.incr(key)
    }

    /// `INCRBY key delta`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type,
    /// `NotInteger` when its value is not a base-10 integer, and `Overflow`
    /// when the result leaves the `i64` range.
    pub fn incr_by(&mut self, key: &[u8], delta: i64) -> KevyResult<i64> {
        self.all.incr_by(key, delta)
    }

    /// `HSET key field value`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn hset(&mut self, key: &[u8], pairs: &[(&[u8], &[u8])]) -> KevyResult<usize> {
        self.all.hset(key, pairs)
    }

    /// `HGET key field`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn hget(&mut self, key: &[u8], field: &[u8]) -> KevyResult<Option<Vec<u8>>> {
        self.all.hget(key, field)
    }

    /// `HINCRBY key field delta`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type,
    /// `NotInteger` when the field's value is not a base-10 integer, and
    /// `Overflow` when the result leaves the `i64` range.
    pub fn hincrby(&mut self, key: &[u8], field: &[u8], delta: i64) -> KevyResult<i64> {
        self.all.hincrby(key, field, delta)
    }

    /// `ZADD key score member`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn zadd(&mut self, key: &[u8], pairs: &[(f64, &[u8])]) -> KevyResult<usize> {
        self.all.zadd(key, pairs)
    }

    /// `ZINCRBY key delta member`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type,
    /// and `ScoreIsNan` when the new score would not be a number.
    pub fn zincrby(&mut self, key: &[u8], delta: f64, member: &[u8]) -> KevyResult<f64> {
        self.all.zincrby(key, delta, member)
    }

    /// `ZSCORE key member`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn zscore(&mut self, key: &[u8], member: &[u8]) -> KevyResult<Option<f64>> {
        self.all.zscore(key, member)
    }

    /// `DEL key [key ...]`.
    pub fn del(&mut self, keys: &[&[u8]]) -> usize {
        self.all.del(keys)
    }

    /// `EXISTS key [key ...]` — count of the given keys that exist.
    pub fn exists(&mut self, keys: &[&[u8]]) -> usize {
        self.all.exists(keys)
    }

    /// `HDEL key field [field ...]`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn hdel(&mut self, key: &[u8], fields: &[&[u8]]) -> KevyResult<usize> {
        self.all.hdel(key, fields)
    }

    /// `HGETALL key` — `(field, value)` pairs; reads see the
    /// closure's own prior writes.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn hgetall(&mut self, key: &[u8]) -> KevyResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.all.hgetall(key)
    }

    /// `HMGET key field [field ...]` — `None` per absent field.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn hmget(&mut self, key: &[u8], fields: &[&[u8]]) -> KevyResult<Vec<Option<Vec<u8>>>> {
        self.all.hmget(key, fields)
    }

    /// `HEXISTS key field`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn hexists(&mut self, key: &[u8], field: &[u8]) -> KevyResult<bool> {
        self.all.hexists(key, field)
    }

    /// `SADD key member [member ...]`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn sadd(&mut self, key: &[u8], members: &[&[u8]]) -> KevyResult<usize> {
        self.all.sadd(key, members)
    }

    /// `SREM key member [member ...]`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn srem(&mut self, key: &[u8], members: &[&[u8]]) -> KevyResult<usize> {
        self.all.srem(key, members)
    }

    /// `LPUSH key value [value ...]` — returns the new list length.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn lpush(&mut self, key: &[u8], values: &[&[u8]]) -> KevyResult<usize> {
        self.all.lpush(key, values)
    }

    /// `RPUSH key value [value ...]` — returns the new list length.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn rpush(&mut self, key: &[u8], values: &[&[u8]]) -> KevyResult<usize> {
        self.all.rpush(key, values)
    }

    /// `ZREM key member [member ...]`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn zrem(&mut self, key: &[u8], members: &[&[u8]]) -> KevyResult<usize> {
        self.all.zrem(key, members)
    }

    /// `ZCARD key` — member count; 0 when absent.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn zcard(&mut self, key: &[u8]) -> KevyResult<usize> {
        self.all.zcard(key)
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
        self.all.zadd_flags(key, pairs, flags)
    }

    /// `SMEMBERS key`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn smembers(&mut self, key: &[u8]) -> KevyResult<Vec<Vec<u8>>> {
        self.all.smembers(key)
    }

    /// `SISMEMBER key member`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn sismember(&mut self, key: &[u8], member: &[u8]) -> KevyResult<bool> {
        self.all.sismember(key, member)
    }

    /// `LRANGE key start stop` (inclusive, negatives count from the end).
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn lrange(&mut self, key: &[u8], start: i64, stop: i64) -> KevyResult<Vec<Vec<u8>>> {
        self.all.lrange(key, start, stop)
    }

    /// `LLEN key`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn llen(&mut self, key: &[u8]) -> KevyResult<usize> {
        self.all.llen(key)
    }

    /// `SCARD key`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn scard(&mut self, key: &[u8]) -> KevyResult<usize> {
        self.all.scard(key)
    }

    /// `ZRANGEBYSCORE key min max` — `(member, score)` in score order.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn zrangebyscore(
        &mut self,
        key: &[u8],
        min: kevy_store::ScoreBound,
        max: kevy_store::ScoreBound,
    ) -> KevyResult<Vec<(Vec<u8>, f64)>> {
        self.all.zrangebyscore(key, min, max)
    }
}

impl Store {
    /// Run `body` as an atomic transaction: it applies entirely, or not
    /// at all.
    ///
    /// Inside the closure every read sees the closure's own previous
    /// writes. On `Ok`, the queued AOF frames are committed as one
    /// group per shard written — under `Fsync::Always` one fsync per
    /// shard for the whole block, not one per mutation.
    ///
    /// On `Err`, **every write the closure made is rolled back** and
    /// nothing is appended to the AOF. This is what lets the closure
    /// act as the enforcement point for an invariant: read, decide,
    /// write, and return `Err` to reject — the rejection leaves no
    /// trace.
    ///
    /// Rollback restores each touched key to the value and TTL it had
    /// before the transaction — including deleting keys the closure
    /// created. It is a snapshot of the keys the closure touches, so
    /// the cost scales with the transaction, not the keyspace.
    ///
    /// Keys may live on any shard. A store with one shard (the default)
    /// takes its one lock; with more, the transaction holds every
    /// shard's lock for the closure, as [`Store::atomic_all_shards`]
    /// does.
    ///
    /// # Errors
    ///
    /// [`crate::KevyError::ReadOnly`] on a replica, the closure's own
    /// error (after the rollback), or an AOF write error at commit.
    ///
    /// ```
    /// use kevy_embedded::{Config, Store};
    /// let s = Store::open(Config::default().with_shards(4))?;
    /// s.atomic(|tx| {
    ///     tx.set(b"a", b"1");
    ///     tx.set(b"b", b"2");
    ///     Ok(())
    /// })?;
    /// assert_eq!((s.get(b"a")?, s.get(b"b")?), (Some(b"1".to_vec()), Some(b"2".to_vec())));
    /// # Ok::<(), kevy_embedded::KevyError>(())
    /// ```
    pub fn atomic<R>(
        &self,
        body: impl FnOnce(&mut AtomicCtx<'_>) -> KevyResult<R>,
    ) -> KevyResult<R> {
        ensure_writable(self)?;
        let guards = if self.shards.len() == 1 { vec![self.lock()] } else { self.lock_all() };
        let mut ctx = AtomicCtx { all: AtomicAllShards::new(self, guards) };
        let outcome = body(&mut ctx);
        ctx.all.finish(outcome)
    }
}

/// Parity manifest: command names `AtomicCtx` implements.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const ATOMIC_OPS: &[&str] = &[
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
