//! [`Range`]: the values of an index span, walked from either end.

use crate::dir::{Dir, Span};
use crate::slots::{SHIFT, SLOTS};
use crate::split;

/// The values at an index span, `(index, value)`, ascending; iterate it
/// from the back for descending order. Made by [`crate::SparseArray::range`].
///
/// ```
/// let mut a = kevy_sparse::SparseArray::new();
/// a.insert(3, 'c');
/// let r = a.range(0, 9);
/// assert_eq!(format!("{r:?}"), "Range { lo: 0, hi: 9, done: false }");
/// ```
pub struct Range<'a, V> {
    chunks: Span<'a, V>,
    lo: u64,
    hi: u64,
    done: bool,
}

impl<'a, V> Range<'a, V> {
    pub(crate) fn new(dir: &'a Dir<V>, lo: u64, hi: u64) -> Self {
        Self { chunks: dir.span(split(lo).0, split(hi).0), lo, hi, done: lo > hi }
    }
}

impl<'a, V> Iterator for Range<'a, V> {
    type Item = (u64, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        while !self.done {
            let Some(c) = self.chunks.first() else { break };
            let (lo_id, lo_off) = split(self.lo);
            let from = if c.id == lo_id { lo_off } else { 0 };
            let hit = if c.id < lo_id { None } else { c.slots.next_at(from) };
            let Some((off, v)) = hit else {
                self.chunks.pop_first();
                continue;
            };
            let i = (c.id << SHIFT) + u64::from(off);
            if i > self.hi {
                break;
            }
            // indices stop at u64::MAX - 1, so this cannot overflow
            self.lo = i + 1;
            return Some((i, v));
        }
        self.done = true;
        None
    }
}

impl<V> DoubleEndedIterator for Range<'_, V> {
    fn next_back(&mut self) -> Option<Self::Item> {
        while !self.done {
            let Some(c) = self.chunks.last() else { break };
            let (hi_id, hi_off) = split(self.hi);
            let from = if c.id == hi_id { hi_off } else { (SLOTS - 1) as u32 };
            let hit = if c.id > hi_id { None } else { c.slots.prev_at(from) };
            let Some((off, v)) = hit else {
                self.chunks.pop_last();
                continue;
            };
            let i = (c.id << SHIFT) + u64::from(off);
            if i < self.lo {
                break;
            }
            match i.checked_sub(1) {
                Some(h) => self.hi = h,
                None => self.done = true,
            }
            return Some((i, v));
        }
        self.done = true;
        None
    }
}

impl<V> core::iter::FusedIterator for Range<'_, V> {}

impl<V> core::fmt::Debug for Range<'_, V> {
    /// The bounds still to walk; the values are not printed.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Range")
            .field("lo", &self.lo)
            .field("hi", &self.hi)
            .field("done", &self.done)
            .finish()
    }
}
