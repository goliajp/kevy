//! Collection reads for [`AtomicAllShards`]; the single-shard twins live
//! on `AtomicCtx` in `ops_atomic.rs`. A transaction that can write a set
//! can read it back: these hold the shard write lock already, so there
//! is no consistency reason to withhold them.

use super::AtomicAllShards;
use crate::KevyResult;
use crate::store_glue::store_err;

impl AtomicAllShards<'_> {
    // ---- collection reads --------------------------------------------
    // Mirror of `AtomicCtx`'s — see the note there. The parity manifests
    // below are checked by a test, so the two contexts keep the same reads.

    /// `SMEMBERS key`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn smembers(&mut self, key: &[u8]) -> KevyResult<Vec<Vec<u8>>> {
        let i = self.idx(key);
        self.guards[i].store.smembers(key).map_err(store_err)
    }

    /// `SISMEMBER key member`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn sismember(&mut self, key: &[u8], member: &[u8]) -> KevyResult<bool> {
        let i = self.idx(key);
        self.guards[i].store.sismember(key, member).map_err(store_err)
    }

    /// `LRANGE key start stop`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn lrange(&mut self, key: &[u8], start: i64, stop: i64) -> KevyResult<Vec<Vec<u8>>> {
        let i = self.idx(key);
        self.guards[i].store.lrange(key, start, stop).map_err(store_err)
    }

    /// `LLEN key`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn llen(&mut self, key: &[u8]) -> KevyResult<usize> {
        let i = self.idx(key);
        self.guards[i].store.llen(key).map_err(store_err)
    }

    /// `SCARD key`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn scard(&mut self, key: &[u8]) -> KevyResult<usize> {
        let i = self.idx(key);
        self.guards[i].store.scard(key).map_err(store_err)
    }

    /// `ZRANGEBYSCORE key min max`.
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
        let i = self.idx(key);
        self.guards[i].store.zrange_by_score(key, min, max).map_err(store_err)
    }

    /// `HGET key field` — `None` when the key or field is absent.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn hget(&mut self, key: &[u8], field: &[u8]) -> KevyResult<Option<Vec<u8>>> {
        let i = self.idx(key);
        Ok(self.guards[i].store.hget(key, field).map_err(store_err)?.map(<[u8]>::to_vec))
    }

    /// `HGETALL key` — `(field, value)` pairs.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn hgetall(&mut self, key: &[u8]) -> KevyResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let i = self.idx(key);
        let flat = self.guards[i].store.hgetall(key).map_err(store_err)?;
        let mut out = Vec::with_capacity(flat.len() / 2);
        let mut it = flat.into_iter();
        while let (Some(f), Some(v)) = (it.next(), it.next()) {
            out.push((f, v));
        }
        Ok(out)
    }

    /// `HMGET key field [field ...]` — `None` per absent field.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn hmget(&mut self, key: &[u8], fields: &[&[u8]]) -> KevyResult<Vec<Option<Vec<u8>>>> {
        let i = self.idx(key);
        self.guards[i].store.hmget(key, fields).map_err(store_err)
    }

    /// `HEXISTS key field`.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn hexists(&mut self, key: &[u8], field: &[u8]) -> KevyResult<bool> {
        let i = self.idx(key);
        self.guards[i].store.hexists(key, field).map_err(store_err)
    }

    /// `ZSCORE key member` (parity with [`super::ops_atomic::AtomicCtx`]).
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn zscore(&mut self, key: &[u8], member: &[u8]) -> KevyResult<Option<f64>> {
        let i = self.idx(key);
        self.guards[i].store.zscore(key, member).map_err(store_err)
    }

    /// `ZCARD key` — member count; 0 when absent.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn zcard(&mut self, key: &[u8]) -> KevyResult<usize> {
        let i = self.idx(key);
        self.guards[i].store.zcard(key).map_err(store_err)
    }
}
