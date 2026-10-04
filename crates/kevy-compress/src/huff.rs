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
pub(crate) use decode::{DecodeTable, decode, read_bits, read_bits_with, validate_lens};
#[cfg(test)]
pub(crate) use decode::symbols_fit;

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
mod tests {
    use super::*;

    /// The fixed-point log2 rounds down and stays within a step of the
    /// float one; the entropy floor never passes the true entropy.
    #[test]
    fn the_entropy_floor_is_a_floor() {
        for x in [1u64, 2, 3, 5, 255, 256, 4095, 4096, 4097, 65_537, 1 << 40, u64::MAX >> 1] {
            let exact = (x as f64).log2() * 65_536.0;
            let got = log2_floor(x) as f64;
            assert!(got <= exact + 1e-6 && exact - got < 2.0, "{x}: {got} vs {exact}");
        }
        let mut seed = 3u64;
        for _ in 0..2000 {
            let mut h = [0u64; 256];
            let n = 1 + (seed % 5000);
            for _ in 0..n {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                h[((seed >> 33) % (1 + (seed >> 50) % 256)) as usize] += 1;
            }
            let exact: f64 = h.iter().filter(|&&c| c > 0).map(|&c| c as f64 * (n as f64 / c as f64).log2()).sum();
            let floor = entropy_floor_bits(&h, n) as f64;
            assert!(floor <= exact + 1e-6, "{floor} > {exact}");
            assert!(exact - floor <= 2.0 * 256.0 / 65_536.0 * n as f64 + 2.0, "too loose: {floor} vs {exact}");
        }
    }

    /// Whenever the floor turns a block away, the code it would have built
    /// would have saved nothing either.
    #[test]
    fn the_floor_turns_away_only_blocks_the_code_could_not_shrink() {
        let mut seed = 11u64;
        let mut turned = 0;
        for len in [130usize, 200, 400, 1000, 4096] {
            for alphabet in [2u64, 16, 64, 128, 200, 256] {
                for _ in 0..40 {
                    let block: Vec<u8> = (0..len)
                        .map(|_| {
                            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                            ((seed >> 33) % alphabet) as u8
                        })
                        .collect();
                    let mut hist = [0u64; 256];
                    for &b in &block {
                        hist[b as usize] += 1;
                    }
                    if cannot_shrink(&hist, len) {
                        turned += 1;
                        let lens = code_lengths(&hist);
                        let bits = cost_bits(&hist, &lens).unwrap();
                        assert!(HEADER_LEN + bits.div_ceil(8) as usize >= len, "{len} {alphabet}");
                    }
                }
            }
        }
        assert!(turned > 100, "only {turned} blocks reached the check");
    }

    /// The counting form assigns the codes the per-length scan did.
    #[test]
    fn canonical_codes_match_the_per_length_scan() {
        let scan = |lens: &[u8; 256]| {
            let mut codes = [0u16; 256];
            let mut next: u32 = 0;
            for bits in 1..=MAX_LEN {
                for s in 0..256 {
                    if u32::from(lens[s]) == bits {
                        codes[s] = next as u16;
                        next += 1;
                    }
                }
                next <<= 1;
            }
            codes
        };
        let mut seed = 5u64;
        for _ in 0..500 {
            let mut h = [0u64; 256];
            for _ in 0..(1 + seed % 3000) {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                h[((seed >> 33) % (1 + (seed >> 52) % 256)) as usize] += 1 + (seed >> 40) % 50;
            }
            let lens = code_lengths(&h);
            assert_eq!(canonical_codes(&lens), scan(&lens));
        }
    }

    /// The worklist the heap replaced: a full stable sort by descending
    /// count on every merge, the last two popped.
    fn sorted_worklist_depths(hist: &[u64; 256]) -> [u8; 256] {
        let mut nodes: Vec<(u64, Vec<u8>)> = hist
            .iter()
            .enumerate()
            .filter(|&(_, &c)| c > 0)
            .map(|(s, &c)| (c, vec![s as u8]))
            .collect();
        let mut lens = [0u8; 256];
        if nodes.len() == 1 {
            lens[nodes[0].1[0] as usize] = 1;
            return lens;
        }
        while nodes.len() > 1 {
            nodes.sort_by_key(|(c, _)| core::cmp::Reverse(*c));
            let (ca, a) = nodes.pop().unwrap();
            let (cb, b) = nodes.pop().unwrap();
            for &s in a.iter().chain(&b) {
                lens[s as usize] += 1;
            }
            let mut m = a;
            m.extend_from_slice(&b);
            nodes.push((ca + cb, m));
        }
        lens
    }

