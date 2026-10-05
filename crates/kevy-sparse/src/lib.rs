//! `kevy-sparse` — an array indexed by any `u64` below `u64::MAX`, where an
//! unset index costs nothing and a set one costs its value plus one bit.
//!
//! The index space is cut into chunks of 256 slots. Only chunks holding at
//! least one value exist; they sit in a directory sorted by chunk number,
//! split into leaves of at most 256 chunks. A chunk is a 256-bit occupancy
//! bitmap and its values packed in index order, so a value's position is a
//! popcount over at most four words.
//!
//! # Why this shape
//!
//! * **Empty slots inside a live chunk cost one bit**, not the size of an
//!   `Option<V>`; a chunk with one value is 32 bytes of bitmap.
//! * **Index order is the storage order.** Range reads walk the chunk
//!   vector and the bitmaps forwards or backwards without sorting or
//!   hashing anything.
//! * **No directory proportional to the index space.** A value at index
//!   10¹⁸ adds one chunk, the same as a value at index 0.
//! * **Copy-on-write per chunk.** Chunks are behind [`Arc`]:
//!   cloning an array copies the directory and bumps refcounts, and the
//!   first write to a shared chunk copies that chunk alone (at most 256
//!   values).
//!
//! A chunk of 256 keeps the two costs that grow with it small: inserting
//! a new value moves the values after it in its chunk, and a write to a
//! shared chunk copies the chunk. Leaves bound what adding or dropping a
//! chunk moves, so values scattered over the whole index space cost the
//! same per write as packed ones. Lookup first guesses that the chunks
//! are contiguous (true of an array filled in index order, one probe) and
//! falls back to a binary search over the leaves, then within one.
//!
//! # Complexity
//!
//! | operation | cost |
//! |---|---|
//! | [`SparseArray::get`] | O(1) when the chunks are contiguous, else O(log chunks) |
//! | [`SparseArray::insert`], [`SparseArray::remove`] | the same, plus moving up to 255 values in the chunk and, for a new or emptied chunk, up to 255 chunks in its leaf (a leaf split or merge also moves the leaf list) |
//! | [`SparseArray::range`] | the same seek, then O(1) per item |
//! | [`SparseArray::remove_range`] | O(chunks touched + values removed) |
//! | [`SparseArray::len`], [`SparseArray::count`] | O(1) |
//!
//! Constraints: pure Rust, zero dependencies, `no_std`-capable behind the
//! `alloc` feature, `#![forbid(unsafe_code)]`.
//!
//! ```
//! use kevy_sparse::SparseArray;
//!
//! let mut a = SparseArray::new();
//! a.insert(5, "five");
//! a.insert(1_000_000, "a million");
//! assert_eq!(a.get(5), Some(&"five"));
//! assert_eq!(a.get(6), None);
//! assert_eq!((a.count(), a.len()), (2, 1_000_001), "count: values; len: highest index + 1");
//! let back: Vec<_> = a.range(0, u64::MAX - 1).rev().collect();
//! assert_eq!(back, [(1_000_000, &"a million"), (5, &"five")]);
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

mod dir;
mod range;
mod runs;
mod slots;

use alloc::sync::Arc;

use dir::{Chunk, Dir};
pub use range::Range;
pub use runs::Runs;
use slots::{SHIFT, SLOTS, Slots};

/// Slots per chunk: the unit [`SparseArray::chunks`] counts in.
pub const CHUNK_SLOTS: u64 = SLOTS;

/// A sparse array of `V` indexed by `0..u64::MAX`.
pub struct SparseArray<V> {
    dir: Dir<V>,
    count: u64,
}

impl<V> Clone for SparseArray<V> {
    /// Shares every chunk; a later write copies only the chunk it touches.
    fn clone(&self) -> Self {
        Self { dir: self.dir.clone(), count: self.count }
    }
}

impl<V> Default for SparseArray<V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<V: core::fmt::Debug> core::fmt::Debug for SparseArray<V> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_map().entries(self.range(0, u64::MAX - 1)).finish()
    }
}

