//! The decoder: token stream in, bytes out, every step bounds-checked.
//!
//! Speed comes from shape, not from unsafe: literal runs are
//! `extend_from_slice` (memcpy-class), non-overlapping matches are one
//! `extend_from_within`, and only the two genuinely irregular cases —
//! an overlapping match (offset < length: a repeating pattern by
//! definition) and a match crossing the dictionary/output boundary —
//! fall back to stepwise copies.
//!
//! That was once written as "an order of magnitude above the ~1 GB/s
//! budget floor", on the strength of `examples/k1_sanity`. That example
//! trains the dictionary on the very value it then compresses, so the
//! 4 KiB input becomes a 100-byte frame — a 41x ratio — and the decode
//! it times is one long match out of the dictionary. No stored value is
//! ever its own training sample.
//!
//! `examples/decode_budget` measures held-out values against a
//! dictionary trained on a different sample, which is the shape
//! `kevy-vlog` produces. On that shape the floor is met at 2.079 GB/s
//! fast and 1.265 through compaction — through `Dict`. Through
//! `decode`, which reparses the dictionary per call, it is 0.543 and
//! 0.045. See `lib.rs`'s note on the decode requirement.
//!
//! A frame that walks outside its promised bounds at any point is
//! rejected with [`DecodeError`]. That is a bound on the walk, and it is
//! worth being exact about what it is not.
//!
//! **This layer does not detect corruption, and is not where that
//! belongs.** A frame carries no checksum. A flipped bit that leaves
//! every offset and length in range produces a different, structurally
//! valid token stream, and the decode returns it — measured on a held-out
//! JSON frame, 38% of single-byte flips decode to output of exactly the
//! right length and the wrong contents. Integrity is `kevy-vlog`'s
//! per-record `crc32c`, checked in `verify_image` **before** the frame
//! reaches here; `lib.rs`'s decode says the same thing where it retries a
//! 5.0.0-era tag ("the record's CRC already vouched for the bytes").
//!
//! What this layer does guarantee, for arbitrary bytes: it never reads
//! outside a slice, never panics, never reserves on an unvalidated
//! length, and never returns more than `orig_len`. Truncation it does
//! catch, because a short frame cannot satisfy `out.len() == orig_len`.
//! `a_bit_flip_can_decode_to_something_else` in `tests.rs` holds the
//! distinction, so that the header cannot drift back into promising
//! integrity it does not provide.
//!
//! The header did promise exactly that, in those words. What
//! checked the promise was four sampled byte positions with one bit
//! pattern each, and on its own fixture 894 of 2356 positions mis-decode
//! — the four it happened to pick were not among them.

use alloc::vec::Vec;

use crate::DecodeError;

/// How much a frame could possibly expand to, as an upper bound on the
/// initial reservation — not a limit on the decode, which enforces
/// `orig_len` itself at every step.
///
/// `orig_len` is a number read out of the frame, and until the decode has
/// walked the frame it is a claim. Reserving on the claim let twelve bytes
/// ask for 2.86 GB (`decode_arbitrary` OOM, first run of a target that had
/// been in the tree unrun). The real ceiling comes from the format: a match
/// costs at least a token and two offset bytes, and each further length
/// byte adds at most 255 (`read_len`), so output per payload byte tends to
/// 255 from below. 256 with a slack for the 4 + 15 base is a safe
/// over-estimate — every honest frame still reserves exactly `orig_len`.
pub(crate) fn reserve_for(orig_len: usize, payload_len: usize) -> usize {
    orig_len.min(payload_len.saturating_mul(256).saturating_add(1024))
}

/// Bytes the output buffer runs past its limit, so a literal or a match
/// of up to 16 bytes is copied as 16 in one go, and a longer one in
/// steps of 16, without a call into `memcpy` per token.
const WILD: usize = 32;

