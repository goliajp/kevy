//! `kevy-compress` — corpus-aware LZ for the tiered value log.
//!
//! # Why this exists
//!
//! PostgreSQL compresses **per datum** and skips values under ~2 KB
//! entirely; a 400 B row's redundancy lives *across* rows (field
//! names, enum members, shared prefixes) where a per-datum window
//! cannot see it. kevy's vlog is a **corpus** — a contiguous sample of
//! one keyspace — so a dictionary trained on the file reaches the
//! redundancy PG structurally cannot (RFC
//! the premise was measured before a line was written: on identical
//! 400 B values a shared dictionary encodes N values as O(dictionary)
//! + N × ~9 B while per-datum pays 89 B each, forever).
//!
//! # The three measured constraints this crate is shaped by
//!
//! - **Decode ≥ ~1 GB/s**: at 100 MiB/s a 4 KiB cold read spends
//!   38 % of its p99 budget in decode; a token + wildcopy design
//!   measured ~8 GB/s in its naive form. Speed is a requirement of the
//!   design, not a later optimisation.
//!
//!   **Met through [`Dict`], missed through [`decode`].** The cause was
//!   never the token grammar: the dictionary is per-file state and every
//!   entry point took it as a per-call argument. `examples/decode_budget`
//!   measures held-out values against a trained dictionary — the shape
//!   `kevy-vlog` produces — and reports, per value:
//!
//!   | path | `decode` | [`Dict::decode`] |
//!   |---|---|---|
//!   | fast | 0.388 GB/s | **2.124 GB/s** |
//!   | compaction | 0.052 GB/s | **1.913 GB/s** |
//!
//!   `kevy-vlog` holds one `Dict` per file, so a cold read takes the
//!   right column. `decode` stays for callers with nothing to hold it in,
//!   and is honest about what it costs.
//!
//!   Held-out 4 KiB chunks of prose (1,300 Huffman-coded literals and
//!   460 short matches each) are the hard case at the compaction level.
//!   One literal stream decodes a lookup at a time and each record's own
//!   table took nearly as long to build: about 0.65 GB/s on an Apple
//!   M-series core. Four interleaved streams with the table stored in
//!   canonical order reach about 1.05 GB/s there (fast level 1.4). On an
//!   i7-10700K it went from 0.45 to 0.64 GB/s, and then to 0.85 GB/s
//!   (fast level 1.00 → 1.39) once the sequence loop took a short
//!   sequence in one step and the literal reader's shift became an
//!   immediate. Per 4 KiB frame there, about half the time is
//!   the sequence loop (as at the fast level) and 30% the literal
//!   streams.
//!
//!   The earlier "order of magnitude above" reading came from
//!   `examples/k1_sanity`, which trains the dictionary on the same value
//!   it compresses; that decodes one long match out of the dictionary at
//!   a 41x ratio, which no stored value ever does.
//!
//!   The write side had the same shape and is fixed the same way:
//!   seeding the match table walks every dictionary position, so encode
//!   time was flat in input size — an 8-byte value cost more than a
//!   6 KiB one, because almost none of the work was about the value.
//!
//!   | path | `encode` | [`Dict::encode`] |
//!   |---|---|---|
//!   | fast | 12.5 us/value | **0.47 us** |
//!   | compaction | 11.3 us/value | **1.72 us** |
//!
//!   The frames are identical either way — `examples/decode_budget`
//!   asserts that before it reports a number, because a speedup that
//!   changed what was written would be a different change.
//! - **Never expand**: per-datum zlib on random 400 B values
//!   *grows* them by 11 B. The raw-frame fallback is therefore part of
//!   the format, not an optimisation.
//! - **The dictionary carries the corpus claim**: match-finding refinements move
//!   little; dictionary construction decides how much of the corpus
//!   ceiling is captured. **Measured, this is the wrong way round on the
//!   templated corpus**: a brute-force oracle over the same grammar
//!   reaches 181.8 B/value where the shipped single-probe finder reaches
//!   220.7 — 17.6 % of frame bytes — and `HT_BITS = 12` alone leaves
//!   43.5 % of the dictionary's distinct 4-grams unreachable, so a
//!   better `train` cannot cash in what it produces. The `train` entry point is deliberately a
//!   replaceable policy behind a stable signature.
//!
//! # Format
//!
//! A frame is `[tag: u8][orig_len: LEB128][payload]`.
//!
//! - `TAG_RAW`: payload is the input verbatim. Chosen whenever LZ
//!   would not save a byte — never-expanding is structural, not tuned.
//! - `TAG_LZ` / `TAG_LZ_DICT`: LZ4-style token stream (4-bit literal
//!   and match-length nibbles with 255-continuation bytes, 16-bit
//!   little-endian offsets, minimum match 4). With `TAG_LZ_DICT`
//!   offsets may reach back past the start of output into the
//!   caller-supplied dictionary, which is virtually prepended history.
//! - `TAG_LZH` / `TAG_LZH_DICT`: the same tokens, literals pulled into
//!   one block in front: raw, one Huffman stream, or from 256 literals
//!   on four interleaved ones, which releases before 7.6 refuse.
//!
//! The dictionary is **a parameter, never a dependency**: this crate
//! knows only bytes. Lifecycle (one dictionary per vlog file, seeded
//! across rotation, disposable with the file) belongs to the caller.
//!
//! ```
//! use kevy_compress::{encode, encode_high, decode, train};
//!
//! // No dictionary: an empty one is the ordinary LZ path.
//! let value = b"user:1 name=ada user:1 name=ada user:1 name=ada";
//! let frame = encode(b"", value);
//! assert_eq!(decode(b"", &frame).unwrap(), value);
//! assert!(frame.len() < value.len(), "repetition should compress");
//!
//! // Corpus-aware: a dictionary trained on samples that share a shape
//! // lets a SHORT value reference bytes it never carries itself.
//! let samples: Vec<&[u8]> = vec![
//!     b"{\"user\":1,\"role\":\"admin\"}",
//!     b"{\"user\":2,\"role\":\"admin\"}",
//!     b"{\"user\":3,\"role\":\"guest\"}",
//! ];
//! let dict = train(&samples, 4096);
//! let one = b"{\"user\":9,\"role\":\"admin\"}";
//! assert_eq!(decode(&dict, &encode(&dict, one)).unwrap(), one);
//!
//! // `encode_high` spends more time for a smaller frame; both decode
//! // with the same dictionary.
//! assert_eq!(decode(b"", &encode_high(b"", value)).unwrap(), value);
//!
//! // truncation is refused outright
//! assert!(decode(b"", &frame[..frame.len() / 2]).is_err());
//! ```

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

