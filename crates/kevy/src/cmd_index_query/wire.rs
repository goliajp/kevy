//! Chunk / cursor wire encoding shared by the per-shard ops and the
//! origin reduce.

use kevy_index::{Cursor, IndexValue};
use kevy_store::Store;

use super::ST_OK;

pub(crate) fn encode_value(out: &mut Vec<u8>, v: &IndexValue) {
    v.encode(out);
}

pub(crate) fn decode_value(b: &[u8], pos: &mut usize) -> Option<IndexValue> {
    IndexValue::decode(b, pos)
}

pub(crate) fn decode_view_cursor(raw: &[u8]) -> Option<(IndexValue, Vec<u8>)> {
    decode_cursor(raw).map(|c| (c.value, c.key))
}

pub(super) fn decode_cursor(raw: &[u8]) -> Option<Cursor> {
    if raw == b"0" {
        return None;
    }
    if !raw.len().is_multiple_of(2) {
        return None;
    }
    let mut bytes = Vec::with_capacity(raw.len() / 2);
    for pair in raw.chunks(2) {
        let s = std::str::from_utf8(pair).ok()?;
        bytes.push(u8::from_str_radix(s, 16).ok()?);
    }
    let mut pos = 0usize;
    let value = decode_value(&bytes, &mut pos)?;
    let key = bytes.get(pos..)?.to_vec();
    Some(Cursor::new(value, key))
}

pub(super) fn unhex(raw: &[u8]) -> Option<Vec<u8>> {
    if !raw.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(raw.len() / 2);
    for pair in raw.chunks(2) {
        out.push(u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?);
    }
    Some(out)
}

pub(crate) fn hex(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len() * 2);
    for x in b {
        out.extend_from_slice(format!("{x:02x}").as_bytes());
    }
    out
}

/// A page's hydration rows, each already in its chunk form
/// `[fcount u8][(flen u32|MAX=nil, bytes)*]`, kept in one buffer: a
/// missing target or a non-hash one encodes all-nil.
pub(crate) struct HydrationRows {
    bytes: Vec<u8>,
    spans: Vec<(u32, u32)>,
    nfields: usize,
}

impl HydrationRows {
    pub(crate) fn new(rows: usize, nfields: usize) -> HydrationRows {
        HydrationRows { bytes: Vec::new(), spans: vec![(0, 0); rows], nfields }
    }

    /// Row `i` from its field values, `get(j)` the `j`-th field's.
    pub(crate) fn put<'a>(&mut self, i: usize, get: impl Fn(usize) -> Option<&'a [u8]>) {
        let start = self.bytes.len() as u32;
        self.bytes.push(self.nfields as u8);
        for j in 0..self.nfields {
            match get(j) {
                Some(v) => {
                    self.bytes.extend_from_slice(&(v.len() as u32).to_le_bytes());
                    self.bytes.extend_from_slice(v);
                }
                None => self.bytes.extend_from_slice(&u32::MAX.to_le_bytes()),
            }
        }
        self.spans[i] = (start, self.bytes.len() as u32);
    }

    /// Append row `i` to a chunk.
    pub(crate) fn encode(&self, i: usize, chunk: &mut Vec<u8>) {
        chunk.extend_from_slice(self.row(i));
    }

    /// Row `i` without its leading field count.
    pub(crate) fn fields(&self, i: usize) -> &[u8] {
        &self.row(i)[1..]
    }

    fn row(&self, i: usize) -> &[u8] {
        let (s, e) = self.spans[i];
        &self.bytes[s as usize..e as usize]
    }
}

/// Batched FIELDS hydration prefetch: ONE peek over the hits' keys — hot
/// rows lend their field bytes straight into the page buffer, cold rows
/// coalesce, sorted by `(file_id, offset)`, into one batched read
/// (io_uring secondary ring on Linux, ordered preads elsewhere); one
/// decode per cold ROW covers every requested field; nothing promotes and
/// the 2nd-touch gate never advances (a hydrated page is not an access
/// signal). One row per key, in hit order. Empty `fields` = no store
/// reads at all.
pub(crate) fn peek_hydration(
    store: &mut Store,
    keys: &[&[u8]],
    fields: &[Vec<u8>],
) -> HydrationRows {
    let mut rows = HydrationRows::new(keys.len(), fields.len());
    if fields.is_empty() {
        (0..keys.len()).for_each(|i| rows.put(i, |_| None));
        return rows;
    }
    let frefs: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
    crate::tier_read::with_cold_reader(|r| {
        store.peek_hash_rows_each(keys, &frefs, r, |i, row| match row {
            Ok(Some(f)) => rows.put(i, |j| f.get(j)),
            _ => rows.put(i, |_| None),
        })
    });
    rows
}

