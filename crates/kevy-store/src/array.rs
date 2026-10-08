//! [`ArrayData`], the value of an array key: a sparse `u64`-indexed array
//! of byte strings plus the insert cursor that `ARINSERT`, `ARRING` and
//! `ARSEEK` move.
//!
//! The values sit in a [`kevy_sparse::SparseArray`]: chunks of 256 slots
//! with occupancy bitmaps, shared copy-on-write per chunk, so a snapshot
//! taken while the array keeps changing pays for the chunks written, not
//! the whole array. The heap bytes of the values are counted as they come
//! and go, which keeps the weight an O(1) question.

use crate::array_value::{ArrayValue, classify};
#[cfg(not(feature = "std"))]
use crate::nostd_prelude::*;
use kevy_bytes::Scalar;
use kevy_sparse::SparseArray;

/// The highest index an array holds: `u64::MAX` itself is not one, so
/// that the length (highest index + 1) fits a `u64`.
///
/// ```
/// assert_eq!(kevy_store::ARRAY_MAX_INDEX, u64::MAX - 1);
/// ```
pub const ARRAY_MAX_INDEX: u64 = u64::MAX - 1;

/// Slots per chunk of an array: the unit [`ArrayData::chunks`] counts in.
///
/// ```
/// assert_eq!(kevy_store::ARRAY_CHUNK_SLOTS, 256);
/// ```
pub const ARRAY_CHUNK_SLOTS: u64 = kevy_sparse::CHUNK_SLOTS;

/// What a chunk's directory entry costs: a chunk holding one value keeps
/// that value in it.
const ENTRY_BYTES: u64 = 32;
/// What a chunk costs more once it holds two values: the shared box header
/// (16), the bitmap (32) and the value vector's header (24).
const BLOCK_BYTES: u64 = 72;

/// The value of an array key.
///
/// ```
/// use kevy_store::Store;
/// let mut s = Store::new();
/// s.arset(b"a", 10, &[b"x".as_slice(), b"y".as_slice()])?;
/// let a = s.array(b"a")?.expect("created");
/// assert_eq!((a.count(), a.len(), a.get(11)), (2, 12, Some(kevy_store::ArrayValue::Bytes(b"y"))));
/// # Ok::<(), kevy_store::StoreError>(())
/// ```
#[derive(Clone, Debug, Default)]
pub struct ArrayData {
    items: SparseArray<Scalar>,
    cursor: u64,
    /// Heap bytes of the values that spilled out of line.
    heap: u64,
}