use alloc::vec::Vec;

mod decode;
mod dict;
mod encode;
mod huff;
mod tag;

pub use dict::Dict;
pub use tag::{MAX_OFFSET, TAG_LZ, TAG_LZ_DICT, TAG_LZH, TAG_LZH_DICT, TAG_RAW};

/// Magic prefix of a structured dictionary: `[magic][128 B code
/// lengths][content]`. The embedded table is the file-scoped entropy
/// model (one header per FILE instead of per record — the reason the
/// per-record Huffman header could not amortize at 400 B). A
/// dictionary without the magic is plain content bytes; the vlog is
/// disposable, so this format carries no compatibility burden.
const DICT_MAGIC: &[u8; 5] = b"KVCD1";

/// Split a dictionary into its optional entropy table and its content
/// (the match-history bytes).
fn parse_dict(dict: &[u8]) -> (Option<[u8; 256]>, &[u8]) {
    let Some(rest) = dict.strip_prefix(DICT_MAGIC.as_slice()) else {
        return (None, dict);
    };
    let Some((hdr, content)) = rest.split_at_checked(huff::HEADER_LEN) else {
        return (None, dict);
    };
    let mut lens = [0u8; 256];
    for (i, &b) in hdr.iter().enumerate() {
        lens[i * 2] = b & 0x0f;
        lens[i * 2 + 1] = b >> 4;
    }
    if huff::validate_lens(&lens, 1).is_err() {
        return (None, dict);
    }
    (Some(lens), content)
}

