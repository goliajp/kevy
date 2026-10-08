//! [`Store`]'s hash, list, set and sorted-set commands.

use kevy_store::StoreError;

use crate::KevyResult;
use crate::store::ensure_writable;
use crate::store::{Store, commit_write, store_err};

impl Store {
    // ---- hash ops -------------------------------------------------------

    /// `HSET key field value [field value ...]`. Returns count newly added.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after shutdown, `KevyError::ReadOnly` on a
    /// replica, `KevyError::Store(WrongType)` when `key` holds another type,
    /// and `KevyError::Io` when the AOF append fails.
    pub fn hset(&self, key: &[u8], pairs: &[(&[u8], &[u8])]) -> KevyResult<usize> {
        ensure_writable(self)?;
        let mut g = self.wshard(key);
        let added = g.store.hset(key, pairs).map_err(store_err)?;
        let mut parts: Vec<&[u8]> = Vec::with_capacity(2 + pairs.len() * 2);
        parts.push(b"HSET");
        parts.push(key);
        for (f, v) in pairs {
            parts.push(f);
            parts.push(v);
        }
        commit_write(&mut g, &parts)?;
        Ok(added)
    }

    /// `HGET key field`. `None` if absent.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Store(WrongType)` when `key` holds another type.
    pub fn hget(&self, key: &[u8], field: &[u8]) -> KevyResult<Option<Vec<u8>>> {
        let mut g = self.wshard(key);
        Ok(g.store.hget(key, field).map_err(store_err)?.map(<[u8]>::to_vec))
    }

    /// `HDEL key field [field ...]`. Returns count actually removed.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after shutdown, `KevyError::ReadOnly` on a
    /// replica, `KevyError::Store(WrongType)` when `key` holds another type,
    /// and `KevyError::Io` when the AOF append fails.
    pub fn hdel(&self, key: &[u8], fields: &[&[u8]]) -> KevyResult<usize> {
        ensure_writable(self)?;
        let mut g = self.wshard(key);
        let removed = g.store.hdel(key, fields).map_err(store_err)?;
        if removed > 0 {
            let mut parts: Vec<&[u8]> = Vec::with_capacity(2 + fields.len());
            parts.push(b"HDEL");
            parts.push(key);
            for f in fields {
                parts.push(f);
            }
            commit_write(&mut g, &parts)?;
        }
        Ok(removed)
    }

    // ---- list ops -------------------------------------------------------

    /// `LPUSH key value [value ...]`. Returns the new list length.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after shutdown, `KevyError::ReadOnly` on a
    /// replica, `KevyError::Store(WrongType)` when `key` holds another type,
    /// and `KevyError::Io` when the AOF append fails.
    pub fn lpush(&self, key: &[u8], values: &[&[u8]]) -> KevyResult<usize> {
        push_helper(self, key, values, b"LPUSH", kevy_store::Store::lpush)
    }

    /// `RPUSH key value [value ...]`. Returns the new list length.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after shutdown, `KevyError::ReadOnly` on a
    /// replica, `KevyError::Store(WrongType)` when `key` holds another type,
    /// and `KevyError::Io` when the AOF append fails.
    pub fn rpush(&self, key: &[u8], values: &[&[u8]]) -> KevyResult<usize> {
        push_helper(self, key, values, b"RPUSH", kevy_store::Store::rpush)
    }

    /// `LPOP key count`. Returns popped values from the head.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after shutdown, `KevyError::ReadOnly` on a
    /// replica, `KevyError::Store(WrongType)` when `key` holds another type,
    /// and `KevyError::Io` when the AOF append fails.
    pub fn lpop(&self, key: &[u8], count: usize) -> KevyResult<Vec<Vec<u8>>> {
        pop_helper(self, key, count, false)
    }

    /// `RPOP key count`. Symmetric to `LPOP` from the tail.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after shutdown, `KevyError::ReadOnly` on a
    /// replica, `KevyError::Store(WrongType)` when `key` holds another type,
    /// and `KevyError::Io` when the AOF append fails.
    pub fn rpop(&self, key: &[u8], count: usize) -> KevyResult<Vec<Vec<u8>>> {
        pop_helper(self, key, count, true)
    }

    /// `LLEN key`. Length of the list at `key`; 0 if absent.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Store(WrongType)` when `key` holds another type.
    pub fn llen(&self, key: &[u8]) -> KevyResult<usize> {
        self.wshard(key).store.llen(key).map_err(store_err)
    }

    // ---- set ops --------------------------------------------------------

    /// `SADD key member [member ...]`. Returns count newly added.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after shutdown, `KevyError::ReadOnly` on a
    /// replica, `KevyError::Store(WrongType)` when `key` holds another type,
    /// and `KevyError::Io` when the AOF append fails.
    pub fn sadd(&self, key: &[u8], members: &[&[u8]]) -> KevyResult<usize> {
        push_helper(self, key, members, b"SADD", kevy_store::Store::sadd)
    }

