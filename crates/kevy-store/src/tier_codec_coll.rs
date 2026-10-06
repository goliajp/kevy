//! The vlog payloads of cold lists, sets, sorted sets, streams and
//! arrays. Counts and lengths are u32 little-endian (a record body is at
//! most 1 GiB), ids and scores u64 / f64 bits:
//!
//! - **list**: `[n]` then each element `[len][bytes]`, in order
//! - **set**: `[n]` then each member `[len][bytes]`
//! - **zset**: `[n]` then each `[score][len][member]`, in score order
//! - **array**: `[cursor u64][n]` then each `[index u64][shape u8]` and
//!   the value: a string `[len][bytes]`, an integer `i64`, a double's bits
//! - **stream**: last id, max deleted id, entries added, `[n]` entries
//!   `[ms][seq][nfields]` with `[len][field][len][value]` each, then the
//!   consumer groups in the exchange form the snapshot also writes
//!
//! A value reads back through the same builders a snapshot load uses, so
//! it lands in the form its size gives it, exactly as if loaded.

#[cfg(not(feature = "std"))]
use crate::nostd_prelude::*;
use alloc::collections::VecDeque;
use alloc::sync::Arc;

use kevy_bytes::{Scalar, ScalarRef};

use crate::keyspace_load::{list_value, set_value, zset_value};
use crate::stream::{LoadedGroup, StreamData, StreamId};
use crate::tier_codec::pairs_fit;
use crate::value::{SmallBytes, Value, ZSetData};
use crate::value_cold::{
    COLD_TAG_ARRAY, COLD_TAG_LIST, COLD_TAG_SET, COLD_TAG_STREAM, COLD_TAG_ZSET,
};

const SHAPE_BYTES: u8 = 0;
const SHAPE_INT: u8 = 1;
const SHAPE_REAL: u8 = 2;
const SHAPE_REAL_DOTTED: u8 = 3;

/// Encode a heap list, set, sorted set, stream or array; `None` for any
/// other value.
pub(crate) fn encode(v: &Value) -> Option<(Vec<u8>, u8)> {
    let mut out = Vec::new();
    let tag = match v {
        Value::List(l) => {
            items(&mut out, l.len(), l.iter().map(Vec::as_slice));
            COLD_TAG_LIST
        }
        Value::SegList(l) => {
            items(&mut out, l.len(), l.iter().map(Vec::as_slice));
            COLD_TAG_LIST
        }
        Value::Set(s) => {
            items(&mut out, s.len(), s.iter().map(SmallBytes::as_slice));
            COLD_TAG_SET
        }
        Value::SegSet(s) => {
            items(&mut out, s.len(), s.keys().map(SmallBytes::as_slice));
            COLD_TAG_SET
        }
        Value::ZSet(z) => {
            scored(&mut out, z.len(), z.ordered());
            COLD_TAG_ZSET
        }
        Value::SegZSet(z) => {
            scored(&mut out, z.len(), z.ordered());
            COLD_TAG_ZSET
        }
        Value::Array(a) => {
            put_u64(&mut out, a.cursor());
            put_u32(&mut out, a.count() as u32);
            for (i, v) in a.range(0, crate::ARRAY_MAX_INDEX) {
                put_u64(&mut out, i);
                put_scalar(&mut out, v);
            }
            COLD_TAG_ARRAY
        }
        Value::Stream(s) => {
            put_stream(&mut out, s);
            COLD_TAG_STREAM
        }
        _ => return None,
    };
    Some((out, tag))
}

/// Decode a payload [`encode`] wrote under `tag`.
pub(crate) fn decode(tag: u8, p: &[u8]) -> Result<Value, &'static str> {
    let mut r = Reader { p, at: 0 };
    let v = match tag {
        COLD_TAG_LIST => {
            let n = r.u32()? as usize;
            let mut l = VecDeque::with_capacity(pairs_fit(n, p.len()));
            for _ in 0..n {
                l.push_back(r.chunk()?.to_vec());
            }
            list_value(l)
        }
        COLD_TAG_SET => {
            let n = r.u32()? as usize;
            let mut m = Vec::with_capacity(pairs_fit(n, p.len()));
            for _ in 0..n {
                m.push(SmallBytes::from_slice(r.chunk()?));
            }
            set_value(n, m.into_iter())
        }
        COLD_TAG_ZSET => {
            let n = r.u32()?;
            let mut z = ZSetData::default();
            for _ in 0..n {
                let score = f64::from_bits(r.u64()?);
                z.insert(r.chunk()?, score);
            }
            zset_value(z)
        }
        COLD_TAG_ARRAY => decode_array(&mut r)?,
        COLD_TAG_STREAM => Value::Stream(Arc::new(decode_stream(&mut r)?)),
        _ => return Err("tier: unknown cold type tag"),
    };
    if r.at != p.len() {
        return Err("tier: collection payload has trailing bytes");
    }
    Ok(v)
}

fn items<'a>(out: &mut Vec<u8>, n: usize, it: impl Iterator<Item = &'a [u8]>) {
    put_u32(out, n as u32);
    for b in it {
        put_chunk(out, b);
    }
}

fn scored<'a>(out: &mut Vec<u8>, n: usize, it: impl Iterator<Item = (&'a [u8], f64)>) {
    put_u32(out, n as u32);
    for (m, score) in it {
        put_u64(out, score.to_bits());
        put_chunk(out, m);
    }
}