/// Decode failure: the frame does not decode to exactly what its
/// header promises. Truncated frames, and damage that puts an offset or
/// a length out of range, land here. A frame carries no checksum, so
/// damage that stays in range, or a different dictionary, can decode to
/// other bytes without an error; integrity is the caller's to check.
/// # Examples
///
/// ```
/// use kevy_compress::decode;
///
/// // A frame the decoder cannot trust is refused, not half-decoded.
/// assert!(decode(b"", b"\x01truncated").is_err());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DecodeError;

impl core::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("kevy-compress: corrupt or truncated frame")
    }
}

impl core::error::Error for DecodeError {}

/// Close a frame, or throw it away and store the input verbatim.
///
/// Never-expanding is a return value here, not a hope: an encoder that
/// could not beat the input hands back a `TAG_RAW` frame rather than a
/// larger one. Shared by all four entry points so the fallback cannot
/// drift between them.
fn finish_or_raw(frame: &mut Vec<u8>, tag: u8, ok: bool, input: &[u8]) {
    if ok {
        finish_header(frame, tag, input.len());
    } else {
        frame.clear();
        push_header(frame, TAG_RAW, input.len());
        frame.extend_from_slice(input);
    }
}

/// Encode `input` into a frame, using `dict` as shared history when it
/// pays. The result is **never longer than `input` plus the frame
/// header**: when LZ cannot save a byte — incompressible input,
/// adversarial input, anything — the frame stores the bytes raw.
/// # Examples
///
/// Encode and decode are inverses under the same dictionary. An empty
/// dictionary is valid and means "no shared prefix knowledge".
///
/// ```
/// let input = b"the quick brown fox jumps over the quick brown dog";
/// let frame = kevy_compress::encode(&[], input);
/// assert_eq!(kevy_compress::decode(&[], &frame).unwrap(), input);
/// ```
///
/// A frame must be decoded with the dictionary it was built with. The
/// frame does not record which one that was, so another dictionary of
/// the right length can decode to other bytes without an error.
///
/// ```
/// let frame = kevy_compress::encode(b"shared prefix", b"shared prefix and more");
/// assert_eq!(kevy_compress::decode(b"shared prefix", &frame).unwrap(),
///            b"shared prefix and more");
/// assert_ne!(kevy_compress::decode(b"shared prefiX", &frame).unwrap(),
///            b"shared prefix and more");
/// ```
#[must_use]
pub fn encode(dict: &[u8], input: &[u8]) -> Vec<u8> {
    let (_, content) = parse_dict(dict);
    let mut frame = Vec::with_capacity(input.len() + MAX_HEADER);
    let (tag, ok) = if input.len() >= encode::MIN_INPUT {
        encode::try_lz(content, None, input, &mut frame)
    } else {
        (TAG_RAW, false)
    };
    finish_or_raw(&mut frame, tag, ok, input);
    frame
}

/// Encode at the compaction level: same match finder, literals pulled
/// into one Huffman-coded block (zstd's shape). Strictly
/// smallest-wins: the result is the smaller of high / fast / raw, so
/// never-expanding holds here exactly as for [`encode`]. Costs roughly a
/// second serialization pass at encode time — which is the point: a
/// value re-encoded by compaction has proven cold (RFC §3).
/// # Examples
///
/// ```
/// use kevy_compress::{encode, encode_high, decode};
///
/// let v = b"ababababababababababababababababab";
/// // Same frame format, more search: never larger than `encode`'s.
/// assert!(encode_high(b"", v).len() <= encode(b"", v).len());
/// assert_eq!(decode(b"", &encode_high(b"", v)).unwrap(), v);
/// ```
#[must_use]
pub fn encode_high(dict: &[u8], input: &[u8]) -> Vec<u8> {
    let (lens, content) = parse_dict(dict);
    let mut frame = Vec::with_capacity(input.len() + MAX_HEADER);
    let (tag, ok) = if input.len() >= encode::MIN_INPUT {
        encode::try_high(content, lens.as_ref(), None, input, &mut frame)
    } else {
        (TAG_RAW, false)
    };
    finish_or_raw(&mut frame, tag, ok, input);
    frame
}

