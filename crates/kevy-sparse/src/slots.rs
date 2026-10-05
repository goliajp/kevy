//! One chunk's slots: an occupancy bitmap plus the occupied values packed
//! in index order, so an empty slot costs one bit.

use alloc::vec::Vec;

/// Slots per chunk.
pub(crate) const SLOTS: u64 = 1 << SHIFT;
/// log2 of [`SLOTS`].
pub(crate) const SHIFT: u32 = 8;
const WORDS: usize = (SLOTS / 64) as usize;

#[derive(Clone, Debug)]
pub(crate) struct Slots<V> {
    bits: [u64; WORDS],
    vals: Vec<V>,
}

impl<V> Slots<V> {
    pub(crate) fn new() -> Self {
        Self { bits: [0; WORDS], vals: Vec::new() }
    }

    pub(crate) fn len(&self) -> usize {
        self.vals.len()
    }

    fn has(&self, off: u32) -> bool {
        self.bits[(off >> 6) as usize] & (1 << (off & 63)) != 0
    }

    /// Occupied slots below `off`: the position of `off`'s value.
    fn rank(&self, off: u32) -> usize {
        let w = (off >> 6) as usize;
        let below: u32 = self.bits[..w].iter().map(|b| b.count_ones()).sum();
        let part = self.bits[w] & ((1 << (off & 63)) - 1);
        (below + part.count_ones()) as usize
    }

    pub(crate) fn get(&self, off: u32) -> Option<&V> {
        self.has(off).then(|| &self.vals[self.rank(off)])
    }

    /// The value at `off`, the previous one returned.
    pub(crate) fn insert(&mut self, off: u32, v: V) -> Option<V> {
        let at = self.rank(off);
        if self.has(off) {
            return Some(core::mem::replace(&mut self.vals[at], v));
        }
        self.bits[(off >> 6) as usize] |= 1 << (off & 63);
        self.vals.insert(at, v);
        None
    }

    pub(crate) fn remove(&mut self, off: u32) -> Option<V> {
        if !self.has(off) {
            return None;
        }
        self.bits[(off >> 6) as usize] &= !(1 << (off & 63));
        Some(self.vals.remove(self.rank(off)))
    }

    /// Drop every value in `lo..=hi`; how many there were.
    pub(crate) fn remove_span(&mut self, lo: u32, hi: u32) -> usize {
        let (from, to) = (self.rank(lo), self.rank(hi) + usize::from(self.has(hi)));
        for (w, word) in self.bits.iter_mut().enumerate() {
            *word &= !span_mask(w as u32, lo, hi);
        }
        self.vals.drain(from..to);
        to - from
    }

    /// The lowest occupied offset at or above `from`, with its value.
    pub(crate) fn next_at(&self, from: u32) -> Option<(u32, &V)> {
        let mut w = (from >> 6) as usize;
        let mut word = self.bits[w] & (!0 << (from & 63));
        loop {
            if word != 0 {
                let off = (w as u32) << 6 | word.trailing_zeros();
                return Some((off, &self.vals[self.rank(off)]));
            }
            w += 1;
            if w == WORDS {
                return None;
            }
            word = self.bits[w];
        }
    }

    /// The highest occupied offset at or below `from`, with its value.
    pub(crate) fn prev_at(&self, from: u32) -> Option<(u32, &V)> {
        let mut w = (from >> 6) as usize;
        let mut word = self.bits[w] & (!0 >> (63 - (from & 63)));
        loop {
            if word != 0 {
                let off = (w as u32) << 6 | (63 - word.leading_zeros());
                return Some((off, &self.vals[self.rank(off)]));
            }
            if w == 0 {
                return None;
            }
            w -= 1;
            word = self.bits[w];
        }
    }
}

/// The bits of word `w` that fall in `lo..=hi`.
fn span_mask(w: u32, lo: u32, hi: u32) -> u64 {
    let (start, end) = (w << 6, (w << 6) + 63);
    if hi < start || lo > end {
        return 0;
    }
    let low = if lo > start { !0 << (lo - start) } else { !0 };
    let high = if hi < end { !0 >> (end - hi) } else { !0 };
    low & high
}