/// For a match distance under 16 (a pattern of that period), the smallest
/// multiple of it that is at least 16: the distance 16-byte steps can read
/// behind once that much of the pattern is written. A table, because a
/// division per short match is a measured cost on x86.
const PERIOD16: [usize; 16] = [16, 16, 16, 18, 16, 20, 18, 21, 16, 18, 20, 22, 24, 26, 28, 30];
const _: () = {
    let mut d = 1;
    while d < 16 {
        assert!(PERIOD16[d] == 16usize.div_ceil(d) * d);
        d += 1;
    }
};

/// The output of one frame: a zeroed buffer of the frame's ceiling (see
/// [`reserve_for`]) plus [`WILD`], filled from the front.
struct Out {
    buf: Vec<u8>,
    o: usize,
    limit: usize,
}

impl Out {
    fn new(orig_len: usize, payload_len: usize) -> Out {
        let limit = reserve_for(orig_len, payload_len);
        Out { buf: alloc::vec![0; limit + WILD], o: 0, limit }
    }

    /// `src[at..at + len]`, read 16 at a time when that stays in `src`.
    #[inline(always)]
    fn literals(&mut self, src: &[u8], at: usize, len: usize) -> Result<(), DecodeError> {
        let end = at.checked_add(len).ok_or(DecodeError)?;
        if end > src.len() || self.o + len > self.limit {
            return Err(DecodeError);
        }
        if len <= 16 && at + 16 <= src.len() {
            self.buf[self.o..self.o + 16].copy_from_slice(&src[at..at + 16]);
        } else {
            self.buf[self.o..self.o + len].copy_from_slice(&src[at..end]);
        }
        self.o += len;
        Ok(())
    }

    /// The match `dist` back in `dict ++ output`, `len` long.
    #[inline(always)]
    fn copy_match(&mut self, dict: &[u8], dist: usize, len: usize) -> Result<(), DecodeError> {
        if dist == 0 || dist > self.o + dict.len() || self.o + len > self.limit {
            return Err(DecodeError);
        }
        let mut len = len;
        if dist > self.o {
            // starts in the dictionary and may run on into the output
            let start = dict.len() - (dist - self.o);
            let n = (dict.len() - start).min(len);
            let mut i = 0;
            // 16 at a time while that stays in the dictionary; the bytes
            // written past n are overwritten by what follows
            while i < n && start + i + 16 <= dict.len() {
                let step: [u8; 16] = dict[start + i..start + i + 16].try_into().expect("16 bytes");
                self.buf[self.o + i..self.o + i + 16].copy_from_slice(&step);
                i += 16;
            }
            if i < n {
                self.buf[self.o + i..self.o + n].copy_from_slice(&dict[start + i..start + n]);
            }
            self.o += n;
            len -= n;
        }
        if len > 0 {
            self.repeat(dist, len);
        }
        Ok(())
    }

    /// `len` bytes from `dist` back in the output, written 16 at a time
    /// and up to 30 past `len`. A distance under 16 is a pattern of that
    /// period, so a multiple of it of at least 16 is read behind instead.
    #[inline(always)]
    fn repeat(&mut self, dist: usize, len: usize) {
        let (o, mut d, mut i) = (self.o, dist, 0);
        if d < 16 {
            // whole periods one byte at a time up to at least 16, which is
            // then a period 16-byte steps can read behind
            let p = PERIOD16[d];
            for k in 0..p {
                self.buf[o + k] = self.buf[o + k - d];
            }
            i = p;
            d = p;
        }
        while i < len {
            // through a register, not memmove: the source ends at or before
            // the destination starts
            let step: [u8; 16] = self.buf[o + i - d..o + i - d + 16].try_into().expect("16 bytes");
            self.buf[o + i..o + i + 16].copy_from_slice(&step);
            i += 16;
        }
        self.o += len;
    }

