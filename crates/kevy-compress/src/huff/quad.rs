//! The four-stream literal block (flags 3 and 4).
//!
//! One bitstream decodes a code at a time, because where a code starts
//! depends on how long the one before it was. Here the literals are cut
//! into four contiguous quarters, each its own MSB-first bitstream, so
//! four independent lookups proceed together. MSB-first canonical codes
//! also give every code one contiguous run of the flat table, so a table
//! fills by runs instead of by strides.
//!
//! Block: `[varint len0][varint len1][varint len2][s0][s1][s2][s3]`, the
//! byte lengths of the first three streams; the fourth ends where its
//! codes do. Flag 3 puts the code table in front of that, in canonical
//! order (`[w][varint count per length 1..=w][symbols]`), so a decoder
//! fills the table without sorting; flag 4 takes the dictionary's.

use alloc::vec::Vec;

use super::{MAX_LEN, canonical_codes};
use crate::DecodeError;

/// Entries of the widest table, for a length limit of [`MAX_LEN`].
const TABLE_MAX: usize = 1 << MAX_LEN;

/// A filled table: `symbol | length << 8` per entry, a zero entry for
/// bits no code starts with, indexed by the next `width` bits.
pub(crate) struct QuadTable {
    entries: [u16; TABLE_MAX],
    width: u32,
    /// Every entry starts a code (the code is complete), so no lookup can
    /// land on a hole and the bulk loop need not check for one.
    complete: bool,
}

impl QuadTable {
    /// The table for `lens`, which the caller has validated.
    pub(crate) fn from_lens(lens: &[u8; 256]) -> QuadTable {
        let header = header(lens);
        let mut t = QuadTable { entries: [0; TABLE_MAX], width: 0, complete: false };
        t.fill(&header).expect("a header built from valid lengths parses");
        t
    }

    /// Fill from a canonical-order header; the bytes it took.
    fn fill(&mut self, h: &[u8]) -> Result<usize, DecodeError> {
        let (&w, mut rest) = h.split_first().ok_or(DecodeError)?;
        let w = u32::from(w);
        if w == 0 || w > MAX_LEN {
            return Err(DecodeError);
        }
        let mut counts = [0usize; MAX_LEN as usize + 1];
        let (mut kraft, mut total) = (0usize, 0usize);
        for l in 1..=w {
            let (c, r) = crate::read_varint(rest)?;
            rest = r;
            counts[l as usize] = c;
            total = total.checked_add(c).ok_or(DecodeError)?;
            kraft = kraft
                .checked_add(c.checked_mul(1 << (w - l)).ok_or(DecodeError)?)
                .ok_or(DecodeError)?;
        }
        if total == 0 || total > 256 || kraft > 1 << w {
            return Err(DecodeError);
        }
        let syms = rest.get(..total).ok_or(DecodeError)?;
        let (mut at, mut i) = (0usize, 0usize);
        for l in 1..=w {
            let n = 1usize << (w - l);
            for &s in &syms[i..i + counts[l as usize]] {
                let e = u16::from(s) | (l as u16) << 8;
                self.entries[at..at + n].fill(e);
                at += n;
            }
            i += counts[l as usize];
        }
        self.entries[at..1 << w].fill(0);
        self.width = w;
        self.complete = at == 1 << w;
        Ok(h.len() - rest.len() + total)
    }
}

/// The canonical-order header for `lens` (at least one code).
pub(crate) fn header(lens: &[u8; 256]) -> Vec<u8> {
    let w = lens.iter().copied().max().unwrap_or(0);
    let mut h = alloc::vec![w];
    for l in 1..=w {
        crate::push_varint(&mut h, lens.iter().filter(|&&x| x == l).count());
    }
    for l in 1..=w {
        h.extend((0..=255u8).filter(|&s| lens[usize::from(s)] == l));
    }
    h
}

