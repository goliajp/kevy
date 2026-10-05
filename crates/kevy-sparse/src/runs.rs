//! [`Runs`]: the values of an index span a chunk at a time, as slices.

use crate::dir::{Dir, Span};
use crate::slots::SLOTS;
use crate::split;

/// The values at an index span, one slice per chunk, in index order;
/// iterate it from the back for the chunks in descending order (each slice
/// stays ascending). Made by [`crate::SparseArray::runs`].
///
/// ```
/// let mut a = kevy_sparse::SparseArray::new();
/// for i in [3, 4, 300, 301, 302] {
///     a.insert(i, i);
/// }
/// let runs: Vec<&[u64]> = a.runs(4, 301).collect();
/// assert_eq!(runs, [&[4][..], &[300, 301]]);
/// ```
pub struct Runs<'a, V> {
    chunks: Span<'a, V>,
    lo: u64,
    hi: u64,
}

impl<'a, V> Runs<'a, V> {
    pub(crate) fn new(dir: &'a Dir<V>, lo: u64, hi: u64) -> Self {
        let chunks = if lo > hi { Span::empty() } else { dir.span(split(lo).0, split(hi).0) };
        Self { chunks, lo, hi }
    }

    /// The part of chunk `id` inside the span.
    fn part(&self, id: u64, slots: &'a crate::slots::Slots<V>) -> &'a [V] {
        let (lo_id, lo_off) = split(self.lo);
        let (hi_id, hi_off) = split(self.hi);
        let from = if id == lo_id { lo_off } else { 0 };
        let to = if id == hi_id { hi_off } else { (SLOTS - 1) as u32 };
        slots.span_values(from, to)
    }
}

impl<'a, V> Iterator for Runs<'a, V> {
    type Item = &'a [V];

    fn next(&mut self) -> Option<&'a [V]> {
        loop {
            let c = self.chunks.first()?;
            self.chunks.pop_first();
            let run = self.part(c.id, &c.slots);
            if !run.is_empty() {
                return Some(run);
            }
        }
    }
}

impl<V> DoubleEndedIterator for Runs<'_, V> {
    fn next_back(&mut self) -> Option<Self::Item> {
        loop {
            let c = self.chunks.last()?;
            self.chunks.pop_last();
            let run = self.part(c.id, &c.slots);
            if !run.is_empty() {
                return Some(run);
            }
        }
    }
}

impl<V> core::iter::FusedIterator for Runs<'_, V> {}

impl<V> core::fmt::Debug for Runs<'_, V> {
    /// The bounds; the values are not printed.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Runs").field("lo", &self.lo).field("hi", &self.hi).finish()
    }
}