    /// `SREM key member [member ...]`. Returns count actually removed.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after shutdown, `KevyError::ReadOnly` on a
    /// replica, `KevyError::Store(WrongType)` when `key` holds another type,
    /// and `KevyError::Io` when the AOF append fails.
    pub fn srem(&self, key: &[u8], members: &[&[u8]]) -> KevyResult<usize> {
        ensure_writable(self)?;
        let mut g = self.wshard(key);
        let removed = g.store.srem(key, members).map_err(store_err)?;
        if removed > 0 {
            let mut parts: Vec<&[u8]> = Vec::with_capacity(2 + members.len());
            parts.push(b"SREM");
            parts.push(key);
            for m in members {
                parts.push(m);
            }
            commit_write(&mut g, &parts)?;
        }
        Ok(removed)
    }

    /// `SMEMBERS key`. Order implementation-defined; empty if absent.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Store(WrongType)` when `key` holds another type.
    pub fn smembers(&self, key: &[u8]) -> KevyResult<Vec<Vec<u8>>> {
        self.wshard(key).store.smembers(key).map_err(store_err)
    }

    /// `SCARD key`. Member count; 0 if absent.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Store(WrongType)` when `key` holds another type.
    pub fn scard(&self, key: &[u8]) -> KevyResult<usize> {
        self.wshard(key).store.scard(key).map_err(store_err)
    }

    // ---- zset ops -------------------------------------------------------

    /// `ZADD key score member [score member ...]`. Returns count newly added.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after shutdown, `KevyError::ReadOnly` on a
    /// replica, `KevyError::Store(WrongType)` when `key` holds another type,
    /// and `KevyError::Io` when the AOF append fails.
    pub fn zadd(&self, key: &[u8], pairs: &[(f64, &[u8])]) -> KevyResult<usize> {
        ensure_writable(self)?;
        let mut g = self.wshard(key);
        let added = g.store.zadd(key, pairs).map_err(store_err)?;
        let mut score_strs: Vec<Vec<u8>> = Vec::with_capacity(pairs.len());
        for (s, _) in pairs {
            score_strs.push(format!("{s}").into_bytes());
        }
        let mut parts: Vec<&[u8]> = Vec::with_capacity(2 + pairs.len() * 2);
        parts.push(b"ZADD");
        parts.push(key);
        for (i, (_, m)) in pairs.iter().enumerate() {
            parts.push(&score_strs[i]);
            parts.push(m);
        }
        commit_write(&mut g, &parts)?;
        Ok(added)
    }

    /// `ZREM key member [member ...]`. Returns count actually removed.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after shutdown, `KevyError::ReadOnly` on a
    /// replica, `KevyError::Store(WrongType)` when `key` holds another type,
    /// and `KevyError::Io` when the AOF append fails.
    pub fn zrem(&self, key: &[u8], members: &[&[u8]]) -> KevyResult<usize> {
        ensure_writable(self)?;
        let mut g = self.wshard(key);
        let removed = g.store.zrem(key, members).map_err(store_err)?;
        if removed > 0 {
            let mut parts: Vec<&[u8]> = Vec::with_capacity(2 + members.len());
            parts.push(b"ZREM");
            parts.push(key);
            for m in members {
                parts.push(m);
            }
            commit_write(&mut g, &parts)?;
        }
        Ok(removed)
    }

    /// `ZSCORE key member`. `Some(score)` if present.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Store(WrongType)` when `key` holds another type.
    pub fn zscore(&self, key: &[u8], member: &[u8]) -> KevyResult<Option<f64>> {
        self.wshard(key).store.zscore(key, member).map_err(store_err)
    }

    /// `ZCARD key`. Member count; 0 if absent.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Store(WrongType)` when `key` holds another type.
    pub fn zcard(&self, key: &[u8]) -> KevyResult<usize> {
        self.wshard(key).store.zcard(key).map_err(store_err)
    }
}

// Shared list/set push + list pop helpers. `&Store` so we can lock + AOF-log.

fn push_helper<F>(
    s: &Store,
    key: &[u8],
    values: &[&[u8]],
    verb: &'static [u8],
    op: F,
) -> KevyResult<usize>
where
    F: FnOnce(&mut kevy_store::Store, &[u8], &[&[u8]]) -> Result<usize, StoreError>,
{
    ensure_writable(s)?;
    let mut g = s.wshard(key);
    let n = op(&mut g.store, key, values).map_err(store_err)?;
    let mut parts: Vec<&[u8]> = Vec::with_capacity(2 + values.len());
    parts.push(verb);
    parts.push(key);
    for v in values {
        parts.push(v);
    }
    commit_write(&mut g, &parts)?;
    Ok(n)
}

fn pop_helper(s: &Store, key: &[u8], count: usize, from_tail: bool) -> KevyResult<Vec<Vec<u8>>> {
    ensure_writable(s)?;
    let mut g = s.wshard(key);
    let popped = if from_tail {
        g.store.rpop(key, count).map_err(store_err)?
    } else {
        g.store.lpop(key, count).map_err(store_err)?
    };
    if !popped.is_empty() {
        let verb: &[u8] = if from_tail { b"RPOP" } else { b"LPOP" };
        let count_str = popped.len().to_string();
        let parts: [&[u8]; 3] = [verb, key, count_str.as_bytes()];
        commit_write(&mut g, &parts)?;
    }
    Ok(popped)
}
