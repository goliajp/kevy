//! The whole entry of a key with its deadline as Unix milliseconds — the
//! value `PEXPIRETIME` reports — for moving it to another key, another
//! shard or a file and back without the deadline drifting. The older
//! `*_with_ttl` forms carry the milliseconds remaining instead, rounded
//! down and re-anchored to a later now, which can move the deadline by a
//! millisecond.

#[cfg(not(feature = "std"))]
use crate::nostd_prelude::*;

use crate::clock::{deadline_at_unix_ms, deadline_unix_ms};
use crate::{Entry, SmallBytes, Store, Value, now_ns};

impl Store {
    /// Remove `key` and hand back its value and deadline (Unix ms, `None`
    /// for no deadline); `None` for a key that is not live. Write it
    /// elsewhere with [`Self::put_with_deadline`].
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// s.set(b"k", b"v".to_vec(), None, kevy_store::SetCondition::Always);
    /// s.expire_at_unix_ms(b"k", 4_102_444_800_123);
    /// let (v, at) = s.take_with_deadline(b"k").unwrap();
    /// assert_eq!(at, Some(4_102_444_800_123));
    /// s.put_with_deadline(b"k2".to_vec(), v, at);
    /// assert_eq!(s.pexpire_time(b"k2"), 4_102_444_800_123);
    /// assert_eq!(s.dbsize(), 1);
    /// ```
    ///
    /// # Panics
    ///
    /// If the value is cold and cannot be read back from the tier;
    /// [`Self::try_take_with_deadline`] reports that as an error instead.
    pub fn take_with_deadline(&mut self, key: &[u8]) -> Option<(Value, Option<u64>)> {
        self.try_take_with_deadline(key).expect("a cold value could not be read back")
    }

    /// [`Self::take_with_deadline`], reporting a cold value it cannot read
    /// back.
    ///
    /// # Errors
    ///
    /// [`crate::StoreError::ColdUnreadable`] when the value is cold and
    /// cannot be read back from the tier; the key is left as it was.
    pub fn try_take_with_deadline(
        &mut self,
        key: &[u8],
    ) -> Result<Option<(Value, Option<u64>)>, crate::StoreError> {
        let now = now_ns();
        let taken = self.take_entry(key, now)?;
        let wall = crate::stream::now_unix_ns();
        Ok(taken.map(|(v, at)| (v, at.map(|d| deadline_unix_ms(d, now, wall)))))
    }

    /// A copy of `key`'s value and its deadline (Unix ms), the key left in
    /// place.
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// s.set(b"k", b"v".to_vec(), None, kevy_store::SetCondition::Always);
    /// s.expire_at_unix_ms(b"k", 99_999_999_999_999);
    /// let (v, at) = s.clone_with_deadline(b"k").unwrap();
    /// s.put_with_deadline(b"k2".to_vec(), v, at);
    /// assert_eq!(s.pexpire_time(b"k2"), 99_999_999_999_999);
    /// assert_eq!(s.pexpire_time(b"k"), 99_999_999_999_999);
    /// ```
    ///
    /// # Panics
    ///
    /// If the value is cold and cannot be read back from the tier;
    /// [`Self::try_clone_with_deadline`] reports that as an error instead.
    pub fn clone_with_deadline(&mut self, key: &[u8]) -> Option<(Value, Option<u64>)> {
        self.try_clone_with_deadline(key).expect("a cold value could not be read back")
    }

    /// [`Self::clone_with_deadline`], reporting a cold value it cannot read
    /// back.
    ///
    /// # Errors
    ///
    /// [`crate::StoreError::ColdUnreadable`] when the value is cold and
    /// cannot be read back from the tier.
    pub fn try_clone_with_deadline(
        &mut self,
        key: &[u8],
    ) -> Result<Option<(Value, Option<u64>)>, crate::StoreError> {
        let now = now_ns();
        let cloned = self.clone_entry(key, now)?;
        let wall = crate::stream::now_unix_ns();
        Ok(cloned.map(|(v, at)| (v, at.map(|d| deadline_unix_ms(d, now, wall)))))
    }

    /// Write `value` at `key` with the deadline `deadline_ms` (Unix ms,
    /// `None` for none), replacing whatever the key held. A deadline
    /// already past leaves a key that is due at once.
    pub fn put_with_deadline(&mut self, key: Vec<u8>, value: Value, deadline_ms: Option<u64>) {
        let (now, wall) = (now_ns(), crate::stream::now_unix_ns());
        let at = deadline_ms.map(|ms| deadline_at_unix_ms(ms, now, wall));
        let entry = Entry::new(value, at);
        // drop any prior entry first so the accounting does not count it
        // twice
        self.remove_entry(&key);
        self.insert_entry(SmallBytes::from_vec(key), entry);
    }

    /// Visit every live entry as `(key, &value, deadline)`, the deadline in
    /// Unix ms.
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// s.set(b"k", b"v".to_vec(), None, kevy_store::SetCondition::Always);
    /// s.expire_at_unix_ms(b"k", 4_102_444_800_123);
    /// let mut seen = Vec::new();
    /// s.snapshot_each_at(|k, _, at| seen.push((k.to_vec(), at)));
    /// assert_eq!(seen, [(b"k".to_vec(), Some(4_102_444_800_123))]);
    /// ```
    pub fn snapshot_each_at<F: FnMut(&[u8], &Value, Option<u64>)>(&self, mut f: F) {
        let (now, wall) = (now_ns(), crate::stream::now_unix_ns());
        for (k, e) in self.map.iter() {
            if e.is_expired_at(now) {
                continue;
            }
            f(k.as_slice(), &e.value, e.expire_at_ns.map(|d| deadline_unix_ms(d, now, wall)));
        }
    }

    /// The value and packed deadline taken out of `key`, a cold stub
    /// materialized first.
    pub(crate) fn take_entry(
        &mut self,
        key: &[u8],
        now: u64,
    ) -> Result<Option<(Value, Option<core::num::NonZeroU64>)>, crate::StoreError> {
        if !self.reap(key, now) {
            return Ok(None);
        }
        // A cold stub cannot leave this shard (its ColdRef names THIS
        // shard's vlog) — materialize before shipping. `remove_entry`
        // then credits nothing (the value is hot after promotion).
        if matches!(self.map.get(key).map(|e| &e.value), Some(Value::Cold(_))) {
            self.promote_in_place(key)?;
        }
        Ok(self.remove_entry(key).map(|entry| (entry.value, entry.expire_at_ns)))
    }

    /// A copy of `key`'s value and its packed deadline.
    pub(crate) fn clone_entry(
        &mut self,
        key: &[u8],
        now: u64,
    ) -> Result<Option<(Value, Option<core::num::NonZeroU64>)>, crate::StoreError> {
        if !self.reap(key, now) {
            return Ok(None);
        }
        let Some(entry) = self.map.get(key) else { return Ok(None) };
        let at = entry.expire_at_ns;
        // Cloning a cold stub would alias its vlog record (two stubs,
        // one dead-note each — double credit). COPY-class callers get a
        // freshly materialized value instead; the original stays cold.
        if let Some(fresh) = self.tier_peek_value(key, &entry.value)? {
            return Ok(Some((fresh, at)));
        }
        Ok(Some((entry.value.clone(), at)))
    }
}