/// `i`'s chunk number and offset within it.
fn split(i: u64) -> (u64, u32) {
    (i >> SHIFT, (i & (SLOTS - 1)) as u32)
}

impl<V> SparseArray<V> {
    /// An empty array; allocates nothing.
    #[must_use]
    pub const fn new() -> Self {
        Self { dir: Dir::new(), count: 0 }
    }

    /// How many indices hold a value.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.count
    }

    /// Whether no index holds a value.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The highest index holding a value, plus one; 0 when empty.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.dir.last().map_or(0, |c| {
            let (top, _) = c.slots.prev_at((SLOTS - 1) as u32).expect("chunks are never empty");
            (c.id << SHIFT) + u64::from(top) + 1
        })
    }

    /// How many chunks exist: occupied chunks of [`CHUNK_SLOTS`] slots.
    #[must_use]
    pub fn chunks(&self) -> usize {
        self.dir.len()
    }

    /// The value at `i`.
    #[must_use]
    pub fn get(&self, i: u64) -> Option<&V> {
        let (id, off) = split(i);
        let p = self.dir.find(id).ok()?;
        self.dir.at(p).slots.get(off)
    }

    /// The values at `lo..=hi` in index order, `(index, value)`; reverse it
    /// for descending order. Empty when `lo > hi`.
    #[must_use]
    pub fn range(&self, lo: u64, hi: u64) -> Range<'_, V> {
        Range::new(&self.dir, lo, hi)
    }

    /// The values at `lo..=hi` a chunk at a time, each chunk's as one
    /// slice in index order, without their indices: a walk that needs only
    /// the values pays per chunk, not per value. Reverse it for the chunks
    /// in descending order. Empty when `lo > hi`.
    #[must_use]
    pub fn runs(&self, lo: u64, hi: u64) -> Runs<'_, V> {
        Runs::new(&self.dir, lo, hi)
    }
}

impl<V: Clone> SparseArray<V> {
    /// Set index `i` to `v`; the previous value, if any.
    ///
    /// # Panics
    ///
    /// If `i` is `u64::MAX`, which would make [`len`](Self::len) overflow.
    pub fn insert(&mut self, i: u64, v: V) -> Option<V> {
        assert!(i < u64::MAX, "index u64::MAX is outside the array");
        let (id, off) = split(i);
        let p = match self.dir.find(id) {
            Ok(p) => p,
            Err(p) => self.dir.insert(p, Chunk { id, slots: Arc::new(Slots::new()) }),
        };
        let old = Arc::make_mut(&mut self.dir.at_mut(p).slots).insert(off, v);
        self.count += u64::from(old.is_none());
        old
    }

    /// Clear index `i`; its value, if it held one.
    pub fn remove(&mut self, i: u64) -> Option<V> {
        let (id, off) = split(i);
        let p = self.dir.find(id).ok()?;
        let slots = &mut self.dir.at_mut(p).slots;
        slots.get(off)?;
        let old = Arc::make_mut(slots).remove(off);
        self.count -= 1;
        if slots.len() == 0 {
            self.dir.remove(p);
        }
        old
    }

    /// Clear every index in `lo..=hi`; how many held a value. Nothing when
    /// `lo > hi`.
    pub fn remove_range(&mut self, lo: u64, hi: u64) -> u64 {
        if lo > hi {
            return 0;
        }
        let ((lo_id, lo_off), (hi_id, hi_off)) = (split(lo), split(hi));
        let mut removed = 0;
        self.dir.retain_span(lo_id, hi_id, |c| {
            let s = if c.id == lo_id { lo_off } else { 0 };
            let e = if c.id == hi_id { hi_off } else { (SLOTS - 1) as u32 };
            if s == 0 && e == (SLOTS - 1) as u32 {
                removed += c.slots.len();
                return false;
            }
            if c.slots.next_at(s).is_some_and(|(o, _)| o <= e) {
                removed += Arc::make_mut(&mut c.slots).remove_span(s, e);
            }
            c.slots.len() > 0
        });
        self.count -= removed as u64;
        removed as u64
    }
}

#[cfg(test)]
mod tests;
