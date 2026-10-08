//! Set membership and pop, sorted-set ranking and pop, list `lset` /
//! `ltrim`, and key rename: `sismember`, `spop`, `srandmember`,
//! `zrank`, `zcount`, `zpopmin`, `zremrangebyrank`,
//! `zremrangebyscore`, `zrev_range_by_score`, `lset`, `ltrim`,
//! `rename`, `renamenx`.
//!
//! Every method wraps a corresponding `kevy_store::Store` method.

use crate::{KevyError, KevyResult};

use kevy_store::ScoreBound;

use crate::store::ensure_writable;
use crate::store::{Store, commit_write, store_err};

impl Store {
    // ---- set extras --------------------------------------------------

    /// `SISMEMBER key member` — `true` when `member` is in the set.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Store(WrongType)` when `key` holds another type.
    pub fn sismember(&self, key: &[u8], member: &[u8]) -> KevyResult<bool> {
        self.wshard(key).store.sismember(key, member).map_err(store_err)
    }

    /// `SPOP key count` — atomically remove + return up to `count`
    /// random members.
    ///
    /// AOF form: logged as `SREM key <popped…>` (the members actually
    /// removed), not `SPOP key count` — a random pick replayed against
    /// a store whose internal layout differs (replica applying frames
    /// onto snapshot-loaded state) would remove *different* members.
    /// Redis propagates SPOP the same way.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after shutdown, `KevyError::ReadOnly` on a
    /// replica, `KevyError::Store(WrongType)` when `key` holds another type,
    /// and `KevyError::Io` when the AOF append fails.
    pub fn spop(&self, key: &[u8], count: usize) -> KevyResult<Vec<Vec<u8>>> {
        ensure_writable(self)?;
        let mut g = self.wshard(key);
        let popped = g.store.spop(key, count).map_err(store_err)?;
        if !popped.is_empty() {
            commit_write(&mut g, &kevy_verbs::aof::spop_effect(key, &popped))?;
        }
        Ok(popped)
    }

    /// `SRANDMEMBER key count` — return up to `count` random members
    /// without removing them.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Store(WrongType)` when `key` holds another type.
    pub fn srandmember(&self, key: &[u8], count: usize) -> KevyResult<Vec<Vec<u8>>> {
        self.wshard(key).store.srandmember(key, count).map_err(store_err)
    }

    // ---- sorted set extras ------------------------------------------

    /// `ZRANK key member` — rank (0-based, ascending) of `member`;
    /// `None` if not present.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Store(WrongType)` when `key` holds another type.
    pub fn zrank(&self, key: &[u8], member: &[u8]) -> KevyResult<Option<usize>> {
        self.wshard(key).store.zrank(key, member).map_err(store_err)
    }

    /// `ZCOUNT key min max` — count members whose score falls in
    /// `[min, max]` (inclusive). Pass `±INFINITY` for open bounds.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Store(WrongType)` when `key` holds another type.
    pub fn zcount(&self, key: &[u8], min: f64, max: f64) -> KevyResult<usize> {
        self.wshard(key)
            .store
            .zcount(key, ScoreBound::inclusive(min), ScoreBound::inclusive(max))
            .map_err(store_err)
    }

    /// `ZPOPMIN key count` — atomically remove + return up to `count`
    /// members with the lowest scores. Pairs are `(member, score)`.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after shutdown, `KevyError::ReadOnly` on a
    /// replica, `KevyError::Store(WrongType)` when `key` holds another type,
    /// and `KevyError::Io` when the AOF append fails.
    pub fn zpopmin(&self, key: &[u8], count: usize) -> KevyResult<Vec<(Vec<u8>, f64)>> {
        ensure_writable(self)?;
        let mut g = self.wshard(key);
        let popped = g.store.zpopmin(key, count).map_err(store_err)?;
        if !popped.is_empty() {
            let count_str = format!("{count}");
            commit_write(&mut g, &[b"ZPOPMIN", key, count_str.as_bytes()])?;
        }
        Ok(popped)
    }

    /// `ZPOPMAX key count` — atomically remove + return up to `count`
    /// members with the highest scores, highest first. Pairs are
    /// `(member, score)`.
    ///
    /// ```
    /// use kevy_embedded::{Config, Store};
    /// let s = Store::open(Config::default())?;
    /// s.zadd(b"z", &[(1.0, b"lo"), (2.0, b"hi")])?;
    /// assert_eq!(s.zpopmax(b"z", 1)?, vec![(b"hi".to_vec(), 2.0)]);
    /// # Ok::<(), kevy_embedded::KevyError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after shutdown, `KevyError::ReadOnly` on a
    /// replica, `KevyError::Store(WrongType)` when `key` holds another type,
    /// and `KevyError::Io` when the AOF append fails.
    pub fn zpopmax(&self, key: &[u8], count: usize) -> KevyResult<Vec<(Vec<u8>, f64)>> {
        ensure_writable(self)?;
        let mut g = self.wshard(key);
        let popped = g.store.zpopmax(key, count).map_err(store_err)?;
        if !popped.is_empty() {
            let count_str = format!("{count}");
            commit_write(&mut g, &[b"ZPOPMAX", key, count_str.as_bytes()])?;
        }
        Ok(popped)
    }