impl ArrayData {
    /// The value at `i`.
    ///
    /// ```
    /// # let mut s = kevy_store::Store::new();
    /// s.arset(b"a", 3, &[b"v".as_slice()])?;
    /// let a = s.array(b"a")?.expect("created");
    /// assert_eq!((a.get(3), a.get(4)), (Some(kevy_store::ArrayValue::Bytes(b"v")), None));
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    #[must_use]
    pub fn get(&self, i: u64) -> Option<ArrayValue<'_>> {
        self.items.get(i).map(Scalar::get)
    }

    /// How many indices hold a value (`ARCOUNT`).
    ///
    /// ```
    /// # let mut s = kevy_store::Store::new();
    /// s.arset(b"a", 7, &[b"v".as_slice()])?;
    /// assert_eq!(s.array(b"a")?.expect("created").count(), 1);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    #[must_use]
    pub fn count(&self) -> u64 {
        self.items.count()
    }

    /// The highest index holding a value, plus one (`ARLEN`).
    ///
    /// ```
    /// # let mut s = kevy_store::Store::new();
    /// s.arset(b"a", 7, &[b"v".as_slice()])?;
    /// assert_eq!(s.array(b"a")?.expect("created").len(), 8);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    #[must_use]
    pub fn len(&self) -> u64 {
        self.items.len()
    }

    /// Whether no index holds a value; a stored array never is.
    ///
    /// ```
    /// assert!(kevy_store::ArrayData::default().is_empty());
    /// ```
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Where the next `ARINSERT` writes (`ARNEXT`).
    ///
    /// ```
    /// # let mut s = kevy_store::Store::new();
    /// s.arinsert(b"a", &[b"x".as_slice(), b"y".as_slice()])?;
    /// assert_eq!(s.array(b"a")?.expect("created").cursor(), 2);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    #[must_use]
    pub fn cursor(&self) -> u64 {
        self.cursor
    }

    /// How many chunks of [`ARRAY_CHUNK_SLOTS`] slots hold values.
    ///
    /// ```
    /// # let mut s = kevy_store::Store::new();
    /// s.arset(b"a", 0, &[b"x".as_slice()])?;
    /// s.arset(b"a", 1 << 40, &[b"y".as_slice()])?;
    /// assert_eq!(s.array(b"a")?.expect("created").chunks(), 2);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    #[must_use]
    pub fn chunks(&self) -> usize {
        self.items.chunks()
    }

    /// The values at `lo..=hi` in index order; reverse it for descending.
    /// Empty when `lo > hi`.
    ///
    /// ```
    /// # let mut s = kevy_store::Store::new();
    /// s.arset(b"a", 2, &[b"x".as_slice()])?;
    /// s.arset(b"a", 9, &[b"y".as_slice()])?;
    /// let a = s.array(b"a")?.expect("created");
    /// let back: Vec<u64> = a.range(0, 100).rev().map(|(i, _)| i).collect();
    /// assert_eq!(back, [9, 2]);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    pub fn range(
        &self,
        lo: u64,
        hi: u64,
    ) -> impl DoubleEndedIterator<Item = (u64, ArrayValue<'_>)> {
        self.items.range(lo, hi).map(|(i, v)| (i, v.get()))
    }

    /// The values at `lo..=hi` in index order, without their indices;
    /// reverse it for descending. A walk that needs no index pays per
    /// chunk for finding the values, not per value.
    ///
    /// ```
    /// # let mut s = kevy_store::Store::new();
    /// s.arset(b"a", 2, &[b"x".as_slice()])?;
    /// s.arset(b"a", 900, &[b"7".as_slice()])?;
    /// let a = s.array(b"a")?.expect("created");
    /// let back: Vec<_> = a.values(0, 1000).rev().collect();
    /// assert_eq!(back, [kevy_store::ArrayValue::Int(7), kevy_store::ArrayValue::Bytes(b"x")]);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    pub fn values(&self, lo: u64, hi: u64) -> impl DoubleEndedIterator<Item = ArrayValue<'_>> {
        self.items.runs(lo, hi).flat_map(|run| run.iter().map(Scalar::get))
    }

    /// Bytes the array holds on the heap: chunks, value slots and the
    /// values that do not fit a slot.
    pub(crate) fn weight(&self) -> u64 {
        let slots = self.items.count().saturating_mul(core::mem::size_of::<Scalar>() as u64);
        let entries = (self.items.chunks() as u64).saturating_mul(ENTRY_BYTES);
        entries + (self.items.blocks() as u64).saturating_mul(BLOCK_BYTES) + slots + self.heap
    }

    /// Set index `i`; whether it was empty.
    pub(crate) fn set(&mut self, i: u64, v: &[u8]) -> bool {
        let v = classify(v);
        self.heap += v.heap_bytes() as u64;
        match self.items.insert(i, v) {
            Some(old) => {
                self.heap -= old.heap_bytes() as u64;
                false
            }
            None => true,
        }
    }

    /// Set index `i` to a value already in stored form (read back from a
    /// record that kept it).
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(crate) fn set_scalar(&mut self, i: u64, v: Scalar) {
        self.heap += v.heap_bytes() as u64;
        if let Some(old) = self.items.insert(i, v) {
            self.heap -= old.heap_bytes() as u64;
        }
    }

    /// Clear index `i`; whether it held a value.
    pub(crate) fn clear(&mut self, i: u64) -> bool {
        self.items.remove(i).inspect(|old| self.heap -= old.heap_bytes() as u64).is_some()
    }

    /// Clear `lo..=hi`; how many values went.
    pub(crate) fn clear_range(&mut self, lo: u64, hi: u64) -> u64 {
        // the gone values' heap bytes are read before the chunks go
        let gone: u64 = self.items.range(lo, hi).map(|(_, v)| v.heap_bytes() as u64).sum();
        self.heap -= gone;
        self.items.remove_range(lo, hi)
    }

    pub(crate) fn set_cursor(&mut self, at: u64) {
        self.cursor = at;
    }

    /// `ARRING`: keep the array a ring of `size` slots, then write `vals`
    /// at the cursor, wrapping it modulo `size`; the last index written.
    pub(crate) fn ring(&mut self, size: u64, vals: &[&[u8]]) -> u64 {
        let len = self.len();
        if len != size && (size < len || (0 < self.cursor && self.cursor < len)) {
            self.relayout(size, len);
        }
        let mut last = 0;
        for v in vals {
            if self.cursor >= size {
                self.cursor %= size;
            }
            self.set(self.cursor, v);
            last = self.cursor;
            self.cursor += 1;
        }
        last
    }

    /// Keep the newest run of values going back from the cursor (at most
    /// `size`, up to the first empty slot) and move them, oldest first, to
    /// `0..`; everything else goes.
    fn relayout(&mut self, size: u64, len: u64) {
        let want = size.min(self.count());
        let mut kept: Vec<Scalar> = Vec::new();
        // indices run up to u64::MAX - 1, so the modular steps go wide
        let wide = u128::from(len);
        let newest = (u128::from(self.cursor) % wide + wide - 1) % wide;
        for k in 0..want {
            let i = ((newest + wide - u128::from(k)) % wide) as u64;
            match self.items.get(i) {
                Some(v) => kept.push(v.clone()),
                None => break,
            }
        }
        *self = Self::default();
        for (i, v) in kept.into_iter().rev().enumerate() {
            self.heap += v.heap_bytes() as u64;
            self.items.insert(i as u64, v);
        }
        self.cursor = self.count();
    }
}
