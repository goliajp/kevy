//! Snapshot / replication / reshard load hooks on [`Store`] — the
//! `load_value` re-home dispatch and the stream loader. Split out of
//! `keyspace.rs` (500-LOC house rule); behaviour unchanged.

#[cfg(not(feature = "std"))]
use crate::nostd_prelude::*;

use alloc::sync::Arc;

use crate::value::{SetData, Value, ZSetData};
use crate::{Entry, SmallBytes, Store};

impl Store {
    /// Replace `key`'s value with `value`, keeping the deadline the key
    /// had to the nanosecond — none when it had none or did not exist.
    /// For a value computed elsewhere from this key's own, as PFMERGE's
    /// destination is.
    ///
    /// ```
    /// use std::time::Duration;
    /// let mut s = kevy_store::Store::new();
    /// s.set(b"k", b"a".to_vec(), Some(Duration::from_secs(100)), kevy_store::SetCondition::Always);
    /// s.set(b"v", b"b".to_vec(), None, kevy_store::SetCondition::Always);
    /// let (value, _) = s.clone_with_ttl(b"v").unwrap();
    /// s.put_keep_ttl(b"k".to_vec(), value);
    /// assert!(s.pttl(b"k") > 99_000);
    /// assert_eq!(s.get(b"k").unwrap().as_deref(), Some(&b"b"[..]));
    /// ```
    pub fn put_keep_ttl(&mut self, key: Vec<u8>, value: Value) {
        let deadline =
            self.live_entry(&key).and_then(|e| e.expire_at_ns.map(core::num::NonZeroU64::get));
        self.remove_entry(&key);
        self.insert_entry(SmallBytes::from_vec(key), Entry::new(value, deadline));
    }

    /// Insert one already-typed `(key, value, ttl)` triple, e.g. straight out
    /// of another store's [`Self::snapshot_each`] — the redistribution step
    /// both reshard paths (embedded `shards` bring-up, server routing
    /// migration) use to re-home keys after a layout change.
    // LOC-WAIVER: pure per-Value-variant dispatch table — one arm per
    // stored type routing it to its typed loader; no control flow.
    pub fn load_value(&mut self, key: &[u8], value: &Value, ttl_ms: Option<u64>) {
        let k = key.to_vec();
        match value {
            Value::Str(v) => self.load_str(k, v.to_vec(), ttl_ms),
            // L2: snapshot/replication load keeps the encoding — store as
            // Int directly to preserve the in-memory shape (and avoid the
            // SET-detect parse on the load path).
            Value::Int(n) => self.insert_loaded(k, Value::Int(*n), ttl_ms),
            // L1: preserve the Arc-backed encoding on snapshot/replication
            // load. Arc::clone is cheap; avoids re-copying the bytes.
            Value::ArcBulk(a) => self.insert_loaded(k, Value::ArcBulk(a.clone()), ttl_ms),
            // Column order comes from the declaration, not from the shard, so
            // a re-home keeps the packed encoding as it stands.
            Value::PackedRow(r) => self.insert_loaded(k, Value::PackedRow(r.clone()), ttl_ms),
            Value::Hash(h) => {
                self.load_hash(k, h.iter().map(|(f, v)| (f.to_vec(), v.to_vec())).collect(), ttl_ms)
            }
            // A.8: same shape as A.7 — re-materialise to the heap-backed
            // variant on snapshot/replication load. First mutation that
            // targets the key will go through the encoding-switch path
            // and (if size still fits) re-promote to the inline variant.
            Value::SmallHashInline(h) => {
                self.load_hash(k, h.iter().map(|(f, v)| (f.to_vec(), v.to_vec())).collect(), ttl_ms)
            }
            Value::SegHash(h) => {
                self.load_hash(k, h.iter().map(|(f, v)| (f.to_vec(), v.to_vec())).collect(), ttl_ms)
            }
            Value::SegSet(s) => self.load_set(k, s.keys().map(|m| m.to_vec()).collect(), ttl_ms),
            Value::List(l) => self.load_list(k, l.iter().cloned().collect(), ttl_ms),
            Value::SegList(l) => self.load_list(k, l.iter().cloned().collect(), ttl_ms),
            Value::SmallListInline(l) => {
                self.load_list(k, l.iter().map(<[u8]>::to_vec).collect(), ttl_ms)
            }
            Value::Set(s) => {
                self.load_set(k, s.iter().map(kevy_bytes::SmallBytes::to_vec).collect(), ttl_ms)
            }
            // A.7 O5: snapshot/replication load — re-materialise the
            // inline-encoded set as a `Value::Set`-backed `KevySet`. We
            // don't preserve the SmallSetInline encoding on reload
            // because (a) the upgrade path will naturally rebuild it on
            // the first SADD that targets the key, and (b) the snapshot
            // wire format already uses the OP_SET length-prefixed
            // payload — losing the inline encoding bit costs nothing
            // beyond one re-promotion on the first mutation.
            Value::SmallSetInline(s) => {
                self.load_set(k, s.iter().map(<[u8]>::to_vec).collect(), ttl_ms)
            }
            Value::ZSet(z) => {
                self.load_zset(k, z.ordered().map(|(m, sc)| (m.to_vec(), sc)).collect(), ttl_ms)
            }
            Value::SegZSet(z) => {
                self.load_zset(k, z.ordered().map(|(m, sc)| (m.to_vec(), sc)).collect(), ttl_ms)
            }
            Value::SmallZSetInline(z) => {
                self.load_zset(k, z.iter().map(|(m, sc)| (m.to_vec(), sc)).collect(), ttl_ms)
            }
            Value::Stream(st) => self.load_stream_value(k, st, ttl_ms),
            // shared as it stands: the first write copies only its chunk
            Value::Array(a) => self.insert_loaded(k, Value::Array(a.clone()), ttl_ms),
            // Unreachable by construction: every producer of a shipped
            // value (take_with_ttl / clone_with_ttl / snapshot_each
            // consumers) materializes cold values on ITS side —
            // a ColdRef names the source shard's vlog, which this store
            // cannot read. Skip rather than alias a foreign record;
            // loud in debug builds.
            Value::Cold(_) => debug_assert!(
                false,
                "load_value received a cold stub — source must materialize before shipping"
            ),
        }
    }

