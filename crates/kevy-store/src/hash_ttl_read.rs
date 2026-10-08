//! Reading hash field deadlines: as stored, as time left, as the instant.

#[cfg(not(feature = "std"))]
use crate::nostd_prelude::*;
use crate::{Store, StoreError, now_unix_ms};

impl Store {
    /// Each field's absolute deadline (unix ms) as stored, `None` for a
    /// field with no TTL. A read with no side effects: unlike [`Self::hpttl`]
    /// it purges nothing, so a deadline already passed is still reported,
    /// and removing that field stays the expiry sweep's job.
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// s.hset(b"h", &[(b"f", b"v"), (b"g", b"w")]).unwrap();
    /// let at = kevy_store::now_unix_ms() + 60_000;
    /// s.hexpire_at(b"h", &[b"f"], at, kevy_store::HExpireCond::Always).unwrap();
    /// assert_eq!(s.hash_field_deadlines(b"h", &[b"f", b"g"]), [Some(at), None]);
    /// ```
    pub fn hash_field_deadlines(&self, key: &[u8], fields: &[&[u8]]) -> Vec<Option<u64>> {
        let per_key = self.hfttl.get(key);
        fields.iter().map(|f| per_key.and_then(|m| m.get(*f)).copied()).collect()
    }

    /// Remaining TTL per field: `-2` key/field missing, `-1` no TTL,
    /// else remaining ms.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `key` holds a value that is not
    /// a hash.
    pub fn hpttl(&mut self, key: &[u8], fields: &[&[u8]]) -> Result<Vec<i64>, StoreError> {
        let mut v = Vec::with_capacity(fields.len());
        self.hpttl_each(key, fields, |t| v.push(t))?;
        Ok(v)
    }

    /// [`Self::hpttl`], each field's answer handed to `f` in request
    /// order. An error comes before any answer.
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// s.hset(b"h", &[(b"f".as_slice(), b"v".as_slice())])?;
    /// let mut got = Vec::new();
    /// s.hpttl_each(b"h", &[b"f", b"x"], |t| got.push(t))?;
    /// assert_eq!(got, [-1, -2]);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `key` holds a value that is not
    /// a hash; `f` is not called.
    pub fn hpttl_each(
        &mut self,
        key: &[u8],
        fields: &[&[u8]],
        f: impl FnMut(i64),
    ) -> Result<(), StoreError> {
        let now = now_unix_ms();
        self.per_field_deadline(key, fields, |d| d.saturating_sub(now) as i64, f)
    }

    /// The unix-ms deadline per field: `-2` key/field missing, `-1` no TTL.
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// s.hset(b"h", &[(b"f".as_slice(), b"v".as_slice())])?;
    /// s.hexpire_at(b"h", &[b"f"], 4_102_444_800_999, kevy_store::HExpireCond::Always)?;
    /// assert_eq!(s.hexpire_time(b"h", &[b"f", b"x"])?, [4_102_444_800_999, -2]);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `key` holds a value that is not
    /// a hash.
    pub fn hexpire_time(&mut self, key: &[u8], fields: &[&[u8]]) -> Result<Vec<i64>, StoreError> {
        let mut v = Vec::with_capacity(fields.len());
        self.hexpire_time_each(key, fields, |t| v.push(t))?;
        Ok(v)
    }

    /// [`Self::hexpire_time`], each field's answer handed to `f` in
    /// request order. An error comes before any answer.
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// s.hset(b"h", &[(b"f".as_slice(), b"v".as_slice())])?;
    /// let mut got = Vec::new();
    /// s.hexpire_time_each(b"h", &[b"f"], |t| got.push(t))?;
    /// assert_eq!(got, [-1]);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `key` holds a value that is not
    /// a hash; `f` is not called.
    pub fn hexpire_time_each(
        &mut self,
        key: &[u8],
        fields: &[&[u8]],
        f: impl FnMut(i64),
    ) -> Result<(), StoreError> {
        self.per_field_deadline(key, fields, |d| d as i64, f)
    }

    fn per_field_deadline(
        &mut self,
        key: &[u8],
        fields: &[&[u8]],
        shown: impl Fn(u64) -> i64,
        mut f: impl FnMut(i64),
    ) -> Result<(), StoreError> {
        self.purge_hash_ttl(key);
        for field in fields {
            if !self.hash_has_field(key, field)? {
                f(-2);
                continue;
            }
            f(self.hfttl.get(key).and_then(|m| m.get(*field)).map_or(-1, |&d| shown(d)));
        }
        Ok(())
    }
}