    /// The common sequence in one step: up to 14 literals from `lits`
    /// (16 readable bytes), then a match of up to 18 bytes either at
    /// least 16 back in the output or wholly in the dictionary with 16
    /// bytes behind it — most sequences of text are this shape, and each
    /// takes its bounds once instead of per copy. `false`, having written
    /// nothing, for any other shape; the caller then takes the general
    /// path. The caller guarantees `o + 32 <= limit`.
    #[inline(always)]
    fn short(&mut self, dict: &[u8], lits: &[u8; 16], ln: usize, dist: usize, ml: usize) -> bool {
        let m = self.o + ln;
        if dist >= 16 && dist <= m {
            self.buf[self.o..self.o + 16].copy_from_slice(lits);
            // through a register: the source ends at or before the
            // destination starts, and a second step reads what the
            // first wrote, as a repeat does
            let s = m - dist;
            let step: [u8; 16] = self.buf[s..s + 16].try_into().expect("16 bytes");
            self.buf[m..m + 16].copy_from_slice(&step);
            if ml > 16 {
                let step: [u8; 16] = self.buf[s + 16..s + 32].try_into().expect("16 bytes");
                self.buf[m + 16..m + 32].copy_from_slice(&step);
            }
        } else if dist > m && dist - m <= dict.len() && dist - m >= 32 {
            self.buf[self.o..self.o + 16].copy_from_slice(lits);
            let s = dict.len() - (dist - m);
            self.buf[m..m + 32].copy_from_slice(&dict[s..s + 32]);
        } else {
            return false;
        }
        self.o = m + ml;
        true
    }

    fn finish(mut self, orig_len: usize) -> Result<Vec<u8>, DecodeError> {
        if self.o != orig_len {
            return Err(DecodeError);
        }
        self.buf.truncate(self.o);
        Ok(self.buf)
    }
}

/// Decode an LZ payload whose history is `dict ++ output`.
pub(crate) fn lz(dict: &[u8], payload: &[u8], orig_len: usize) -> Result<Vec<u8>, DecodeError> {
    let mut out = Out::new(orig_len, payload.len());
    let mut p = 0;
    loop {
        let token = *payload.get(p).ok_or(DecodeError)?;
        let (ln, mn) = ((token >> 4) as usize, (token & 0x0f) as usize);
        // a token, up to 14 inline literals (16 read) and an offset
        if ln < 15 && mn < 15 && p + 19 <= payload.len() && out.o + 32 <= out.limit {
            let q = p + 1 + ln;
            let dist = usize::from(u16::from_le_bytes([payload[q], payload[q + 1]]));
            let lits: &[u8; 16] = payload[p + 1..p + 17].try_into().expect("16 bytes");
            if out.short(dict, lits, ln, dist, mn + 4) {
                p = q + 2;
                continue;
            }
        }
        p += 1;
        let lit_len = read_len(payload, &mut p, (token >> 4) as usize)?;
        out.literals(payload, p, lit_len)?;
        p += lit_len;
        if p == payload.len() {
            break;
        }
        let off_bytes: [u8; 2] =
            payload.get(p..p + 2).ok_or(DecodeError)?.try_into().map_err(|_| DecodeError)?;
        let dist = usize::from(u16::from_le_bytes(off_bytes));
        p += 2;
        let len = read_len(payload, &mut p, (token & 0x0f) as usize)? + 4;
        out.copy_match(dict, dist, len)?;
    }
    out.finish(orig_len)
}