fn put_scalar(out: &mut Vec<u8>, v: ScalarRef<'_>) {
    match v {
        ScalarRef::Bytes(b) => {
            out.push(SHAPE_BYTES);
            put_chunk(out, b);
        }
        ScalarRef::Int(n) => {
            out.push(SHAPE_INT);
            put_u64(out, n as u64);
        }
        ScalarRef::Real { value, dotted } => {
            out.push(if dotted { SHAPE_REAL_DOTTED } else { SHAPE_REAL });
            put_u64(out, value.to_bits());
        }
    }
}

fn decode_array(r: &mut Reader<'_>) -> Result<Value, &'static str> {
    let cursor = r.u64()?;
    let n = r.u32()?;
    let mut a = crate::array::ArrayData::default();
    for _ in 0..n {
        let i = r.u64()?;
        let v = match r.u8()? {
            SHAPE_BYTES => Scalar::bytes(r.chunk()?),
            SHAPE_INT => Scalar::int(r.u64()? as i64),
            SHAPE_REAL => Scalar::real(f64::from_bits(r.u64()?), false),
            SHAPE_REAL_DOTTED => Scalar::real(f64::from_bits(r.u64()?), true),
            _ => return Err("tier: unknown array value shape"),
        };
        a.set_scalar(i, v);
    }
    a.set_cursor(cursor);
    Ok(Value::Array(Arc::new(a)))
}

fn put_stream(out: &mut Vec<u8>, s: &StreamData) {
    for id in [s.last_id(), s.max_deleted_id()] {
        put_u64(out, id.ms);
        put_u64(out, id.seq);
    }
    put_u64(out, s.entries_added());
    put_u32(out, s.length() as u32);
    for (id, fv) in s.entries() {
        put_u64(out, id.ms);
        put_u64(out, id.seq);
        put_u32(out, fv.len() as u32);
        for (f, v) in fv {
            put_chunk(out, f.as_slice());
            put_chunk(out, v.as_slice());
        }
    }
    let groups = s.export_groups();
    put_u32(out, groups.len() as u32);
    for g in &groups {
        put_group(out, g);
    }
}

fn put_group(out: &mut Vec<u8>, g: &LoadedGroup) {
    put_chunk(out, &g.name);
    put_u64(out, g.last_delivered.0);
    put_u64(out, g.last_delivered.1);
    match g.entries_read {
        Some(n) => {
            out.push(1);
            put_u64(out, n);
        }
        None => out.push(0),
    }
    for list in [&g.consumers, &g.active] {
        put_u32(out, list.len() as u32);
        for (name, at) in list {
            put_chunk(out, name);
            put_u64(out, *at);
        }
    }
    put_u32(out, g.pel.len() as u32);
    for (ms, seq, consumer, delivered_at, count) in &g.pel {
        put_u64(out, *ms);
        put_u64(out, *seq);
        put_chunk(out, consumer);
        put_u64(out, *delivered_at);
        put_u64(out, *count);
    }
}

fn decode_stream(r: &mut Reader<'_>) -> Result<StreamData, &'static str> {
    let last = StreamId::new(r.u64()?, r.u64()?);
    let max_deleted = StreamId::new(r.u64()?, r.u64()?);
    let added = r.u64()?;
    let mut s = StreamData::default();
    for _ in 0..r.u32()? {
        let id = StreamId::new(r.u64()?, r.u64()?);
        let nf = r.u32()? as usize;
        let mut fv = Vec::with_capacity(pairs_fit(nf, r.p.len()));
        for _ in 0..nf {
            fv.push((SmallBytes::from_slice(r.chunk()?), SmallBytes::from_slice(r.chunk()?)));
        }
        s.load_entry(id, fv);
    }
    s.set_loaded_state(last, max_deleted, added);
    let mut groups = Vec::new();
    for _ in 0..r.u32()? {
        groups.push(decode_group(r)?);
    }
    s.import_groups(groups);
    Ok(s)
}

fn decode_group(r: &mut Reader<'_>) -> Result<LoadedGroup, &'static str> {
    let name = r.chunk()?.to_vec();
    let last_delivered = (r.u64()?, r.u64()?);
    let entries_read = match r.u8()? {
        0 => None,
        _ => Some(r.u64()?),
    };
    let mut lists = [Vec::new(), Vec::new()];
    for list in &mut lists {
        for _ in 0..r.u32()? {
            list.push((r.chunk()?.to_vec(), r.u64()?));
        }
    }
    let [consumers, active] = lists;
    let mut pel = Vec::new();
    for _ in 0..r.u32()? {
        pel.push((r.u64()?, r.u64()?, r.chunk()?.to_vec(), r.u64()?, r.u64()?));
    }
    Ok(LoadedGroup::new(name, last_delivered, consumers, pel).with_reads(entries_read, active))
}

fn put_u32(out: &mut Vec<u8>, n: u32) {
    out.extend_from_slice(&n.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, n: u64) {
    out.extend_from_slice(&n.to_le_bytes());
}

fn put_chunk(out: &mut Vec<u8>, b: &[u8]) {
    put_u32(out, b.len() as u32);
    out.extend_from_slice(b);
}

/// A cursor over a payload; every read fails on a short payload.
struct Reader<'a> {
    p: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], &'static str> {
        let end = self.at.checked_add(n).ok_or("tier: offset overflow")?;
        let out = self.p.get(self.at..end).ok_or("tier: truncated collection payload")?;
        self.at = end;
        Ok(out)
    }

    fn u8(&mut self) -> Result<u8, &'static str> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, &'static str> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().expect("4 bytes")))
    }

    fn u64(&mut self) -> Result<u64, &'static str> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().expect("8 bytes")))
    }

    fn chunk(&mut self) -> Result<&'a [u8], &'static str> {
        let n = self.u32()? as usize;
        self.take(n)
    }
}
