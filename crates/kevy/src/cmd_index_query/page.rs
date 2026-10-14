//! A scalar page encoded as the segment is walked: no copy per hit.

use kevy_index::IndexValue;
use kevy_store::Store;

use super::ST_OK;
use super::wire::{encode_value, peek_hydration};

/// The hits of one page, each `[klen u32][key][value]`, in one buffer.
#[derive(Default)]
pub(super) struct HitPage {
    buf: Vec<u8>,
    /// Hit `i`'s whole encoding and its key, as byte ranges of `buf`.
    spans: Vec<Span>,
}

#[derive(Clone, Copy)]
struct Span {
    start: u32,
    key: u32,
    key_end: u32,
    end: u32,
}

impl HitPage {
    pub(super) fn push(&mut self, v: &IndexValue, k: &[u8]) {
        let start = self.buf.len() as u32;
        self.buf.extend_from_slice(&(k.len() as u32).to_le_bytes());
        let key = self.buf.len() as u32;
        self.buf.extend_from_slice(k);
        let key_end = self.buf.len() as u32;
        encode_value(&mut self.buf, v);
        self.spans.push(Span { start, key, key_end, end: self.buf.len() as u32 });
    }

    fn hit(&self, s: Span) -> &[u8] {
        &self.buf[s.start as usize..s.end as usize]
    }

    /// The hit chunk `[ST_OK][count u32]` then each hit followed by its
    /// hydration row; the rows are read after the walk, since the segment
    /// borrow holds the store.
    pub(super) fn chunk(&self, store: &mut Store, fields: &[Vec<u8>]) -> Vec<u8> {
        let n = self.spans.len();
        let mut chunk = Vec::with_capacity(5 + self.buf.len() + n);
        chunk.push(ST_OK);
        chunk.extend_from_slice(&(n as u32).to_le_bytes());
        if fields.is_empty() {
            // an empty row is its field count, 0
            for &s in &self.spans {
                chunk.extend_from_slice(self.hit(s));
                chunk.push(0);
            }
            return chunk;
        }
        let keys: Vec<&[u8]> =
            self.spans.iter().map(|s| &self.buf[s.key as usize..s.key_end as usize]).collect();
        let rows = peek_hydration(store, &keys, fields);
        for (i, &s) in self.spans.iter().enumerate() {
            chunk.extend_from_slice(self.hit(s));
            rows.encode(i, &mut chunk);
        }
        chunk
    }
}