    /// `ZREMRANGEBYRANK key start stop` — remove members in
    /// `[start, stop]` rank range (inclusive, Redis-style negative
    /// indexing). Returns count removed.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after shutdown, `KevyError::ReadOnly` on a
    /// replica, `KevyError::Store(WrongType)` when `key` holds another type,
    /// and `KevyError::Io` when the AOF append fails.
    pub fn zremrangebyrank(&self, key: &[u8], start: i64, stop: i64) -> KevyResult<usize> {
        ensure_writable(self)?;
        let mut g = self.wshard(key);
        let removed = g.store.zrem_range_by_rank(key, start, stop).map_err(store_err)?;
        if removed > 0 {
            let s = format!("{start}");
            let e = format!("{stop}");
            commit_write(&mut g, &[b"ZREMRANGEBYRANK", key, s.as_bytes(), e.as_bytes()])?;
        }
        Ok(removed)
    }

    /// `ZREMRANGEBYSCORE key min max` — remove members with scores
    /// in `[min, max]` (inclusive). Returns count removed.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after shutdown, `KevyError::ReadOnly` on a
    /// replica, `KevyError::Store(WrongType)` when `key` holds another type,
    /// and `KevyError::Io` when the AOF append fails.
    pub fn zremrangebyscore(&self, key: &[u8], min: f64, max: f64) -> KevyResult<usize> {
        ensure_writable(self)?;
        let mut g = self.wshard(key);
        let removed = g
            .store
            .zrem_range_by_score(key, ScoreBound::inclusive(min), ScoreBound::inclusive(max))
            .map_err(store_err)?;
        if removed > 0 {
            let s = format!("{min}");
            let e = format!("{max}");
            commit_write(&mut g, &[b"ZREMRANGEBYSCORE", key, s.as_bytes(), e.as_bytes()])?;
        }
        Ok(removed)
    }

    /// `ZREVRANGEBYSCORE key max min` — members with scores in
    /// `[min, max]` in DESCENDING score order. Inclusive bounds.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Store(WrongType)` when `key` holds another type.
    pub fn zrev_range_by_score(
        &self,
        key: &[u8],
        max: f64,
        min: f64,
    ) -> KevyResult<Vec<(Vec<u8>, f64)>> {
        self.wshard(key)
            .store
            .zrev_range_by_score(key, ScoreBound::inclusive(min), ScoreBound::inclusive(max))
            .map_err(store_err)
    }

    // ---- list extras -------------------------------------------------

    /// `LSET key idx value` — set the element at `idx` (negative
    /// indexes count from tail). Errors `NoSuchKey` / `OutOfRange`
    /// matching Redis.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after shutdown, `KevyError::ReadOnly` on a
    /// replica, `KevyError::Store(WrongType)` when `key` holds another type,
    /// and `KevyError::Io` when the AOF append fails;
    /// `KevyError::Store(NoSuchKey)` when `key` does not exist, and
    /// `KevyError::Store(OutOfRange)` when `idx` is outside the list.
    pub fn lset(&self, key: &[u8], idx: i64, value: &[u8]) -> KevyResult<()> {
        ensure_writable(self)?;
        let mut g = self.wshard(key);
        g.store.lset(key, idx, value).map_err(store_err)?;
        let i = format!("{idx}");
        commit_write(&mut g, &[b"LSET", key, i.as_bytes(), value])?;
        Ok(())
    }

    /// `LTRIM key start stop` — trim list to `[start, stop]`
    /// inclusive (Redis-style negative indexing).
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after shutdown, `KevyError::ReadOnly` on a
    /// replica, `KevyError::Store(WrongType)` when `key` holds another type,
    /// and `KevyError::Io` when the AOF append fails.
    pub fn ltrim(&self, key: &[u8], start: i64, stop: i64) -> KevyResult<()> {
        ensure_writable(self)?;
        let mut g = self.wshard(key);
        g.store.ltrim(key, start, stop).map_err(store_err)?;
        let s = format!("{start}");
        let e = format!("{stop}");
        commit_write(&mut g, &[b"LTRIM", key, s.as_bytes(), e.as_bytes()])?;
        Ok(())
    }

