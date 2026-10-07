//! `Store` array commands: the reads go through [`Store::array`], the
//! writes are one method each. Index bounds are the caller's to check
//! first (they decide the error text); a write whose indices would pass
//! [`ARRAY_MAX_INDEX`] changes nothing and returns
//! [`StoreError::OutOfRange`].

use crate::array::{ARRAY_MAX_INDEX, ArrayData};
#[cfg(not(feature = "std"))]
use crate::nostd_prelude::*;
use crate::value::{SmallBytes, Value};
use crate::{Entry, Store, StoreError};
use alloc::sync::Arc;

impl Store {
    /// The array at `key`; `None` when the key is absent.
    ///
    /// ```
    /// use kevy_store::{Store, StoreError};
    /// let mut s = Store::new();
    /// assert!(s.array(b"a")?.is_none());
    /// s.arset(b"a", 0, &[b"v".as_slice()])?;
    /// assert_eq!(s.array(b"a")?.map(|a| a.count()), Some(1));
    /// s.set(b"str", b"x".to_vec(), None, kevy_store::SetCondition::Always);
    /// assert!(matches!(s.array(b"str"), Err(StoreError::WrongType)));
    /// # Ok::<(), StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `key` holds a value that is not
    /// an array.
    pub fn array(&mut self, key: &[u8]) -> Result<Option<&ArrayData>, StoreError> {
        match self.read_entry(key, crate::value_cold::COLD_TAG_ARRAY)? {
            None => Ok(None),
            Some(e) => match &e.value {
                Value::Array(a) => Ok(Some(a.as_ref())),
                _ => Err(StoreError::WrongType),
            },
        }
    }

    /// The slot of the array at `key`, made empty first when `create`;
    /// `None` when absent and not created.
    fn array_slot(&mut self, key: &[u8], create: bool) -> Result<Option<usize>, StoreError> {
        self.thaw(key, crate::value_cold::COLD_TAG_ARRAY)?;
        if let Some(slot) = self.live_slot(key) {
            return match self.map.slot(slot).map(|(_, e)| &e.value) {
                Some(Value::Array(_)) => Ok(Some(slot)),
                _ => Err(StoreError::WrongType),
            };
        }
        if !create {
            return Ok(None);
        }
        let fresh = Entry::new(Value::Array(Arc::default()), None);
        Ok(Some(self.insert_entry_at(SmallBytes::from_slice(key), fresh).0))
    }

    /// Run `f` on the array at `slot`, then charge its new weight; drops
    /// the key when `f` leaves it empty.
    fn with_array<T>(&mut self, key: &[u8], slot: usize, f: impl FnOnce(&mut ArrayData) -> T) -> T {
        let e = self.map.entry_at_mut(key, slot).expect("array_slot found it");
        let Value::Array(a) = &mut e.value else { unreachable!("array_slot checked the type") };
        let a = Arc::make_mut(a);
        let out = f(a);
        if a.is_empty() {
            self.remove_emptied(key);
        } else {
            self.reweigh_at(slot, None);
        }
        out
    }