    /// [`Self::load_value`]'s stream arm: decode the live `StreamData`
    /// into the primitive tuples [`Self::load_stream`] takes.
    fn load_stream_value(&mut self, k: Vec<u8>, st: &crate::StreamData, ttl_ms: Option<u64>) {
        let entries: Vec<crate::stream::LoadedStreamEntry> = st
            .entries()
            .map(|(id, fv)| {
                let fvv = fv
                    .iter()
                    .map(|(f, v)| (f.as_slice().to_vec(), v.as_slice().to_vec()))
                    .collect();
                (id.ms, id.seq, fvv)
            })
            .collect();
        let last = st.last_id();
        let mxd = st.max_deleted_id();
        self.load_stream(
            k,
            entries,
            (last.ms, last.seq),
            (mxd.ms, mxd.seq),
            st.entries_added(),
            st.export_groups(),
            ttl_ms,
        );
    }

    /// Snapshot-load a stream: every entry plus the per-stream scalar
    /// state (last_id, max_deleted_id, entries_added) and the consumer
    /// groups are restored verbatim. Caller passes already-decoded
    /// primitive tuples; this fn does the [`SmallBytes`] /
    /// [`crate::StreamData`] conversion.
    #[allow(clippy::too_many_arguments)]
    pub fn load_stream(
        &mut self,
        key: Vec<u8>,
        entries: Vec<crate::stream::LoadedStreamEntry>,
        last_id: (u64, u64),
        max_deleted_id: (u64, u64),
        entries_added: u64,
        groups: Vec<crate::stream::LoadedGroup>,
        ttl_ms: Option<u64>,
    ) {
        let mut s = crate::stream::StreamData::default();
        for (ms, seq, fv) in entries {
            let id = crate::stream::StreamId::new(ms, seq);
            let fv_small: Vec<(SmallBytes, SmallBytes)> = fv
                .into_iter()
                .map(|(f, v)| (SmallBytes::from_vec(f), SmallBytes::from_vec(v)))
                .collect();
            s.load_entry(id, fv_small);
        }
        s.set_loaded_state(
            crate::stream::StreamId::new(last_id.0, last_id.1),
            crate::stream::StreamId::new(max_deleted_id.0, max_deleted_id.1),
            entries_added,
        );
        s.import_groups(groups);
        self.insert_loaded(key, Value::Stream(Arc::new(s)), ttl_ms);
    }

    /// Install a set from a snapshot or AOF replay. Duplicate members in
    /// the input collapse, as they would on SADD.
    pub fn load_set(&mut self, key: Vec<u8>, members: Vec<Vec<u8>>, ttl_ms: Option<u64>) {
        let n = members.len();
        let value = set_value(n, members.into_iter().map(SmallBytes::from_vec));
        self.insert_loaded(key, value, ttl_ms);
    }

    /// Install a sorted set from a snapshot or AOF replay as
    /// `(member, score)` pairs. Order in the input does not matter — the
    /// set orders itself, as it would on ZADD.
    pub fn load_zset(&mut self, key: Vec<u8>, pairs: Vec<(Vec<u8>, f64)>, ttl_ms: Option<u64>) {
        let mut z = ZSetData::default();
        for (m, score) in pairs {
            z.insert(&m, score);
        }
        self.insert_loaded(key, zset_value(z), ttl_ms);
    }
}

/// A set of `n` members in the form a live SADD of that many reaches: a
/// giant set goes straight into buckets, COW-ready.
pub(crate) fn set_value(n: usize, members: impl Iterator<Item = SmallBytes>) -> Value {
    if n > crate::seg_map::HS_PROMOTE {
        let mut seg = crate::seg_map::SegMap::default();
        for m in members {
            seg.insert(m, ());
        }
        return Value::SegSet(Arc::new(seg));
    }
    let set_data: SetData = members.collect();
    Value::Set(Arc::new(set_data))
}

/// `z` in the form a live ZADD of that many members reaches: a giant
/// zset goes straight into the segmented representation.
pub(crate) fn zset_value(z: ZSetData) -> Value {
    if z.len() > crate::zset_seg::Z_PROMOTE {
        Value::SegZSet(Arc::new(crate::zset_seg::SegZSetData::from_flat(&z)))
    } else {
        Value::ZSet(Arc::new(z))
    }
}

/// A list of `items` in the form a live push of that many reaches.
pub(crate) fn list_value(items: crate::value::ListData) -> Value {
    if items.len() > crate::list_seg::SEG_PROMOTE {
        Value::SegList(Arc::new(crate::list_seg::SegListData::from_flat(items)))
    } else {
        Value::List(Arc::new(items))
    }
}