/// Decode one frame produced by [`encode`]. `dict` must be the same
/// bytes the encoder was given — the tag records whether the frame
/// depends on it at all.
///
/// # Errors
///
/// Returns [`DecodeError`] when `frame` is empty, its length prefix is
/// cut short or malformed, its tag is unknown, a raw frame's payload
/// length differs from the recorded length, the frame needs a dictionary
/// and `dict` has no content, or the compressed payload does not decode
/// to exactly the recorded length.
///
/// # Examples
///
/// ```
/// use kevy_compress::{encode, decode};
///
/// let v = b"the same dictionary that encoded it";
/// assert_eq!(decode(b"", &encode(b"", v)).unwrap(), v);
///
/// // Bytes that are not a frame are refused rather than guessed at.
/// assert!(decode(b"", b"").is_err());
/// assert!(decode(b"", b"\xff\xff\xff").is_err());
/// ```
pub fn decode(dict: &[u8], frame: &[u8]) -> Result<Vec<u8>, DecodeError> {
    // The tag first. `parse_dict` used to run above this line, so a
    // `TAG_RAW` or `TAG_LZ` frame — which never reads the dictionary —
    // still paid 128 header bytes unpacked into a 256-entry array and a
    // Kraft sum over all of it. Measured at +0.138 us, which is 111% of
    // a 400 B decode and 79% of a 64 B one.
    let (&tag, rest) = frame.split_first().ok_or(DecodeError)?;
    let (orig_len, payload) = read_varint(rest)?;
    if matches!(tag, TAG_RAW | TAG_LZ) {
        return match tag {
            TAG_RAW if payload.len() == orig_len => Ok(payload.to_vec()),
            TAG_RAW => Err(DecodeError),
            _ => decode::lz(&[], payload, orig_len),
        };
    }
    let (lens, content) = parse_dict(dict);
    match tag {
        TAG_LZ_DICT => {
            if content.is_empty() {
                return Err(DecodeError);
            }
            decode::lz(content, payload, orig_len)
        }
        TAG_LZH => match decode::lz_high(&[], None, None, payload, orig_len) {
            // Compat: the 5.0.0 encoder could emit a shared-table
            // (flag 2) literal block under TAG_LZH — the tag missed
            // the dict dependency (fuzz crash 6b733e74; fixed in
            // try_high). Those on-disk frames need the dict's lens
            // table: retry with it before declaring corrupt. The
            // record's CRC already vouched for the bytes.
            Err(DecodeError) if lens.is_some() => {
                decode::lz_high(&[], lens.as_ref(), None, payload, orig_len)
            }
            r => r,
        },
        TAG_LZH_DICT => {
            if content.is_empty() {
                return Err(DecodeError);
            }
            decode::lz_high(content, lens.as_ref(), None, payload, orig_len)
        }
        _ => Err(DecodeError),
    }
}

