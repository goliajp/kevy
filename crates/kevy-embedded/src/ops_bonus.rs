//! String `SET` variants (`SETNX`, SET with a TTL, `APPEND`, `STRLEN`), hash
//! conditional set (`HSETNX`), decrement helpers (`DECR`, `DECRBY`,
//! `INCRBYFLOAT`), and the seconds-precision TTL accessor
//! (`ttl_secs`).

use std::time::Duration;

use crate::{KevyError, KevyResult};

use crate::store::ensure_writable;
use crate::store::{Store, commit_write, store_err};
use crate::store_glue::commit_deadline;

impl Store {
    // ---- string SET variants ----------------------------------------

    /// `SETNX key value` — set only if the key does not exist.
    /// Returns `true` when the SET succeeded; `false` when it was
    /// vetoed by an existing value.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after `Store::shutdown`,
    /// `KevyError::ReadOnly` on a replica, and `KevyError::Io` when the AOF
    /// append fails.
    pub fn setnx(&self, key: &[u8], value: &[u8]) -> KevyResult<bool> {
        ensure_writable(self)?;
        let mut g = self.wshard(key);
        let ok = g.store.set(key, value.to_vec(), None, kevy_store::SetCondition::IfAbsent);
        if ok {
            commit_write(&mut g, &[b"SET", key, value, b"NX"])?;
        }
        Ok(ok)
    }

    /// `SET key value PX ms` — overwrites + sets TTL. The AOF records an
    /// **absolute** `PEXPIREAT` deadline (not the relative `ttl`) so the key
    /// expires at the same wall-clock instant after a restart — a relative
    /// `PEXPIRE` would be re-anchored to replay-time, resetting the TTL to a
    /// fresh full duration on every restart.
    /// The value and its TTL change under one lock, so no other thread sees
    /// the value without its TTL. The AOF gets the server's shape: `SET key
    /// value PX ms` carries the TTL in the value's own frame, so a crash
    /// before the second frame still leaves an expiring key, and
    /// `PEXPIREAT` then pins the absolute deadline.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after `Store::shutdown`,
    /// `KevyError::ReadOnly` on a replica, and `KevyError::Io` when the AOF
    /// append fails.
    pub fn set_with_ttl(&self, key: &[u8], value: &[u8], ttl: Duration) -> KevyResult<bool> {
        ensure_writable(self)?;
        let mut g = self.wshard(key);
        let ok = g.store.set(key, value.to_vec(), Some(ttl), kevy_store::SetCondition::Always);
        let ms = ttl.as_millis().min(u128::from(u64::MAX)).to_string();
        commit_write(&mut g, &[b"SET", key, value, b"PX", ms.as_bytes()])?;
        commit_deadline(&mut g, key)?;
        Ok(ok)
    }

    /// `INCRBYFLOAT key delta` — atomic float increment of a string
    /// value. Returns the post-increment value parsed as f64.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type,
    /// `NotFloat` when its value is not a number, and `IncrNotFinite` when
    /// the result is not finite; also
    /// `KevyError::Closed` after `Store::shutdown`, `KevyError::ReadOnly` on
    /// a replica, and `KevyError::Io` when the AOF append fails.
    pub fn incrbyfloat(&self, key: &[u8], delta: f64) -> KevyResult<f64> {
        ensure_writable(self)?;
        let mut g = self.wshard(key);
        let new_bytes = g.store.incr_by_float(key, delta).map_err(store_err)?;
        let delta_str = format!("{delta}");
        commit_write(&mut g, &[b"INCRBYFLOAT", key, delta_str.as_bytes()])?;
        std::str::from_utf8(&new_bytes)
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .ok_or_else(|| KevyError::Protocol("incrbyfloat result not parseable".into()))
    }

    /// `DECR key` — atomic decrement by 1.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type,
    /// `NotInteger` when its value is not a base-10 integer, and `Overflow`
    /// when the result leaves the `i64` range; also
    /// `KevyError::Closed` after `Store::shutdown`, `KevyError::ReadOnly` on
    /// a replica, and `KevyError::Io` when the AOF append fails.
    pub fn decr(&self, key: &[u8]) -> KevyResult<i64> {
        self.incr_by(key, -1)
    }

    /// `DECRBY key delta` — atomic decrement by `delta`. A `delta` of
    /// `i64::MIN` has no negation and is refused with
    /// [`StoreError::Overflow`](kevy_store::StoreError::Overflow), as Redis
    /// answers "decrement would overflow".
    ///
    /// ```
    /// use kevy_embedded::{Config, KevyError, Store, StoreError};
    /// let s = Store::open(Config::default())?;
    /// assert_eq!(s.decrby(b"n", 5)?, -5);
    /// assert!(matches!(s.decrby(b"n", i64::MIN), Err(KevyError::Store(StoreError::Overflow))));
    /// # Ok::<(), KevyError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::Overflow` when `delta` is `i64::MIN` or the
    /// result leaves the `i64` range, `WrongType` when `key` holds another
    /// type, and `NotInteger` when its value is not a base-10 integer; also
    /// `KevyError::Closed` after `Store::shutdown`, `KevyError::ReadOnly` on
    /// a replica, and `KevyError::Io` when the AOF append fails.
    pub fn decrby(&self, key: &[u8], delta: i64) -> KevyResult<i64> {
        let neg = delta.checked_neg().ok_or(KevyError::Store(kevy_store::StoreError::Overflow))?;
        self.incr_by(key, neg)
    }

    /// `STRLEN key` — length of the string value at `key`; 0 if
    /// absent. Errors on wrong type.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type.
    pub fn strlen(&self, key: &[u8]) -> KevyResult<usize> {
        self.wshard(key).store.strlen(key).map_err(store_err)
    }

    /// `APPEND key data` — append `data` to the string at `key`.
    /// Creates the key if absent. Returns the new total length.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type;
    /// also
    /// `KevyError::Closed` after `Store::shutdown`, `KevyError::ReadOnly` on
    /// a replica, and `KevyError::Io` when the AOF append fails.
    pub fn append(&self, key: &[u8], data: &[u8]) -> KevyResult<usize> {
        ensure_writable(self)?;
        let mut g = self.wshard(key);
        let new_len = g.store.append(key, data).map_err(store_err)?;
        commit_write(&mut g, &[b"APPEND", key, data])?;
        Ok(new_len)
    }

    // ---- hash conditional set ---------------------------------------

    /// `HSETNX key field value` — set the hash field only if it
    /// does not already exist. Returns `true` when set; `false`
    /// when the field existed.
    ///
    /// # Errors
    ///
    /// Fails with `StoreError::WrongType` when `key` holds another type;
    /// also
    /// `KevyError::Closed` after `Store::shutdown`, `KevyError::ReadOnly` on
    /// a replica, and `KevyError::Io` when the AOF append fails.
    pub fn hsetnx(&self, key: &[u8], field: &[u8], value: &[u8]) -> KevyResult<bool> {
        ensure_writable(self)?;
        let mut g = self.wshard(key);
        let ok = g.store.hsetnx(key, field, value).map_err(store_err)?;
        if ok {
            commit_write(&mut g, &[b"HSETNX", key, field, value])?;
        }
        Ok(ok)
    }

    // ---- TTL units --------------------------------------------------

    /// `TTL key` — TTL in **seconds**, rounded to the nearest second as
    /// Redis rounds it (1.5 s left reads 2). `-1` when the key has no
    /// TTL; `-2` when absent.
    pub fn ttl_secs(&self, key: &[u8]) -> i64 {
        let ms = self.ttl_ms(key);
        if ms < 0 { ms } else { (ms + 500) / 1000 }
    }
}