    /// `ARSET`: write `vals` at `start`, `start + 1`, …; how many of those
    /// indices were empty.
    ///
    /// ```
    /// # let mut s = kevy_store::Store::new();
    /// assert_eq!(s.arset(b"a", 5, &[b"x".as_slice(), b"y".as_slice()])?, 2);
    /// assert_eq!(s.arset(b"a", 6, &[b"Y".as_slice(), b"z".as_slice()])?, 1);
    /// assert!(s.arset(b"a", kevy_store::ARRAY_MAX_INDEX, &[b"p".as_slice(), b"q".as_slice()]).is_err());
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::OutOfRange`] when the last index written would
    /// pass [`ARRAY_MAX_INDEX`], and [`StoreError::WrongType`] when `key` holds
    /// a value that is not an array.
    ///
    /// # Panics
    ///
    /// Never panics: the array slot it asks for is created when absent.
    pub fn arset(&mut self, key: &[u8], start: u64, vals: &[&[u8]]) -> Result<u64, StoreError> {
        let Some(n) = (vals.len() as u64).checked_sub(1) else { return Ok(0) };
        if start.checked_add(n).is_none_or(|end| end > ARRAY_MAX_INDEX) {
            return Err(StoreError::OutOfRange);
        }
        let slot = self.array_slot(key, true)?.expect("created");
        Ok(self.with_array(key, slot, |a| {
            vals.iter().zip(start..).map(|(v, i)| u64::from(a.set(i, v))).sum()
        }))
    }

    /// `ARMSET`: write each `(index, value)` in order; how many indices
    /// were empty.
    ///
    /// ```
    /// # let mut s = kevy_store::Store::new();
    /// assert_eq!(s.armset(b"a", &[(0, b"a".as_slice()), (9, b"b".as_slice()), (0, b"c".as_slice())])?, 2);
    /// assert_eq!(s.array(b"a")?.expect("created").get(0), Some(kevy_store::ArrayValue::Bytes(b"c")));
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::OutOfRange`] when an index is past
    /// [`ARRAY_MAX_INDEX`], and [`StoreError::WrongType`] when `key` holds a
    /// value that is not an array. Nothing is written on an error.
    ///
    /// # Panics
    ///
    /// Never panics: the array slot it asks for is created when absent.
    pub fn armset(&mut self, key: &[u8], pairs: &[(u64, &[u8])]) -> Result<u64, StoreError> {
        if pairs.is_empty() {
            return Ok(0);
        }
        if pairs.iter().any(|&(i, _)| i > ARRAY_MAX_INDEX) {
            return Err(StoreError::OutOfRange);
        }
        let slot = self.array_slot(key, true)?.expect("created");
        Ok(self.with_array(key, slot, |a| pairs.iter().map(|&(i, v)| u64::from(a.set(i, v))).sum()))
    }

    /// `ARDEL`: clear each index; how many held a value. The key goes
    /// when its last value does.
    ///
    /// ```
    /// # let mut s = kevy_store::Store::new();
    /// s.arset(b"a", 0, &[b"x".as_slice(), b"y".as_slice()])?;
    /// assert_eq!(s.ardel(b"a", &[1, 1, 7])?, 1);
    /// assert_eq!(s.ardel(b"a", &[0])?, 1);
    /// assert!(s.array(b"a")?.is_none());
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `key` holds a value that is not
    /// an array.
    pub fn ardel(&mut self, key: &[u8], indices: &[u64]) -> Result<u64, StoreError> {
        let Some(slot) = self.array_slot(key, false)? else { return Ok(0) };
        Ok(self.with_array(key, slot, |a| indices.iter().map(|&i| u64::from(a.clear(i))).sum()))
    }

    /// `ARDELRANGE`: clear each inclusive span, either way round; how many
    /// values went.
    ///
    /// ```
    /// # let mut s = kevy_store::Store::new();
    /// s.arset(b"a", 0, &[b"a".as_slice(), b"b".as_slice(), b"c".as_slice(), b"d".as_slice()])?;
    /// assert_eq!(s.ardelrange(b"a", &[(2, 0), (3, 3)])?, 4);
    /// assert!(s.array(b"a")?.is_none());
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `key` holds a value that is not
    /// an array.
    pub fn ardelrange(&mut self, key: &[u8], spans: &[(u64, u64)]) -> Result<u64, StoreError> {
        let Some(slot) = self.array_slot(key, false)? else { return Ok(0) };
        Ok(self.with_array(key, slot, |a| {
            spans.iter().map(|&(x, y)| a.clear_range(x.min(y), x.max(y))).sum()
        }))
    }

