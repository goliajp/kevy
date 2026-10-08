//! Canonical Huffman over literal bytes — the entropy layer of the
//! compaction level (RFC §3/§7.1: a value that survived until
//! compaction has earned the more expensive encoding).
//!
//! Shape follows zstd rather than deflate: the caller hands us the
//! whole literal block, we code it as one bitstream with a 128-byte
//! canonical-lengths header. Decode builds one flat lookup table and
//! runs a tight loop — the cold-read budget cares about decode, and a
//! table-driven literal pass stays well inside it.
//!
//! Codes are length-limited to [`MAX_LEN`] by the pragmatic heuristic
//! (demote overlong tails onto shorter prefixes and rebalance); the
//! result is a valid canonical code, merely a hair off Huffman-optimal
//! in the pathological skews — which the caller's smallest-wins
//! fallback absorbs by construction.

use alloc::vec;
use alloc::vec::Vec;

mod decode;
mod quad;
#[cfg(test)]
pub(crate) use decode::symbols_fit;
pub(crate) use decode::{DecodeTable, decode, read_bits, read_bits_with, validate_lens};
pub(crate) use quad::QuadTable;
pub(crate) use quad::{
    decode_inline as quad_decode_inline, header as quad_header, read as quad_read,
};
pub(crate) use quad::{streams_len as quad_streams_len, write_streams as quad_write_streams};

/// Longest code we emit or accept. 12 bits keeps the decode table at
/// 4096 entries (8 KiB) — L1-resident.
const MAX_LEN: u32 = 12;

/// Header bytes: 256 lengths packed as nibbles.
pub(crate) const HEADER_LEN: usize = 128;

/// Build canonical code lengths for `hist`, length-limited to MAX_LEN.
pub(crate) fn code_lengths(hist: &[u64; 256]) -> [u8; 256] {
    let mut lens = huffman_depths(hist);
    if lens.iter().filter(|&&l| l > 0).count() < 2 {
        return lens;
    }
    // Length-limit: push overlong codes up to MAX_LEN, then restore the
    // Kraft sum by lengthening the shallowest leaves that have room.
    let mut kraft: i64 = 0;
    for l in lens.iter_mut().filter(|l| **l > 0) {
        if u32::from(*l) > MAX_LEN {
            *l = MAX_LEN as u8;
        }
        kraft += 1i64 << (MAX_LEN - u32::from(*l));
    }
    let budget = 1i64 << MAX_LEN;
    while kraft > budget {
        // Deepen the deepest-but-not-max symbol with the smallest count
        // contribution: any symbol below MAX_LEN works for validity;
        // pick the one whose deepening frees the most excess first.
        let s = (0..256)
            .filter(|&s| lens[s] > 0 && u32::from(lens[s]) < MAX_LEN)
            .max_by_key(|&s| lens[s])
            .expect("kraft overflow implies a deepenable symbol");
        kraft -= 1i64 << (MAX_LEN - u32::from(lens[s]));
        lens[s] += 1;
        kraft += 1i64 << (MAX_LEN - u32::from(lens[s]));
    }
    lens
}

/// `log2(x)` in 16 fractional bits, rounded down (`x >= 1`): the
/// mantissa squared bit by bit.
const fn log2_q16(x: u64) -> u64 {
    let e = 63 - x.leading_zeros();
    // the mantissa in [1, 2) as a Q62 fraction
    let mut m = (x as u128) << (62 - e);
    let mut frac = 0u64;
    let mut i = 0;
    while i < 16 {
        m = (m * m) >> 62;
        frac <<= 1;
        if m >= 2 << 62 {
            frac |= 1;
            m >>= 1;
        }
        i += 1;
    }
    ((e as u64) << 16) | frac
}

const LOG2_TABLE_LEN: usize = 4097;

/// [`log2_q16`] of 1..=4096, computed at build time.
static LOG2_Q16: [u32; LOG2_TABLE_LEN] = {
    let mut t = [0u32; LOG2_TABLE_LEN];
    let mut x = 1;
    while x < LOG2_TABLE_LEN {
        t[x] = log2_q16(x as u64) as u32;
        x += 1;
    }
    t
};

fn log2_floor(x: u64) -> u64 {
    match usize::try_from(x) {
        Ok(i) if i < LOG2_TABLE_LEN => u64::from(LOG2_Q16[i]),
        _ => log2_q16(x),
    }
}

/// A lower bound, in bits, on the Shannon entropy of `n` symbols counted
/// in `hist` — `n·log2 n − Σ c·log2 c`, with the first term rounded down
/// and every `log2 c` rounded up, so it never exceeds the true figure.
fn entropy_floor_bits(hist: &[u64; 256], n: u64) -> u64 {
    let total = u128::from(n) * u128::from(log2_floor(n));
    let spent: u128 = hist
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| u128::from(c) * u128::from(log2_floor(c) + 2))
        .sum();
    (total.saturating_sub(spent) >> 16) as u64
}

/// No prefix code beats the entropy: when even that, with the table,
/// saves nothing, the code that would be built cannot either.
fn cannot_shrink(hist: &[u64; 256], n: usize) -> bool {
    HEADER_LEN as u64 + entropy_floor_bits(hist, n as u64) / 8 >= n as u64
}