/// The literal section by flag: raw slice (0), inline-table Huffman
/// (1), or the dictionary's file-scoped table (2 — a frame that needs
/// it cannot decode without its dictionary); 3 and 4 are 1 and 2 as
/// four interleaved streams. Returns the literals and the section's
/// byte length.
fn read_literal_block<'a>(
    flag: u8,
    rest: &'a [u8],
    lit_total: usize,
    lens: Option<&[u8; 256]>,
    table: Option<&crate::huff::DecodeTable>,
) -> Result<(alloc::borrow::Cow<'a, [u8]>, usize), DecodeError> {
    match flag {
        0 => {
            let l = rest.get(..lit_total).ok_or(DecodeError)?;
            Ok((alloc::borrow::Cow::Borrowed(l), lit_total))
        }
        1 => {
            let (l, used) = crate::huff::decode(rest, lit_total)?;
            Ok((alloc::borrow::Cow::Owned(l), used))
        }
        2 => {
            // The dictionary-carried table. Built once per file when the
            // caller holds a `Dict`; built here from the lengths only
            // when it does not, which is the path `decode` takes.
            let (out, bits) = match table {
                Some(t) => crate::huff::read_bits_with(rest, t, lit_total)?,
                None => crate::huff::read_bits(rest, lens.ok_or(DecodeError)?, lit_total)?,
            };
            Ok((alloc::borrow::Cow::Owned(out), bits.div_ceil(8) as usize))
        }
        3 => {
            let (l, used) = crate::huff::quad_decode_inline(rest, lit_total)?;
            Ok((alloc::borrow::Cow::Owned(l), used))
        }
        4 => {
            let (l, used) = match table {
                Some(t) => crate::huff::quad_read(rest, t.quad(), lit_total)?,
                None => {
                    let t = crate::huff::QuadTable::from_lens(lens.ok_or(DecodeError)?);
                    crate::huff::quad_read(rest, &t, lit_total)?
                }
            };
            Ok((alloc::borrow::Cow::Owned(l), used))
        }
        _ => Err(DecodeError),
    }
}

/// Nibble plus 255-continuation extension.
#[inline(always)]
fn read_len(payload: &[u8], p: &mut usize, nibble: usize) -> Result<usize, DecodeError> {
    if nibble < 15 {
        return Ok(nibble);
    }
    let mut total = 15usize;
    loop {
        let b = *payload.get(*p).ok_or(DecodeError)?;
        *p += 1;
        total = total.checked_add(usize::from(b)).ok_or(DecodeError)?;
        if b != 255 {
            return Ok(total);
        }
    }
}

/// Decode a high-level payload: `[varint lit_total][flag]
/// [literal block][sequence stream]`. Literals come back as one bulk
/// pass (Huffman table loop or a plain slice), then the byte-aligned
/// sequence stream interleaves them with matches — same token grammar
/// as the fast level minus the inline literals.
pub(crate) fn lz_high(
    dict: &[u8],
    lens: Option<&[u8; 256]>,
    table: Option<&crate::huff::DecodeTable>,
    payload: &[u8],
    orig_len: usize,
) -> Result<Vec<u8>, DecodeError> {
    let (lit_total, rest) = crate::read_varint(payload)?;
    let (&flag, rest) = rest.split_first().ok_or(DecodeError)?;
    let (lits, seq_start) = read_literal_block(flag, rest, lit_total, lens, table)?;
    let seqs = rest.get(seq_start..).ok_or(DecodeError)?;
    let mut out = Out::new(orig_len, payload.len());
    let (mut p, mut lp) = (0usize, 0usize);
    loop {
        let token = *seqs.get(p).ok_or(DecodeError)?;
        let (ln, mn) = ((token >> 4) as usize, (token & 0x0f) as usize);
        // a token and an offset, and 16 literals readable
        if ln < 15
            && mn < 15
            && p + 3 <= seqs.len()
            && lp + 16 <= lits.len()
            && out.o + 32 <= out.limit
        {
            let dist = usize::from(u16::from_le_bytes([seqs[p + 1], seqs[p + 2]]));
            let l: &[u8; 16] = lits[lp..lp + 16].try_into().expect("16 bytes");
            if out.short(dict, l, ln, dist, mn + 4) {
                p += 3;
                lp += ln;
                continue;
            }
        }
        p += 1;
        let lit_len = read_len(seqs, &mut p, (token >> 4) as usize)?;
        out.literals(&lits, lp, lit_len)?;
        lp += lit_len;
        if p == seqs.len() {
            break;
        }
        let off_bytes: [u8; 2] =
            seqs.get(p..p + 2).ok_or(DecodeError)?.try_into().map_err(|_| DecodeError)?;
        let dist = usize::from(u16::from_le_bytes(off_bytes));
        p += 2;
        let len = read_len(seqs, &mut p, (token & 0x0f) as usize)? + 4;
        out.copy_match(dict, dist, len)?;
    }
    if lp != lits.len() {
        return Err(DecodeError);
    }
    out.finish(orig_len)
}