/// Append one hit's highlight block:
/// `[nfields u32] then per field [flen u32][name][nspans u32][(start u32, end u32)*]`.
/// Present in the chunk only when the query carried a HIGHLIGHT clause;
/// the reduce recovers that fact from the same argv.
pub(super) fn encode_highlight(chunk: &mut Vec<u8>, spans: &[super::FieldSpans]) {
    chunk.extend_from_slice(&(spans.len() as u32).to_le_bytes());
    for (name, ranges) in spans {
        chunk.extend_from_slice(&(name.len() as u32).to_le_bytes());
        chunk.extend_from_slice(name);
        chunk.extend_from_slice(&(ranges.len() as u32).to_le_bytes());
        for (s, e) in ranges {
            chunk.extend_from_slice(&s.to_le_bytes());
            chunk.extend_from_slice(&e.to_le_bytes());
        }
    }
}

/// Global-BM25 pass 1 (server): one shard's corpus counters. Chunk:
/// `[ST_OK][n_docs u64][total_len u64][ntok u32][(tlen u32, token, df u32)*]`
/// — the reduce sums `n_docs`/`total_len` and folds `df` by token into a
/// global [`kevy_text::CorpusStats`] (see `cmd_index_reduce::ranked`).
pub(super) fn encode_stats_chunk(
    chunk: &mut Vec<u8>,
    n_docs: u64,
    total_len: u64,
    tokdf: &[(Vec<u8>, u32)],
) {
    chunk.push(ST_OK);
    chunk.extend_from_slice(&n_docs.to_le_bytes());
    chunk.extend_from_slice(&total_len.to_le_bytes());
    chunk.extend_from_slice(&(tokdf.len() as u32).to_le_bytes());
    for (tok, df) in tokdf {
        chunk.extend_from_slice(&(tok.len() as u32).to_le_bytes());
        chunk.extend_from_slice(tok);
        chunk.extend_from_slice(&df.to_le_bytes());
    }
}

/// Decode a MATCH.SCORE stats element back into a [`kevy_text::CorpusStats`]
/// (per-shard side of pass 2; the origin encoder is
/// `cmd_index_reduce::ranked::encode_gstats_arg`). `None` on a truncated
/// blob.
pub(super) fn decode_gstats_arg(b: &[u8]) -> Option<kevy_text::CorpusStats> {
    let n_docs = f64::from_le_bytes(b.get(0..8)?.try_into().ok()?);
    let avgdl = f64::from_le_bytes(b.get(8..16)?.try_into().ok()?);
    let ntok = u32::from_le_bytes(b.get(16..20)?.try_into().ok()?) as usize;
    let mut pos = 20usize;
    let mut df = std::collections::HashMap::with_capacity(ntok);
    for _ in 0..ntok {
        let tlen = u32::from_le_bytes(b.get(pos..pos + 4)?.try_into().ok()?) as usize;
        pos += 4;
        let tok = b.get(pos..pos + tlen)?.to_vec();
        pos += tlen;
        let d = u32::from_le_bytes(b.get(pos..pos + 4)?.try_into().ok()?);
        pos += 4;
        df.insert(tok, d);
    }
    Some(kevy_text::CorpusStats::new(n_docs, avgdl, df))
}

/// Shared agg chunk encoding: `[ST_OK][n][(glen,g,count,sum,mmlen,mm)*]`.
pub(super) fn encode_agg_chunk(rows: &[(Vec<u8>, kevy_index::GroupStats)]) -> Vec<u8> {
    let mut chunk = vec![ST_OK];
    chunk.extend_from_slice(&(rows.len() as u32).to_le_bytes());
    for (g, st) in rows {
        chunk.extend_from_slice(&(g.len() as u32).to_le_bytes());
        chunk.extend_from_slice(g);
        chunk.extend_from_slice(&st.count.to_le_bytes());
        chunk.extend_from_slice(&st.sum.to_le_bytes());
        let mut mm = Vec::new();
        for v in [&st.min, &st.max] {
            match v {
                Some(x) => {
                    mm.push(1);
                    encode_value(&mut mm, x);
                }
                None => mm.push(0),
            }
        }
        chunk.extend_from_slice(&(mm.len() as u32).to_le_bytes());
        chunk.extend_from_slice(&mm);
    }
    chunk
}