    /// `ARINSERT`: write `vals` from the cursor on, moving it past them;
    /// the last index written. The key is created when absent.
    ///
    /// ```
    /// # let mut s = kevy_store::Store::new();
    /// assert_eq!(s.arinsert(b"a", &[b"x".as_slice(), b"y".as_slice()])?, 1);
    /// assert_eq!(s.arinsert(b"a", &[b"z".as_slice()])?, 2);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::OutOfRange`] when `vals` is empty or the last
    /// index written would pass [`ARRAY_MAX_INDEX`], and
    /// [`StoreError::WrongType`] when `key` holds a value that is not an array.
    ///
    /// # Panics
    ///
    /// Never panics: the array slot it asks for is created when absent.
    pub fn arinsert(&mut self, key: &[u8], vals: &[&[u8]]) -> Result<u64, StoreError> {
        let Some(n) = (vals.len() as u64).checked_sub(1) else {
            return Err(StoreError::OutOfRange);
        };
        let cursor = self.array(key)?.map_or(0, ArrayData::cursor);
        if cursor.checked_add(n).is_none_or(|end| end > ARRAY_MAX_INDEX) {
            return Err(StoreError::OutOfRange);
        }
        let slot = self.array_slot(key, true)?.expect("created");
        Ok(self.with_array(key, slot, |a| {
            for (v, i) in vals.iter().zip(cursor..) {
                a.set(i, v);
            }
            a.set_cursor(cursor + n + 1);
            cursor + n
        }))
    }

    /// `ARRING`: keep the array a ring of `size` slots (`size` ≥ 1) and
    /// write `vals` at the cursor, wrapping it; the last index written.
    ///
    /// ```
    /// # let mut s = kevy_store::Store::new();
    /// assert_eq!(s.arring(b"a", 2, &[b"x".as_slice(), b"y".as_slice(), b"z".as_slice()])?, 0);
    /// let a = s.array(b"a")?.expect("created");
    /// assert_eq!((a.get(0), a.get(1), a.cursor()), (Some(kevy_store::ArrayValue::Bytes(b"z")), Some(kevy_store::ArrayValue::Bytes(b"y")), 1));
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::OutOfRange`] when `size` is 0 or `vals` is empty,
    /// and [`StoreError::WrongType`] when `key` holds a value that is not an
    /// array.
    ///
    /// # Panics
    ///
    /// Never panics: the array slot it asks for is created when absent.
    pub fn arring(&mut self, key: &[u8], size: u64, vals: &[&[u8]]) -> Result<u64, StoreError> {
        if size == 0 || vals.is_empty() {
            return Err(StoreError::OutOfRange);
        }
        let slot = self.array_slot(key, true)?.expect("created");
        Ok(self.with_array(key, slot, |a| a.ring(size, vals)))
    }

    /// Install an array read back from a snapshot or a replica's full
    /// sync: its `(index, value)` pairs (any order, indices up to
    /// [`ARRAY_MAX_INDEX`]) and its cursor. Nothing is installed when
    /// there are no values, as no stored array is empty.
    ///
    /// ```
    /// # let mut s = kevy_store::Store::new();
    /// s.load_array(b"a".to_vec(), vec![(4, b"x".to_vec()), (1, b"y".to_vec())], 9, None);
    /// let a = s.array(b"a")?.expect("loaded");
    /// assert_eq!((a.count(), a.len(), a.cursor()), (2, 5, 9));
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    pub fn load_array(
        &mut self,
        key: Vec<u8>,
        items: Vec<(u64, Vec<u8>)>,
        cursor: u64,
        ttl_ms: Option<u64>,
    ) {
        let mut a = ArrayData::default();
        for (i, v) in items {
            a.set(i, &v);
        }
        if a.is_empty() {
            return;
        }
        a.set_cursor(cursor);
        self.insert_loaded(key, Value::Array(Arc::new(a)), ttl_ms);
    }

    /// `ARSEEK`: move the cursor of an existing array; `false` when the
    /// key is absent (nothing is created).
    ///
    /// ```
    /// # let mut s = kevy_store::Store::new();
    /// assert!(!s.arseek(b"a", 4)?);
    /// s.arset(b"a", 0, &[b"x".as_slice()])?;
    /// assert!(s.arseek(b"a", 4)?);
    /// assert_eq!(s.array(b"a")?.expect("kept").cursor(), 4);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `key` holds a value that is not
    /// an array.
    pub fn arseek(&mut self, key: &[u8], at: u64) -> Result<bool, StoreError> {
        let Some(slot) = self.array_slot(key, false)? else { return Ok(false) };
        self.with_array(key, slot, |a| a.set_cursor(at));
        Ok(true)
    }
}
