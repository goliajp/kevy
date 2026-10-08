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
//!   `Option<V>`; a chunk with a single value has no bitmap at all and
//!   keeps the value in its directory entry.
//! * **Index order is the storage order.** Range reads walk the chunk
//!   vector and the bitmaps forwards or backwards without sorting or
//!   hashing anything.
//! * **No directory proportional to the index space.** A value at index
//!   10¹⁸ adds one chunk, the same as a value at index 0.
//! * **Copy-on-write per chunk.** A chunk of two or more values is a
//!   block behind [`Arc`](alloc::sync::Arc): cloning an array copies the
//!   directory (and the single values held in it) and bumps refcounts, and
//!   the first write to a shared block copies that block alone (at most
//!   256 values).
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

mod body;
mod dir;
mod range;
mod runs;
mod slots;

use body::Body;
use dir::{Chunk, Dir};
pub use range::Range;
pub use runs::Runs;
use slots::{SHIFT, SLOTS};

/// Slots per chunk: the unit [`SparseArray::chunks`] counts in.
///
/// ```
/// use kevy_sparse::{CHUNK_SLOTS, SparseArray};
/// let mut a = SparseArray::new();
/// a.insert(CHUNK_SLOTS - 1, ());
/// assert_eq!(a.chunks(), 1);
/// a.insert(CHUNK_SLOTS, ());
/// assert_eq!(a.chunks(), 2, "index CHUNK_SLOTS starts the next chunk");
/// ```
pub const CHUNK_SLOTS: u64 = SLOTS;

/// A sparse array of `V` indexed by `0..u64::MAX`.
///
/// ```
/// let mut a = kevy_sparse::SparseArray::new();
/// a.insert(u64::MAX - 1, 1u8);
/// assert_eq!(a.get(u64::MAX - 1), Some(&1));
/// assert_eq!((a.count(), a.chunks()), (1, 1));
/// ```
pub struct SparseArray<V> {
    dir: Dir<V>,
    count: u64,
    /// Chunks kept as a bitmap block rather than one value in place.
    blocks: usize,
}

impl<V: Clone> Clone for SparseArray<V> {
    /// Shares every chunk; a later write copies only the chunk it touches.
    fn clone(&self) -> Self {
        Self { dir: self.dir.clone(), count: self.count, blocks: self.blocks }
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
    ///
    /// ```
    /// const EMPTY: kevy_sparse::SparseArray<u32> = kevy_sparse::SparseArray::new();
    /// assert!(EMPTY.is_empty());
    /// assert_eq!((EMPTY.len(), EMPTY.chunks()), (0, 0));
    /// ```
    #[must_use]
    pub const fn new() -> Self {
        Self { dir: Dir::new(), count: 0, blocks: 0 }
    }

    /// How many indices hold a value.
    ///
    /// ```
    /// let mut a = kevy_sparse::SparseArray::new();
    /// a.insert(3, "x");
    /// a.insert(3, "y");
    /// a.insert(900, "z");
    /// assert_eq!(a.count(), 2, "overwriting an index does not add one");
    /// ```
    #[must_use]
    pub fn count(&self) -> u64 {
        self.count
    }

    /// Whether no index holds a value.
    ///
    /// ```
    /// let mut a = kevy_sparse::SparseArray::new();
    /// a.insert(42, ());
    /// assert!(!a.is_empty());
    /// a.remove(42);
    /// assert!(a.is_empty());
    /// ```
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The highest index holding a value, plus one; 0 when empty.
    ///
    /// ```
    /// let mut a = kevy_sparse::SparseArray::new();
    /// assert_eq!(a.len(), 0);
    /// a.insert(9, ());
    /// a.insert(2, ());
    /// assert_eq!(a.len(), 10);
    /// a.remove(9);
    /// assert_eq!(a.len(), 3);
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if the last chunk in the directory holds no value, which never
    /// happens: a chunk is dropped from the directory as soon as it empties.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.dir.last().map_or(0, |c| {
            let (top, _) = c.body.prev_at((SLOTS - 1) as u32).expect("chunks are never empty");
            (c.id << SHIFT) + u64::from(top) + 1
        })
    }

    /// How many chunks exist: occupied chunks of [`CHUNK_SLOTS`] slots.
    ///
    /// ```
    /// use kevy_sparse::{CHUNK_SLOTS, SparseArray};
    /// let mut a = SparseArray::new();
    /// for i in 0..CHUNK_SLOTS {
    ///     a.insert(i, i);
    /// }
    /// a.insert(10 * CHUNK_SLOTS, 0);
    /// assert_eq!(a.chunks(), 2);
    /// ```
    #[must_use]
    pub fn chunks(&self) -> usize {
        self.dir.len()
    }

    /// How many of the [`chunks`](Self::chunks) are bitmap blocks: a chunk
    /// holding one value keeps it in its directory entry, becomes a shared
    /// block of its own once it holds two, and goes back when it is down to
    /// one again. For memory accounting.
    ///
    /// ```
    /// let mut a = kevy_sparse::SparseArray::new();
    /// a.insert(0, 'a');
    /// a.insert(1000, 'b');
    /// assert_eq!((a.chunks(), a.blocks()), (2, 0));
    /// a.insert(1, 'c');
    /// assert_eq!((a.chunks(), a.blocks()), (2, 1));
    /// a.remove(0);
    /// assert_eq!((a.chunks(), a.blocks()), (2, 0));
    /// ```
    #[must_use]
    pub fn blocks(&self) -> usize {
        self.blocks
    }

    /// The value at `i`.
    ///
    /// ```
    /// let mut a = kevy_sparse::SparseArray::new();
    /// a.insert(7, "seven");
    /// assert_eq!(a.get(7), Some(&"seven"));
    /// assert_eq!(a.get(8), None);
    /// ```
    #[must_use]
    pub fn get(&self, i: u64) -> Option<&V> {
        let (id, off) = split(i);
        let p = self.dir.find(id).ok()?;
        self.dir.at(p).body.get(off)
    }

    /// The values at `lo..=hi` in index order, `(index, value)`; reverse it
    /// for descending order. Empty when `lo > hi`.
    ///
    /// ```
    /// let mut a = kevy_sparse::SparseArray::new();
    /// for i in [1, 5, 9] {
    ///     a.insert(i, i * 10);
    /// }
    /// let mid: Vec<_> = a.range(2, 9).collect();
    /// assert_eq!(mid, [(5, &50), (9, &90)]);
    /// assert_eq!(a.range(9, 1).count(), 0);
    /// ```
    #[must_use]
    pub fn range(&self, lo: u64, hi: u64) -> Range<'_, V> {
        Range::new(&self.dir, lo, hi)
    }

    /// The values at `lo..=hi` a chunk at a time, each chunk's as one
    /// slice in index order, without their indices: a walk that needs only
    /// the values pays per chunk, not per value. Reverse it for the chunks
    /// in descending order. Empty when `lo > hi`.
    ///
    /// ```
    /// use kevy_sparse::{CHUNK_SLOTS, SparseArray};
    /// let mut a = SparseArray::new();
    /// for i in [0, 1, CHUNK_SLOTS + 4] {
    ///     a.insert(i, i);
    /// }
    /// let runs: Vec<&[u64]> = a.runs(0, u64::MAX - 1).collect();
    /// assert_eq!(runs, [&[0, 1][..], &[CHUNK_SLOTS + 4][..]]);
    /// ```
    #[must_use]
    pub fn runs(&self, lo: u64, hi: u64) -> Runs<'_, V> {
        Runs::new(&self.dir, lo, hi)
    }
}