/// Build a dictionary from sample values under a byte budget.
///
/// v1 policy: evenly-strided whole samples until the budget fills —
/// the simplest construction that makes identical and near-identical
/// corpora hit the "O(dictionary) + N × small" shape. The premise
/// measurement says construction (not match-finding) is where corpus
/// capture is won, so expect this policy to be replaced behind the
/// same signature; its output is bytes, and bytes carry no versioning
/// burden (the dictionary dies with its vlog file).
/// # Examples
///
/// ```
/// use kevy_compress::{encode, decode, train};
///
/// // Samples that share a shape leave that shape in the dictionary, so
/// // a value carrying only the varying part still round-trips.
/// let samples: Vec<&[u8]> = vec![
///     b"GET /api/v1/users/1 HTTP/1.1",
///     b"GET /api/v1/users/2 HTTP/1.1",
///     b"GET /api/v1/users/3 HTTP/1.1",
/// ];
/// let dict = train(&samples, 1024);
/// assert!(dict.len() <= 1024, "the budget is a bound, not a hint");
///
/// let one = b"GET /api/v1/users/9 HTTP/1.1";
/// assert_eq!(decode(&dict, &encode(&dict, one)).unwrap(), one);
/// ```
#[must_use]
pub fn train(samples: &[&[u8]], budget: usize) -> Vec<u8> {
    let mut dict = Vec::with_capacity(budget.min(MAX_OFFSET + 256));
    if samples.is_empty() || budget == 0 {
        return dict;
    }
    // File-scoped entropy table: one 128 B header per FILE amortizes
    // where the per-record header measured itself out at 400 B.
    // Add-one smoothing keeps every byte codable, so a block never
    // falls back merely because it contains a byte the samples lacked.
    // The header spends budget like anything else; a budget too small
    // to leave meaningful content after it skips the table.
    let header = DICT_MAGIC.len() + huff::HEADER_LEN;
    if budget >= header * 8 {
        emit_table(samples, &mut dict);
    }
    // Content is what back-references reach: clamp IT to the offset
    // limit; the header rides above that reach.
    let budget = (budget - dict.len()).min(MAX_OFFSET);
    // Stride so picks span the corpus rather than clustering at the
    // front — rotation seeding hands us *old* files' bytes first, and
    // the tail is as representative as the head. Exact duplicates are
    // skipped: a dictionary is a model, and a second copy of a sample
    // teaches it nothing while charging every record its amortized
    // bytes (the corpora comparison measured the un-deduped version paying
    // 65 B/value of dictionary for an identical corpus whose whole
    // model is one 400 B value).
    let mut need = budget;
    let avg = samples.iter().map(|s| s.len()).sum::<usize>() / samples.len().max(1);
    let stride = if avg == 0 { 1 } else { (samples.len() * avg / budget).max(1) };
    let mut seen = alloc::collections::BTreeSet::new();
    let mut i = 0;
    while i < samples.len() && need > 0 {
        if seen.insert(fnv1a(samples[i])) {
            let take = samples[i].len().min(need);
            dict.extend_from_slice(&samples[i][..take]);
            need -= take;
        }
        i += stride;
    }
    dict
}

/// The dictionary's file-scoped entropy table: magic + packed code
/// lengths from an add-one-smoothed histogram of the sample bytes.
fn emit_table(samples: &[&[u8]], dict: &mut Vec<u8>) {
    let mut hist = [1u64; 256];
    for s in samples {
        for &b in *s {
            hist[b as usize] += 1;
        }
    }
    dict.extend_from_slice(DICT_MAGIC);
    let lens = huff::code_lengths(&hist);
    for pair in lens.as_chunks::<2>().0 {
        dict.push(pair[0] | (pair[1] << 4));
    }
}

/// Sample identity for training dedup — FNV-1a over the whole sample.
/// A collision merely drops one sample from the dictionary; it cannot
/// affect correctness (the dictionary is advisory bytes).
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// Largest header: tag byte plus a five-byte LEB128 length.
const MAX_HEADER: usize = 6;

fn push_header(out: &mut Vec<u8>, tag: u8, orig_len: usize) {
    out.push(tag);
    push_varint(out, orig_len);
}

pub(crate) fn push_varint(out: &mut Vec<u8>, value: usize) {
    let mut v = value as u64;
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            break;
        }
        out.push(b | 0x80);
    }
}

/// The LZ path writes its payload first (so it can abort to raw
/// without having written a header); splice the header in front once
/// the payload has proven itself.
fn finish_header(frame: &mut Vec<u8>, tag: u8, orig_len: usize) {
    let mut header = Vec::with_capacity(MAX_HEADER);
    push_header(&mut header, tag, orig_len);
    frame.splice(0..0, header);
}

pub(crate) fn read_varint(buf: &[u8]) -> Result<(usize, &[u8]), DecodeError> {
    let mut v: u64 = 0;
    let mut shift = 0u32;
    for (i, &b) in buf.iter().enumerate() {
        if shift >= 35 {
            return Err(DecodeError);
        }
        v |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return Ok((v as usize, &buf[i + 1..]));
        }
        shift += 7;
    }
    Err(DecodeError)
}

// Send and Sync are part of the public contract: a change that loses
// either fails to compile here rather than in a caller.
const _: () = {
    const fn send_sync<T: Send + Sync>() {}
    send_sync::<DecodeError>();
    send_sync::<Dict>();
};

#[cfg(test)]
mod tests;