/// Append the four streams of `lits` under `lens`, which codes every
/// byte of `lits`.
pub(crate) fn write_streams(lits: &[u8], lens: &[u8; 256], out: &mut Vec<u8>) {
    let codes = canonical_codes(lens);
    let q = lits.len().div_ceil(4);
    let mut streams: [Vec<u8>; 4] = Default::default();
    for (i, s) in streams.iter_mut().enumerate() {
        let seg = &lits[(i * q).min(lits.len())..((i + 1) * q).min(lits.len())];
        let (mut acc, mut n) = (0u64, 0u32);
        for &b in seg {
            let l = u32::from(lens[usize::from(b)]);
            acc = (acc << l) | u64::from(codes[usize::from(b)]);
            n += l;
            while n >= 8 {
                n -= 8;
                s.push((acc >> n) as u8);
            }
        }
        if n > 0 {
            s.push((acc << (8 - n)) as u8);
        }
    }
    for s in &streams[..3] {
        crate::push_varint(out, s.len());
    }
    for s in &streams {
        out.extend_from_slice(s);
    }
}

/// Coded size of `lits` as four streams under `lens`; `None` when a byte
/// has no code.
pub(crate) fn streams_len(hist: &[u64; 256], lits: &[u8], lens: &[u8; 256]) -> Option<usize> {
    let q = lits.len().div_ceil(4);
    let mut total = 0usize;
    let mut seen = 0usize;
    for i in 0..4 {
        let seg = &lits[(i * q).min(lits.len())..((i + 1) * q).min(lits.len())];
        let bits: u64 = seg.iter().map(|&b| u64::from(lens[usize::from(b)])).sum();
        let bytes = bits.div_ceil(8) as usize;
        if i < 3 {
            total += varint_len(bytes);
        }
        total += bytes;
        seen += seg.len();
    }
    debug_assert_eq!(seen, lits.len());
    hist.iter().zip(lens).all(|(&c, &l)| c == 0 || l > 0).then_some(total)
}

fn varint_len(v: usize) -> usize {
    (usize::BITS - (v | 1).leading_zeros()).div_ceil(7) as usize
}

/// Decode a flag-3 block: its table, then its streams. The literals
/// and the bytes the block took.
pub(crate) fn decode_inline(buf: &[u8], n: usize) -> Result<(Vec<u8>, usize), DecodeError> {
    let mut t = QuadTable { entries: [0; TABLE_MAX], width: 0, complete: false };
    let used = t.fill(buf)?;
    let (lits, rest) = read(&buf[used..], &t, n)?;
    Ok((lits, used + rest))
}

/// The next 64 bits at bit `pos`, MSB first; zeros past the end.
#[inline(always)]
fn peek(buf: &[u8], pos: usize) -> u64 {
    let at = pos >> 3;
    let w = match buf.get(at..at + 8) {
        Some(b) => u64::from_be_bytes(b.try_into().expect("eight bytes")),
        None => {
            let mut b = [0u8; 8];
            let tail = buf.get(at..).unwrap_or(&[]);
            b[..tail.len()].copy_from_slice(tail);
            u64::from_be_bytes(b)
        }
    };
    w << (pos & 7)
}

/// The bulk of [`read`]: `PER` codes from each stream per load, while
/// the shortest segment has `PER` left and the loads stay in `buf`.
/// How far each segment got, and whether a code was missing.
///
/// The table width `W` is a constant, one copy of the loop per width:
/// the shift that picks a lookup's bits is then an immediate, which on
/// x86 without BMI2 is one instruction where a shift by a register is
/// several.
#[inline(always)]
#[allow(
    clippy::needless_range_loop,
    reason = "symbol outer, stream inner: the four streams' lookups interleave"
)]
fn fast<const W: u32, const PER: usize, const HOLES: bool>(
    buf: &[u8],
    e: &[u16; TABLE_MAX],
    p: &mut [usize; 4],
    outs: &mut [&mut [u8]; 4],
) -> (usize, bool) {
    let (mut k, mut hole) = (0, false);
    let fast_end = buf.len().saturating_sub(8) * 8;
    let last = outs[3].len();
    while k + PER <= last && p[3] + 64 <= fast_end {
        let mut a = [peek(buf, p[0]), peek(buf, p[1]), peek(buf, p[2]), peek(buf, p[3])];
        let mut used = [0u32; 4];
        // the segments are at least as long as the last one
        let [o0, o1, o2, o3] = outs;
        let dst: [&mut [u8; PER]; 4] =
            [o0, o1, o2, o3].map(|o| (&mut o[k..k + PER]).try_into().expect("PER bytes"));
        for j in 0..PER {
            for s in 0..4 {
                // the mask changes nothing (`shift` leaves at most
                // `MAX_LEN` bits) and lets the lookup go unchecked
                let x = e[(a[s] >> (64 - W)) as usize & (TABLE_MAX - 1)];
                dst[s][j] = x as u8;
                let l = u32::from(x >> 8);
                if HOLES {
                    hole |= l == 0;
                }
                a[s] <<= l;
                used[s] += l;
            }
        }
        for s in 0..4 {
            p[s] += used[s] as usize;
        }
        k += PER;
    }
    (k, hole)
}

