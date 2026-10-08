//! The decode side of the literal coder: header validation, the flat
//! lookup table and the bit reader.

use alloc::vec;
use alloc::vec::Vec;

use super::{HEADER_LEN, MAX_LEN, canonical_codes, reverse};
use crate::DecodeError;

/// Decode `n` literal bytes from `[header][bitstream]`. Returns the
/// literals and the total bytes consumed from `buf`.
pub(crate) fn decode(buf: &[u8], n: usize) -> Result<(Vec<u8>, usize), DecodeError> {
    let header = buf.get(..HEADER_LEN).ok_or(DecodeError)?;
    let mut lens = [0u8; 256];
    for (i, &b) in header.iter().enumerate() {
        lens[i * 2] = b & 0x0f;
        lens[i * 2 + 1] = b >> 4;
    }
    validate_lens(&lens, n)?;
    let (out, used_bits) = read_bits(&buf[HEADER_LEN..], &lens, n)?;
    Ok((out, HEADER_LEN + used_bits.div_ceil(8) as usize))
}

/// Kraft validation: an over-full code space lets two codes alias;
/// reject instead of guessing.
pub(crate) fn validate_lens(lens: &[u8; 256], n: usize) -> Result<(), DecodeError> {
    // A length past MAX_LEN is not a code this format can express — the
    // encoder length-limits to it — and it must be rejected BEFORE the
    // Kraft sum, which subtracts the length from MAX_LEN. A header nibble
    // carries 0..=15 and MAX_LEN is 12, so a corrupt or crafted header
    // reaches that subtraction with 13, 14 or 15: a panic in a checked
    // build, and in release a masked shift that feeds the sum an arbitrary
    // number — defeating the over-full test this function exists to be.
    // (`decode_arbitrary` crash-80b8440d, second run of a target that had
    // been in the tree unrun.)
    if lens.iter().any(|&l| u32::from(l) > MAX_LEN) {
        return Err(DecodeError);
    }
    let kraft: u64 =
        lens.iter().filter(|&&l| l > 0).map(|&l| 1u64 << (MAX_LEN - u32::from(l))).sum();
    if kraft > (1u64 << MAX_LEN) || (n > 0 && kraft == 0) {
        return Err(DecodeError);
    }
    Ok(())
}

/// Upper bound on the initial reservation for a symbol count read out of
/// the frame — not a limit on the decode, which runs out of bits and
/// returns `DecodeError` on its own.
///
/// A Huffman code is at least one bit, so n symbols need at least n bits
/// and a stream of `len` bytes cannot honour a claim past `8 * len`.
/// Reserving on the claim instead let CI's first run of `decode_arbitrary`
/// ask for `malloc(10903093247)` — 10.9 GB — after the two sites in
/// `decode.rs` had already been bounded. That is the first pass's lesson
/// repeated: the fix had gone where the fuzzer pointed rather than
/// everywhere a length out of the frame reaches an allocation.
pub(crate) fn symbols_fit(n: usize, stream_len: usize) -> usize {
    n.min(stream_len.saturating_mul(8).saturating_add(64))
}

/// One table entry: the symbol and length of the code the index bits
/// start with, a second symbol whose code follows within the same bits,
/// their lengths together, and how many symbols the entry holds (0 for
/// bits no code starts with).
const fn entry(s1: u8, l1: u32, s2: u8, l2: u32, count: u32) -> u32 {
    s1 as u32 | (s2 as u32) << 8 | l1 << 16 | (l1 + l2) << 20 | count << 24
}

/// The flat decode table, indexed by the next bits of the stream, as
/// many as the longest code, reversed.
///
/// Every code shorter than the index owns a run of entries — one per
/// value of the bits it does not constrain — which is why each symbol is
/// written at `base`, `base + step`, `base + 2*step` and so on rather
/// than once. With `pairs`, an entry whose code leaves room for a whole
/// second code within its index also holds that code's symbol, which
/// costs a second pass over the table and halves the lookups a run of
/// short codes takes.
fn build_decode_table(lens: &[u8; 256], pairs: bool) -> Vec<u32> {
    let codes = canonical_codes(lens);
    // a table for one record is indexed by its longest code, so short
    // codes fill a small table; one built once for pairs takes every bit
    // a pair may span
    let longest = u32::from(lens.iter().copied().max().unwrap_or(0).max(1));
    let width = if pairs { MAX_LEN } else { longest };
    let size = 1usize << width;
    let mut table = vec![0u32; size];
    for s in 0..256 {
        let l = u32::from(lens[s]);
        if l == 0 {
            continue;
        }
        let mut ix = reverse(codes[s], l) as usize;
        while ix < size {
            table[ix] = entry(s as u8, l, 0, 0, 1);
            ix += 1 << l;
        }
    }
    if pairs {
        let single = table.clone();
        for (ix, e) in table.iter_mut().enumerate() {
            let l1 = (*e >> 16) & 15;
            let next = single[ix >> l1];
            let l2 = (next >> 16) & 15;
            if *e >> 24 == 1 && next >> 24 == 1 && l1 + l2 <= width {
                *e = entry(*e as u8, l1, next as u8, l2, 2);
            }
        }
    }
    table
}

/// Decode `n` symbols from an LSB-first bitstream under `lens`;
/// returns the bytes and the exact bits consumed.
pub(crate) fn read_bits(
    stream: &[u8],
    lens: &[u8; 256],
    n: usize,
) -> Result<(Vec<u8>, u64), DecodeError> {
    read_with(stream, &build_decode_table(lens, false), n)
}