impl<V: Clone> SparseArray<V> {
    /// Set index `i` to `v`; the previous value, if any.
    ///
    /// ```
    /// let mut a = kevy_sparse::SparseArray::new();
    /// assert_eq!(a.insert(4, 'a'), None);
    /// assert_eq!(a.insert(4, 'b'), Some('a'));
    /// assert_eq!(a.get(4), Some(&'b'));
    /// ```
    ///
    /// # Panics
    ///
    /// If `i` is `u64::MAX`, which would make [`len`](Self::len) overflow.
    pub fn insert(&mut self, i: u64, v: V) -> Option<V> {
        assert!(i < u64::MAX, "index u64::MAX is outside the array");
        let (id, off) = split(i);
        let old = match self.dir.find(id) {
            Ok(p) => {
                let body = &mut self.dir.at_mut(p).body;
                let was_block = matches!(body, Body::Many(_));
                let old = body.insert(off, v);
                self.blocks += usize::from(!was_block && matches!(body, Body::Many(_)));
                old
            }
            // a new chunk holds its one value in the directory entry
            Err(p) => {
                self.dir.insert(p, Chunk { id, body: Body::One(off as u8, v) });
                None
            }
        };
        self.count += u64::from(old.is_none());
        old
    }

    /// Clear index `i`; its value, if it held one.
    ///
    /// ```
    /// let mut a = kevy_sparse::SparseArray::new();
    /// a.insert(4, 'a');
    /// assert_eq!(a.remove(4), Some('a'));
    /// assert_eq!(a.remove(4), None);
    /// assert_eq!(a.count(), 0);
    /// ```
    pub fn remove(&mut self, i: u64) -> Option<V> {
        let (id, off) = split(i);
        let p = self.dir.find(id).ok()?;
        let body = &mut self.dir.at_mut(p).body;
        let was_block = matches!(body, Body::Many(_));
        let old = body.remove(off)?;
        self.count -= 1;
        self.blocks -= usize::from(was_block && !matches!(body, Body::Many(_)));
        if body.len() == 0 {
            self.dir.remove(p);
        }
        Some(old)
    }

    /// Clear every index in `lo..=hi`; how many held a value. Nothing when
    /// `lo > hi`.
    ///
    /// ```
    /// let mut a = kevy_sparse::SparseArray::new();
    /// for i in 0..10 {
    ///     a.insert(i * 100, i);
    /// }
    /// assert_eq!(a.remove_range(150, 450), 3);
    /// assert_eq!(a.remove_range(5, 1), 0);
    /// assert_eq!((a.count(), a.get(200)), (7, None));
    /// ```
    pub fn remove_range(&mut self, lo: u64, hi: u64) -> u64 {
        if lo > hi {
            return 0;
        }
        let ((lo_id, lo_off), (hi_id, hi_off)) = (split(lo), split(hi));
        let (mut removed, mut blocks_gone) = (0, 0);
        self.dir.retain_span(lo_id, hi_id, |c| {
            let s = if c.id == lo_id { lo_off } else { 0 };
            let e = if c.id == hi_id { hi_off } else { (SLOTS - 1) as u32 };
            let block = matches!(c.body, Body::Many(_));
            if s == 0 && e == (SLOTS - 1) as u32 {
                removed += c.body.len();
                blocks_gone += usize::from(block);
                return false;
            }
            removed += c.body.remove_span(s, e);
            let keep = c.body.len() > 0;
            // a block emptied is dropped; one left with a value is undone
            blocks_gone += usize::from(block && !(keep && matches!(c.body, Body::Many(_))));
            keep
        });
        self.blocks -= blocks_gone;
        self.count -= removed as u64;
        removed as u64
    }
}

#[cfg(test)]
mod tests;
