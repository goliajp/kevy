//! [`Range`]: the values of an index span, walked from either end.

use crate::dir::{Dir, Span};
use crate::slots::{Down, SHIFT, SLOTS, Slots, Up};
use crate::split;

/// The values at an index span, `(index, value)`, ascending; iterate it
/// from the back for descending order. Made by [`crate::SparseArray::range`].
///
/// Each end walks one chunk at a time with its own cursor. A chunk leaves
/// the span when an end starts on it; an end that finds the span empty
/// carries on in the other end's chunk, and the bounds, moved past every
/// value either end returns, keep the two from meeting twice.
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
    front: Option<(u64, &'a Slots<V>, Up<'a, V>)>,
    back: Option<(u64, &'a Slots<V>, Down<'a, V>)>,
}

impl<'a, V> Range<'a, V> {
    pub(crate) fn new(dir: &'a Dir<V>, lo: u64, hi: u64) -> Self {
        let chunks = if lo > hi { Span::empty() } else { dir.span(split(lo).0, split(hi).0) };
        Self { chunks, lo, hi, done: lo > hi, front: None, back: None }
    }

    /// The front's next chunk: the span's first, or else the back's.
    fn front_chunk(&mut self) -> Option<(u64, &'a Slots<V>)> {
        if let Some(c) = self.chunks.first() {
            self.chunks.pop_first();
            return Some((c.id, &*c.slots));
        }
        self.back.as_ref().map(|&(id, slots, _)| (id, slots))
    }

    fn back_chunk(&mut self) -> Option<(u64, &'a Slots<V>)> {
        if let Some(c) = self.chunks.last() {
            self.chunks.pop_last();
            return Some((c.id, &*c.slots));
        }
        self.front.as_ref().map(|&(id, slots, _)| (id, slots))
    }
}

impl<'a, V> Iterator for Range<'a, V> {
    type Item = (u64, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        while !self.done {
            if self.front.is_none() {
                let Some((id, slots)) = self.front_chunk() else { break };
                let (lo_id, lo_off) = split(self.lo);
                if id < lo_id {
                    break;
                }
                let from = if id == lo_id { lo_off } else { 0 };
                self.front = Some((id, slots, Up::new(slots, from)));
            }
            let (id, _, up) = self.front.as_mut().expect("set above");
            let Some((off, v)) = up.next() else {
                self.front = None;
                if self.chunks.first().is_none() && self.back.is_none() {
                    break;
                }
                continue;
            };
            let i = (*id << SHIFT) + u64::from(off);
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
            if self.back.is_none() {
                let Some((id, slots)) = self.back_chunk() else { break };
                let (hi_id, hi_off) = split(self.hi);
                if id > hi_id {
                    break;
                }
                let from = if id == hi_id { hi_off } else { (SLOTS - 1) as u32 };
                self.back = Some((id, slots, Down::new(slots, from)));
            }
            let (id, _, down) = self.back.as_mut().expect("set above");
            let Some((off, v)) = down.next() else {
                self.back = None;
                if self.chunks.last().is_none() && self.front.is_none() {
                    break;
                }
                continue;
            };
            let i = (*id << SHIFT) + u64::from(off);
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