/// A built flat decode table, so the build can be paid once.
///
/// `build_decode_table` allocates and fills up to 4,096 strided entries.
/// Under `read_bits` that runs once per record — for the
/// dictionary-carried table (flag 2) the lengths are a per-file
/// constant, so the whole thing was a pure function of something that
/// does not change between records. Measured at 400 B values it was
/// ~3.3 us of the 4.18 us a high-level decode took. Built once, it can
/// also afford the pairs.
pub(crate) struct DecodeTable(Vec<u32>, alloc::boxed::Box<super::QuadTable>);

impl DecodeTable {
    pub(crate) fn new(lens: &[u8; 256]) -> Self {
        Self(
            build_decode_table(lens, true),
            alloc::boxed::Box::new(super::QuadTable::from_lens(lens)),
        )
    }

    /// The same code as a four-stream table.
    pub(crate) fn quad(&self) -> &super::QuadTable {
        &self.1
    }
}

/// [`read_bits`] against a table someone else already built.
pub(crate) fn read_bits_with(
    stream: &[u8],
    table: &DecodeTable,
    n: usize,
) -> Result<(Vec<u8>, u64), DecodeError> {
    read_with(stream, &table.0, n)
}

fn read_with(stream: &[u8], table: &[u32], n: usize) -> Result<(Vec<u8>, u64), DecodeError> {
    let mask = (table.len() - 1) as u64;
    // `n` is a count read out of the frame. A Huffman code is at least one
    // bit, so n symbols need at least n bits and the stream cannot honour a
    // claim past `8 * stream.len()`. Reserving on the claim let CI's first
    // run of this target ask for malloc(10903093247) — 10.9 GB.
    if n > symbols_fit(n, stream.len()) {
        return Err(DecodeError);
    }
    let mut out = vec![0u8; n];
    let mut bits = Bits { stream, acc: 0, nbits: 0, pos: 0 };
    let mut i = 0;
    // a whole-word refill leaves at least 56 bits, enough for four
    // lookups of at most MAX_LEN bits, which write at most eight symbols;
    // only a hole in the table can stop them
    while n - i >= 8 && bits.refill_word() {
        let (w, mut j, mut hole) = (&mut out[i..i + 8], 0, false);
        for _ in 0..4 {
            let e = table[(bits.acc & mask) as usize];
            hole |= e >> 24 == 0;
            w[j] = e as u8;
            w[j + 1] = (e >> 8) as u8;
            let l = (e >> 20) & 15;
            bits.acc >>= l;
            bits.nbits -= l;
            j += (e >> 24) as usize;
        }
        if hole {
            return Err(DecodeError);
        }
        i += j;
    }
    for slot in &mut out[i..] {
        *slot = bits.read_one(table, mask)?;
    }
    // Consumed length by BIT accounting, not by prefetch position: the
    // reader may have pulled bytes past the last code (harmless — they
    // are the caller's next section), and the section boundary must
    // land exactly.
    Ok((out, bits.consumed()))
}

/// An LSB-first reader: `nbits` bits of `acc` are loaded and unread.
struct Bits<'a> {
    stream: &'a [u8],
    acc: u64,
    nbits: u32,
    pos: usize,
}

impl Bits<'_> {
    /// Eight bytes at once, when eight remain. Only whole bytes count as
    /// loaded; the bits past them are the stream's next ones, which the
    /// next refill ORs in again unchanged.
    fn refill_word(&mut self) -> bool {
        let Some(word) = self.stream.get(self.pos..self.pos + 8) else { return false };
        self.acc |= u64::from_le_bytes(word.try_into().expect("eight bytes")) << self.nbits;
        let take = (63 - self.nbits) / 8;
        self.pos += take as usize;
        self.nbits += take * 8;
        true
    }

    /// The last few bytes, one at a time.
    fn refill_bytes(&mut self) {
        while self.nbits < MAX_LEN && self.pos < self.stream.len() {
            self.acc |= u64::from(self.stream[self.pos]) << self.nbits;
            self.pos += 1;
            self.nbits += 8;
        }
    }

    /// One symbol, where the stream may be too near its end for a whole
    /// word and the next code may be longer than what is left.
    fn read_one(&mut self, table: &[u32], mask: u64) -> Result<u8, DecodeError> {
        if self.nbits < MAX_LEN && !self.refill_word() {
            self.refill_bytes();
        }
        let e = table[(self.acc & mask) as usize];
        let l = (e >> 16) & 15;
        if e >> 24 == 0 || l > self.nbits {
            return Err(DecodeError);
        }
        self.acc >>= l;
        self.nbits -= l;
        Ok(e as u8)
    }

    fn consumed(&self) -> u64 {
        self.pos as u64 * 8 - u64::from(self.nbits)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{code_lengths, write_bits};
    use super::*;

    /// A table built once holds pairs; one built per record does not. Both
    /// read every prefix of a stream to the same bytes and the same bits.
    #[test]
    fn a_paired_table_reads_what_a_single_one_does() {
        let mut text = Vec::new();
        for i in 0..200 {
            text.extend_from_slice(alloc::format!("key:{i} the value of record {i}\n").as_bytes());
        }
        let mut hist = [0u64; 256];
        for &c in &text {
            hist[usize::from(c)] += 1;
        }
        let lens = code_lengths(&hist);
        let mut stream = Vec::new();
        write_bits(&text, &lens, &mut stream);
        let paired = DecodeTable::new(&lens);
        let pairs = paired.0.iter().filter(|&&e| e >> 24 == 2).count();
        assert!(pairs > paired.0.len() / 2, "{pairs} of {}", paired.0.len());
        for n in [0, 1, 7, 8, 9, 15, 16, 17, 100, 1001, text.len()] {
            let (bytes, used) = read_bits_with(&stream, &paired, n).unwrap();
            assert_eq!(bytes, text[..n], "{n} symbols");
            assert_eq!((bytes, used), read_bits(&stream, &lens, n).unwrap(), "{n} symbols");
        }
    }
}