    // ---- keyspace extras --------------------------------------------

    /// `RENAME src dst` — atomic rename. Returns `true` when the
    /// rename happened. Errors when `src` doesn't exist (Redis would
    /// reply `-ERR no such key`, here `Err(NoSuchKey)`). The two keys
    /// may live on different shards.
    ///
    /// ```
    /// use kevy_embedded::{Config, Store};
    /// let s = Store::open(Config::default().with_shards(4))?;
    /// s.set(b"a", b"1")?;
    /// assert!(s.rename(b"a", b"zz-elsewhere")?);
    /// assert_eq!(s.get(b"zz-elsewhere")?.as_deref(), Some(&b"1"[..]));
    /// assert_eq!(s.get(b"a")?, None);
    /// # Ok::<(), kevy_embedded::KevyError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after shutdown, `KevyError::ReadOnly` on a
    /// replica, `KevyError::Io` when the AOF append fails, and
    /// `KevyError::Store(NoSuchKey)` when `src` does not exist.
    pub fn rename(&self, src: &[u8], dst: &[u8]) -> KevyResult<bool> {
        ensure_writable(self)?;
        if !self.same_shard(src, dst) {
            return self.rename_across(src, dst, false);
        }
        let mut g = self.wshard(src);
        let outcome = g.store.try_rename(src, dst).map_err(store_err)?;
        match outcome {
            kevy_store::RenameOutcome::Renamed => {
                commit_write(&mut g, &[b"RENAME", src, dst])?;
                Ok(true)
            }
            kevy_store::RenameOutcome::NoSuchSrc => {
                Err(KevyError::Store(kevy_store::StoreError::NoSuchKey))
            }
            kevy_store::RenameOutcome::DstExists => Ok(false),
        }
    }

    /// `RENAMENX src dst` — rename only when `dst` doesn't exist.
    /// Returns `true` when the rename happened.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after shutdown, `KevyError::ReadOnly` on a
    /// replica, `KevyError::Io` when the AOF append fails, and
    /// `KevyError::Store(NoSuchKey)` when `src` does not exist.
    pub fn renamenx(&self, src: &[u8], dst: &[u8]) -> KevyResult<bool> {
        ensure_writable(self)?;
        if !self.same_shard(src, dst) {
            return self.rename_across(src, dst, true);
        }
        let mut g = self.wshard(src);
        let outcome = g.store.try_rename_nx(src, dst).map_err(store_err)?;
        match outcome {
            kevy_store::RenameOutcome::Renamed => {
                commit_write(&mut g, &[b"RENAMENX", src, dst])?;
                Ok(true)
            }
            kevy_store::RenameOutcome::DstExists => Ok(false),
            kevy_store::RenameOutcome::NoSuchSrc => {
                Err(KevyError::Store(kevy_store::StoreError::NoSuchKey))
            }
        }
    }

    fn same_shard(&self, a: &[u8], b: &[u8]) -> bool {
        let n = self.shards.len();
        crate::shard::shard_idx(a, n) == crate::shard::shard_idx(b, n)
    }

    /// RENAME between two shards: both locks, taken in shard order; the
    /// value is written to `dst`'s shard as the commands that rebuild it
    /// (as COPY records it), then `src` is deleted on its own, so each
    /// shard's log replays into its own keyspace. The destination is
    /// committed first: a crash between the two leaves the key twice,
    /// never nowhere.
    fn rename_across(&self, src: &[u8], dst: &[u8], nx: bool) -> KevyResult<bool> {
        let n = self.shards.len();
        let (si, di) = (crate::shard::shard_idx(src, n), crate::shard::shard_idx(dst, n));
        let (first, second) = (si.min(di), si.max(di));
        let mut lo = crate::store_glue::lock_write(&self.shards[first]);
        let mut hi = crate::store_glue::lock_write(&self.shards[second]);
        let (gs, gd) = if si < di { (&mut lo, &mut hi) } else { (&mut hi, &mut lo) };
        let Some((value, deadline)) = gs.store.try_clone_with_deadline(src).map_err(store_err)?
        else {
            return Err(KevyError::Store(kevy_store::StoreError::NoSuchKey));
        };
        let replaced = gd.store.key_exists(dst);
        if nx && replaced {
            return Ok(false);
        }
        let frames = crate::ops_keyspace::placed_frames(gd, dst, &value, deadline);
        gd.store.put_with_deadline(dst.to_vec(), value, deadline);
        crate::ops_keyspace::commit_copy(gd, [b"COPY", src, dst], frames, replaced)?;
        gs.store.del(&[src]);
        commit_write(gs, &[b"DEL", src])?;
        Ok(true)
    }
}