/// Unlimited Huffman code lengths for `hist`: each merge takes the two
/// nodes of least count, and of equal counts the one made last (symbols
/// count as made in symbol order, before any merge). A heap of node
/// numbers and a parent per node: a sorted worklist that carried each
/// node's symbols re-sorted every node on every merge, which was nearly
/// all of what the high level spent on a 400 B value.
fn huffman_depths(hist: &[u64; 256]) -> [u8; 256] {
    use alloc::collections::BinaryHeap;
    use core::cmp::Reverse;
    let syms: Vec<usize> = (0..256).filter(|&s| hist[s] > 0).collect();
    let mut lens = [0u8; 256];
    if syms.len() == 1 {
        lens[syms[0]] = 1;
        return lens;
    }
    let k = syms.len();
    let mut parent = vec![0usize; 2 * k];
    let mut heap: BinaryHeap<Reverse<(u64, Reverse<usize>)>> =
        syms.iter().enumerate().map(|(i, &s)| Reverse((hist[s], Reverse(i)))).collect();
    let mut next = k;
    while heap.len() > 1 {
        let Reverse((ca, Reverse(a))) = heap.pop().expect("two or more");
        let Reverse((cb, Reverse(b))) = heap.pop().expect("two or more");
        parent[a] = next;
        parent[b] = next;
        heap.push(Reverse((ca + cb, Reverse(next))));
        next += 1;
    }
    // a parent is made after its children, so depths fill from the root
    let mut depth = vec![0u8; next];
    for i in (0..next - 1).rev() {
        depth[i] = depth[parent[i]].saturating_add(1);
    }
    for (i, &s) in syms.iter().enumerate() {
        lens[s] = depth[i];
    }
    lens
}

/// Canonical code assignment from lengths: shorter first, then symbol
/// order — both sides derive identical codes from the header alone.
pub(crate) fn canonical_codes(lens: &[u8; 256]) -> [u16; 256] {
    // each length's first code from the counts of the shorter ones, then
    // the symbols of a length take consecutive codes in symbol order
    let mut count = [0u32; MAX_LEN as usize + 1];
    for &l in lens {
        count[usize::from(l)] += 1;
    }
    count[0] = 0;
    let mut next = [0u32; MAX_LEN as usize + 1];
    let mut code = 0u32;
    for bits in 1..=MAX_LEN as usize {
        code = (code + count[bits - 1]) << 1;
        next[bits] = code;
    }
    let mut codes = [0u16; 256];
    for (s, &l) in lens.iter().enumerate() {
        if l > 0 {
            codes[s] = next[usize::from(l)] as u16;
            next[usize::from(l)] += 1;
        }
    }
    codes
}

/// Encode `input` as `[128-byte lengths header][bitstream]`, or `None`
/// when the coded form would not be smaller than the input (never-expand stays a
/// return value at every layer).
pub(crate) fn encode(input: &[u8]) -> Option<Vec<u8>> {
    if input.is_empty() {
        return None;
    }
    let mut hist = [0u64; 256];
    for &b in input {
        hist[b as usize] += 1;
    }
    if cannot_shrink(&hist, input.len()) {
        return None;
    }
    let lens = code_lengths(&hist);
    let coded_bits = cost_bits(&hist, &lens)?;
    let total = HEADER_LEN + coded_bits.div_ceil(8) as usize;
    if total >= input.len() {
        return None;
    }
    let mut out = Vec::with_capacity(total);
    for pair in lens.as_chunks::<2>().0 {
        out.push(pair[0] | (pair[1] << 4));
    }
    write_bits(input, &lens, &mut out);
    Some(out)
}

/// Total coded bits of `hist` under `lens` — `None` when a needed
/// symbol has no code (an external table may not cover this block).
pub(crate) fn cost_bits(hist: &[u64; 256], lens: &[u8; 256]) -> Option<u64> {
    let mut bits = 0u64;
    for (&c, &l) in hist.iter().zip(lens) {
        if c > 0 {
            if l == 0 {
                return None;
            }
            bits += c * u64::from(l);
        }
    }
    Some(bits)
}

/// Append `input` as an LSB-first bitstream under `lens`.
pub(crate) fn write_bits(input: &[u8], lens: &[u8; 256], out: &mut Vec<u8>) {
    let codes = canonical_codes(lens);
    let (mut acc, mut nbits) = (0u64, 0u32);
    for &b in input {
        let (code, len) = (codes[b as usize], u32::from(lens[b as usize]));
        // LSB-first: append above the bits already pending.
        acc |= u64::from(reverse(code, len)) << nbits;
        nbits += len;
        while nbits >= 8 {
            out.push(acc as u8);
            acc >>= 8;
            nbits -= 8;
        }
    }
    if nbits > 0 {
        out.push(acc as u8);
    }
}

/// Bit-reverse the low `len` bits (canonical codes are MSB-first by
/// construction; the stream is LSB-first for cheap reads).
fn reverse(code: u16, len: u32) -> u16 {
    let mut r = 0u16;
    for i in 0..len {
        r |= ((code >> i) & 1) << (len - 1 - i);
    }
    r
}

#[cfg(test)]
mod tests;
