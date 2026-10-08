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

    pub(crate) fn has(&self, off: u32) -> bool {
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
        // a chunk's first value takes a slot of its own, not the four a
        // vector reserves by default: sparse arrays hold one per chunk
        if self.vals.capacity() == 0 {
            self.vals.reserve_exact(1);
        }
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

    /// The values in `lo..=hi`, in offset order.
    pub(crate) fn span_values(&self, lo: u32, hi: u32) -> &[V] {
        &self.vals[self.rank(lo)..self.rank(hi) + usize::from(self.has(hi))]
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

/// A walk up one chunk's occupied slots, each step a bit taken off a
/// word and the next value in line: no rank is recounted per value.
pub(crate) struct Up<'a, V> {
    bits: [u64; WORDS],
    vals: &'a [V],
    w: usize,
    word: u64,
    pos: usize,
}

impl<'a, V> Up<'a, V> {
    /// From offset `from` upward.
    pub(crate) fn new(s: &'a Slots<V>, from: u32) -> Self {
        let w = (from >> 6) as usize;
        let word = s.bits[w] & (!0 << (from & 63));
        Up { bits: s.bits, vals: &s.vals, w, word, pos: s.rank(from) }
    }

    /// Over a chunk holding one value at `off`, from `from` upward.
    pub(crate) fn one(off: u32, v: &'a V, from: u32) -> Self {
        let bits = one_bit(off);
        let w = (from >> 6) as usize;
        let word = bits[w] & (!0 << (from & 63));
        // the one value is the first found, if the mask kept it
        Up { bits, vals: core::slice::from_ref(v), w, word, pos: 0 }
    }

    pub(crate) fn next(&mut self) -> Option<(u32, &'a V)> {
        while self.word == 0 {
            self.w += 1;
            if self.w == WORDS {
                return None;
            }
            self.word = self.bits[self.w];
        }
        let off = (self.w as u32) << 6 | self.word.trailing_zeros();
        self.word &= self.word - 1;
        self.pos += 1;
        Some((off, &self.vals[self.pos - 1]))
    }
}

/// [`Up`], downward.
pub(crate) struct Down<'a, V> {
    bits: [u64; WORDS],
    vals: &'a [V],
    w: usize,
    word: u64,
    /// One past the position of the next value.
    pos: usize,
}

impl<'a, V> Down<'a, V> {
    /// From offset `from` downward.
    pub(crate) fn new(s: &'a Slots<V>, from: u32) -> Self {
        let w = (from >> 6) as usize;
        let word = s.bits[w] & (!0 >> (63 - (from & 63)));
        let pos = s.rank(from) + usize::from(s.has(from));
        Down { bits: s.bits, vals: &s.vals, w, word, pos }
    }

    /// Over a chunk holding one value at `off`, from `from` downward.
    pub(crate) fn one(off: u32, v: &'a V, from: u32) -> Self {
        let bits = one_bit(off);
        let w = (from >> 6) as usize;
        let word = bits[w] & (!0 >> (63 - (from & 63)));
        let pos = usize::from(off <= from);
        Down { bits, vals: core::slice::from_ref(v), w, word, pos }
    }

    pub(crate) fn next(&mut self) -> Option<(u32, &'a V)> {
        while self.word == 0 {
            if self.w == 0 {
                return None;
            }
            self.w -= 1;
            self.word = self.bits[self.w];
        }
        let top = 63 - self.word.leading_zeros();
        self.word &= !(1 << top);
        self.pos -= 1;
        Some(((self.w as u32) << 6 | top, &self.vals[self.pos]))
    }
}

/// A bitmap with only `off` set.
fn one_bit(off: u32) -> [u64; WORDS] {
    let mut bits = [0; WORDS];
    bits[(off >> 6) as usize] = 1 << (off & 63);
    bits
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