    /// The heap pairs exactly as the sorted worklist did, ties included,
    /// so every frame the high level writes is the one it wrote before.
    #[test]
    fn the_heap_builds_the_worklists_lengths() {
        let mut seed = 7u64;
        let mut rnd = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            seed >> 33
        };
        let mut cases: Vec<[u64; 256]> = Vec::new();
        for spread in [2u64, 4, 16, 1000, 1 << 20] {
            for _ in 0..200 {
                let mut h = [0u64; 256];
                let used = 1 + (rnd() % 256) as usize;
                for _ in 0..used {
                    h[(rnd() % 256) as usize] += 1 + rnd() % spread;
                }
                cases.push(h);
            }
        }
        cases.push([5u64; 256]);
        let mut fib = [0u64; 256];
        let (mut a, mut b) = (1u64, 1u64);
        for c in fib.iter_mut().take(60) {
            *c = a;
            (a, b) = (b, a + b);
        }
        cases.push(fib);
        let mut one = [0u64; 256];
        one[42] = 9;
        cases.push(one);
        for h in &cases {
            assert_eq!(huffman_depths(h), sorted_worklist_depths(h), "{h:?}");
        }
        assert!(cases.len() > 1000);
    }
    use alloc::format;

    /// The prebuilt-table reader refuses rather than inventing symbols:
    /// a stream with fewer bits than the next code needs, and a code the
    /// table does not hold. Only `Dict` reaches this reader, so this
    /// branch had never been executed by anything — the table version
    /// was added beside a covered one and inherited its reputation.
    #[test]
    fn a_prebuilt_table_refuses_a_stream_that_cannot_answer() {
        let mut lens = [0u8; 256];
        // Two symbols, one bit each: a complete tree over {0, 1}, so
        // every table entry is filled and only the length check can fire.
        lens[0] = 1;
        lens[1] = 1;
        let full = DecodeTable::new(&lens);
        assert!(read_bits_with(&[], &full, 1).is_err(), "no bits, yet a symbol was produced");

        // An under-full tree leaves holes: one symbol at length 2 fills a
        // quarter of the table and the rest reads back as length 0.
        let mut sparse = [0u8; 256];
        sparse[7] = 2;
        let holed = DecodeTable::new(&sparse);
        let mut hit_hole = false;
        for byte in 0u8..=255 {
            if read_bits_with(&[byte, byte], &holed, 1).is_err() {
                hit_hole = true;
                break;
            }
        }
        assert!(hit_hole, "no byte landed in a hole, so the refusal never ran");
        // the same through the path that reads four codes per refill
        assert!(read_bits_with(&[0xff; 16], &holed, 8).is_err());
        assert_eq!(read_bits_with(&[0; 16], &holed, 8).unwrap().0, [7; 8]);
    }

    /// Fibonacci counts make the tree as deep as it can be, so the length
    /// limit leaves codes of exactly MAX_LEN, which the table must index.
    #[test]
    fn codes_of_the_longest_length_roundtrip() {
        let (mut input, mut a, mut b) = (Vec::new(), 1usize, 1usize);
        for s in 0..20u8 {
            input.extend(core::iter::repeat_n(s, a));
            (a, b) = (b, a + b);
        }
        let mut hist = [0u64; 256];
        for &c in &input {
            hist[usize::from(c)] += 1;
        }
        assert_eq!(code_lengths(&hist).iter().max(), Some(&(MAX_LEN as u8)));
        let coded = encode(&input).expect("skewed input shrinks");
        assert_eq!(decode(&coded, input.len()).unwrap().0, input);
    }

    #[test]
    fn roundtrips_and_shrinks_text() {
        let mut text = Vec::new();
        for i in 0..300 {
            text.extend_from_slice(format!("record {i}: the quick brown fox\n").as_bytes());
        }
        let coded = encode(&text).expect("text must shrink");
        assert!(coded.len() < text.len());
        let (back, used) = decode(&coded, text.len()).unwrap();
        assert_eq!(back, text);
        assert_eq!(used, coded.len());
    }

    #[test]
    fn single_symbol_and_skewed_inputs_roundtrip() {
        for input in [vec![7u8; 500], (0..=255u8).cycle().take(3000).collect::<Vec<_>>()] {
            if let Some(coded) = encode(&input) {
                let (back, _) = decode(&coded, input.len()).unwrap();
                assert_eq!(back, input);
            }
        }
    }

    #[test]
    fn corrupt_headers_reject() {
        let text = b"aaaaabbbbbcccccdddddaaaaabbbbb".repeat(20);
        let mut coded = encode(&text).unwrap();
        // Over-full Kraft sum: every symbol claims a 1-bit code.
        for b in coded.iter_mut().take(HEADER_LEN) {
            *b = 0x11;
        }
        assert!(decode(&coded, text.len()).is_err());
        assert!(decode(&[0u8; 10], 5).is_err(), "short header must reject");
    }
}