/// [`fast`] for this table's width and completeness.
fn by_width(
    t: &QuadTable,
    buf: &[u8],
    p: &mut [usize; 4],
    outs: &mut [&mut [u8]; 4],
) -> (usize, bool) {
    let e = &t.entries;
    // one 64-bit load per stream feeds as many codes as fit in the 57
    // bits it surely holds: five when no code is longer than 11 bits
    macro_rules! by_width {
        ($($w:literal => $per:literal),* ; $last:literal => $lper:literal) => {
            match (t.width, t.complete) {
                $(
                    ($w, true) => fast::<$w, $per, false>(buf, e, p, outs),
                    ($w, false) => fast::<$w, $per, true>(buf, e, p, outs),
                )*
                // the widest, and any width `fill` would have refused
                (_, true) => fast::<$last, $lper, false>(buf, e, p, outs),
                (_, false) => fast::<$last, $lper, true>(buf, e, p, outs),
            }
        };
    }
    by_width!(
        1 => 5, 2 => 5, 3 => 5, 4 => 5, 5 => 5, 6 => 5, 7 => 5, 8 => 5, 9 => 5, 10 => 5,
        11 => 5; 12 => 4
    )
}

/// Decode `n` literals from `[lengths][s0..s3]`; the literals and the
/// bytes the streams took.
pub(crate) fn read(buf: &[u8], t: &QuadTable, n: usize) -> Result<(Vec<u8>, usize), DecodeError> {
    let (l0, r) = crate::read_varint(buf)?;
    let (l1, r) = crate::read_varint(r)?;
    let (l2, r) = crate::read_varint(r)?;
    let base = buf.len() - r.len();
    let ends = [l0, l0 + l1, l0 + l1 + l2].map(|e| base.checked_add(e));
    let [Some(e0), Some(e1), Some(e2)] = ends else { return Err(DecodeError) };
    if e2 > buf.len() || n > super::decode::symbols_fit(n, buf.len() - base) {
        return Err(DecodeError);
    }
    let starts = [base, e0, e1, e2];
    let mut p = starts.map(|s| s * 8);
    let q = n.div_ceil(4);
    let mut out = alloc::vec![0u8; n];
    let (o0, rest) = out.split_at_mut(q.min(n));
    let (o1, rest) = rest.split_at_mut(q.min(rest.len()));
    let (o2, o3) = rest.split_at_mut(q.min(rest.len()));
    let shift = 64 - t.width;
    let e = &t.entries;
    let mut outs = [o0, o1, o2, o3];
    let (k, mut hole) = by_width(t, buf, &mut p, &mut outs);
    for (s, seg) in outs.into_iter().enumerate() {
        let from = k.min(seg.len());
        for slot in &mut seg[from..] {
            let x = e[(peek(buf, p[s]) >> shift) as usize];
            hole |= x >> 8 == 0;
            *slot = x as u8;
            p[s] += usize::from(x >> 8);
        }
    }
    // every stream ends in its last byte: no more, and no byte unused
    let ends = [e0, e1, e2, p[3].div_ceil(8).max(e2)];
    let fits = (0..4)
        .all(|s| p[s].div_ceil(8) == ends[s] && (p[s] > starts[s] * 8 || ends[s] == starts[s]));
    if hole || !fits || ends[3] > buf.len() {
        return Err(DecodeError);
    }
    Ok((out, ends[3]))
}

#[cfg(test)]
#[path = "quad_tests.rs"]
mod tests;
