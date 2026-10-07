//! `Store::xlen` / `xrange` / `xrevrange` / `xread` / `xdel` / `xtrim_*`
//! / `xsetid` and the consumer-group wrappers — the per-keyspace stream
//! surface. `stream/mod.rs` owns the `StreamData` / `StreamId` types and
//! the entry-side ops; `xadd` is in `store_add.rs`.

use super::group::ReadGroupId;
use super::{
    AckMode, GroupCreateMode, MissingStream, PendingExtended, PendingSummary, StreamData, StreamId,
};
#[cfg(not(feature = "std"))]
use crate::nostd_prelude::*;
use crate::value::{SmallBytes, Value};
use crate::{Entry, Store, StoreError};
use alloc::sync::Arc;

/// Cloned-out view of stream entries, the cross-module wire form. Keeps
/// the same shape Redis sends and lets the callers stay decoupled from
/// the `SmallBytes` interning the store uses internally.
///
/// ```
/// # use kevy_store::*;
/// # let mut s = Store::new();
/// # for t in [1, 2] {
/// #     let f = vec![(b"f".to_vec(), b"v".to_vec())];
/// #     s.xadd(b"s", XAddIdSpec::AutoAll, f, MissingStream::Create, t)?;
/// # }
/// # s.xgroup_create(b"s", b"g", GroupCreateMode::AtId(StreamId::MIN), MissingStream::Refuse)?;
/// # s.xreadgroup(b"s", b"g", b"alice", ReadGroupId::New, None, AckMode::Pending, 100)?;
/// let batch: EntryBatch = s.xrange(b"s", StreamId::MIN, StreamId::MAX, None)?;
/// assert_eq!(batch.len(), 2);
/// let (id, fields) = &batch[0];
/// assert_eq!((*id, fields.as_slice()), (StreamId::new(1, 0), [(b"f".to_vec(), b"v".to_vec())].as_slice()));
/// # Ok::<(), kevy_store::StoreError>(())
/// ```
pub type EntryBatch = Vec<(StreamId, Vec<(Vec<u8>, Vec<u8>)>)>;

/// What a group read hands back: each entry with its fields, or with none
/// when a read of a consumer's history names an entry the stream no
/// longer holds.
///
/// ```
/// use kevy_store::{AckMode, GroupCreateMode, MissingStream, ReadGroupId, Store, StreamId, XAddIdSpec};
/// let mut s = Store::new();
/// for ms in 1..=2 {
///     let f = vec![(b"f".to_vec(), b"v".to_vec())];
///     s.xadd(b"s", XAddIdSpec::Explicit(StreamId::new(ms, 0)), f, MissingStream::Create, 0)?;
/// }
/// s.xgroup_create(b"s", b"g", GroupCreateMode::AtId(StreamId::MIN), MissingStream::Refuse)?;
/// s.xreadgroup(b"s", b"g", b"c", ReadGroupId::New, None, AckMode::Pending, 10)?;
/// s.xdel(b"s", &[StreamId::new(1, 0)])?;
/// let history = ReadGroupId::ReplayAfter(StreamId::MIN);
/// let got: GroupBatch = s.xreadgroup(b"s", b"g", b"c", history, None, AckMode::Pending, 20)?;
/// assert_eq!(got[0], (StreamId::new(1, 0), None), "deleted, still pending");
/// assert!(got[1].1.is_some());
/// # use kevy_store::GroupBatch;
/// # Ok::<(), kevy_store::StoreError>(())
/// ```
pub type GroupBatch = Vec<(StreamId, Option<Vec<(Vec<u8>, Vec<u8>)>>)>;

impl Store {
    pub(super) fn stream_mut(
        &mut self,
        key: &[u8],
        create: bool,
    ) -> Result<Option<&mut StreamData>, StoreError> {
        self.thaw(key, crate::value_cold::COLD_TAG_STREAM)?;
        if self.live_entry_mut(key).is_none() {
            if !create {
                return Ok(None);
            }
            self.insert_entry(
                SmallBytes::from_slice(key),
                Entry::new(Value::Stream(Arc::default()), None),
            );
        }
        match &mut self.map.get_mut(key).expect("present").value {
            Value::Stream(s) => Ok(Some(Arc::make_mut(s))),
            _ => Err(StoreError::WrongType),
        }
    }

    fn stream_ref(&mut self, key: &[u8]) -> Result<Option<&StreamData>, StoreError> {
        match self.read_entry(key, crate::value_cold::COLD_TAG_STREAM)? {
            None => Ok(None),
            Some(e) => match &e.value {
                Value::Stream(s) => Ok(Some(s.as_ref())),
                _ => Err(StoreError::WrongType),
            },
        }
    }

    /// A stream's consumer group as stored, read with no side effects:
    /// unlike [`Self::stream_view`] it expires nothing and promotes
    /// nothing, so a caller recording a write can read what the write
    /// left without changing it. `None` when the key holds no resident
    /// stream or the group is missing; a cold stream is not resident, so
    /// a check made before a write reads through [`Self::stream_view`].
    ///
    /// ```
    /// use kevy_store::{GroupCreateMode, StreamId, XAddIdSpec};
    /// let mut s = kevy_store::Store::new();
    /// s.xadd(b"s", XAddIdSpec::Explicit(StreamId::new(1, 1)), vec![(b"f".to_vec(), b"v".to_vec())], kevy_store::MissingStream::Create, 0).unwrap();
    /// s.xgroup_create(b"s", b"g", GroupCreateMode::AtId(StreamId::MIN), kevy_store::MissingStream::Refuse).unwrap();
    /// assert_eq!(s.stream_group_peek(b"s", b"g").unwrap().pending_count(), 0);
    /// assert!(s.stream_group_peek(b"s", b"nope").is_none());
    /// ```
    pub fn stream_group_peek(&self, key: &[u8], group: &[u8]) -> Option<&super::ConsumerGroup> {
        match &self.map.get(key)?.value {
            Value::Stream(s) => s.group(group),
            _ => None,
        }
    }

    /// Read-only access to a stream's `StreamData`, used by `XINFO`
    /// to inspect entries / groups / consumers without going through
    /// the wrapper layer. Returns `Ok(None)` for a missing key,
    /// `WrongType` for a non-stream value at `key`.
    ///
    /// # Errors
    /// [`StoreError::WrongType`] if `key` is not a stream.
    pub fn stream_view(&mut self, key: &[u8]) -> Result<Option<&StreamData>, StoreError> {
        self.stream_ref(key)
    }

    /// `XLEN key`. Returns 0 for a missing key.
    ///
    /// # Errors
    /// [`StoreError::WrongType`] if `key` is not a stream.
    pub fn xlen(&mut self, key: &[u8]) -> Result<u64, StoreError> {
        Ok(self.stream_ref(key)?.map_or(0, super::StreamData::length))
    }

    /// `XRANGE key start end [COUNT n]`.
    ///
    /// # Errors
    /// [`StoreError::WrongType`] if `key` is not a stream.
    pub fn xrange(
        &mut self,
        key: &[u8],
        start: StreamId,
        end: StreamId,
        count: Option<usize>,
    ) -> Result<EntryBatch, StoreError> {
        Ok(self
            .stream_ref(key)?
            .map_or_else(Vec::new, |s| super::clone_entries(s.range(start, end, count))))
    }

    /// `XREVRANGE key end start [COUNT n]`.
    ///
    /// # Errors
    /// [`StoreError::WrongType`] if `key` is not a stream.
    pub fn xrevrange(
        &mut self,
        key: &[u8],
        start: StreamId,
        end: StreamId,
        count: Option<usize>,
    ) -> Result<EntryBatch, StoreError> {
        Ok(self
            .stream_ref(key)?
            .map_or_else(Vec::new, |s| super::clone_entries(s.revrange(start, end, count))))
    }

    /// `XREAD ... STREAMS key last_seen [...]` — per-key part.
    ///
    /// # Errors
    /// [`StoreError::WrongType`] if `key` is not a stream.
    pub fn xread(
        &mut self,
        key: &[u8],
        last_seen: StreamId,
        count: Option<usize>,
    ) -> Result<EntryBatch, StoreError> {
        Ok(self
            .stream_ref(key)?
            .map_or_else(Vec::new, |s| super::clone_entries(s.read_after(last_seen, count))))
    }

    /// Resolve `$` as XREAD's "last-seen" to the stream's current last
    /// ID. Returns `MIN` for a missing key.
    ///
    /// # Errors
    /// [`StoreError::WrongType`] if `key` is not a stream.
    pub fn xread_dollar_last_id(&mut self, key: &[u8]) -> Result<StreamId, StoreError> {
        Ok(self.stream_ref(key)?.map_or(StreamId::MIN, super::StreamData::last_id))
    }

    /// `XDEL key id [...]`. Returns count actually removed.
    ///
    /// # Errors
    /// [`StoreError::WrongType`] if `key` is not a stream.
    pub fn xdel(&mut self, key: &[u8], ids: &[StreamId]) -> Result<u64, StoreError> {
        let n;
        {
            let Some(s) = self.stream_mut(key, false)? else {
                return Ok(0);
            };
            n = s.del_ids(ids);
        }
        if n > 0 {
            self.bump_if_watched(key);
            self.reweigh_entry(key);
        }
        Ok(n as u64)
    }

    /// `XTRIM key MAXLEN n`. Returns number removed.
    ///
    /// # Errors
    /// [`StoreError::WrongType`] if `key` is not a stream.
    pub fn xtrim_maxlen(&mut self, key: &[u8], maxlen: u64) -> Result<u64, StoreError> {
        self.xtrim(key, super::TrimTo::MaxLen(maxlen), super::TrimMode::Exact)
    }

    /// `XTRIM key MINID id`. Returns number removed.
    ///
    /// # Errors
    /// [`StoreError::WrongType`] if `key` is not a stream.
    pub fn xtrim_minid(&mut self, key: &[u8], minid: StreamId) -> Result<u64, StoreError> {
        self.xtrim(key, super::TrimTo::MinId(minid), super::TrimMode::Exact)
    }

    /// `XSETID key last-id [ENTRIESADDED n] [MAXDELETEDID id]`. Returns
    /// `NoSuchKey` for a missing key (answered as `ERR no such key`),
    /// `OutOfRange` when `last_id` is below the stream's top entry.
    ///
    /// # Errors
    /// [`StoreError::WrongType`] if `key` is not a stream, besides the
    /// `NoSuchKey` and `OutOfRange` described above.
    pub fn xsetid(
        &mut self,
        key: &[u8],
        last_id: StreamId,
        entries_added: Option<u64>,
        max_deleted_id: Option<StreamId>,
    ) -> Result<(), StoreError> {
        {
            let Some(s) = self.stream_mut(key, false)? else {
                return Err(StoreError::NoSuchKey);
            };
            s.xsetid(last_id, entries_added, max_deleted_id)?;
        }
        self.bump_if_watched(key);
        Ok(())
    }

    /// `XGROUP CREATE key group <id|$> [MKSTREAM]`. Returns `Ok(true)`
    /// when a fresh group was added; `Ok(false)` if the group already
    /// existed (caller emits `-BUSYGROUP`). A missing key is created
    /// with [`MissingStream::Create`] (`MKSTREAM`) and refused with
    /// `NoSuchKey` otherwise.
    ///
    /// # Errors
    /// [`StoreError::NoSuchKey`] for a missing key without `MKSTREAM`;
    /// [`StoreError::WrongType`] if `key` is not a stream.
    ///
    /// # Panics
    /// Never: the stream exists or has just been created.
    pub fn xgroup_create(
        &mut self,
        key: &[u8],
        group: &[u8],
        mode: GroupCreateMode,
        missing: MissingStream,
    ) -> Result<bool, StoreError> {
        let exists = self.live_entry(key).is_some();
        if !exists && missing == MissingStream::Refuse {
            return Err(StoreError::NoSuchKey);
        }
        let s = self.stream_mut(key, true)?.expect("created");
        let created = s.group_create(group, mode)?;
        self.bump_if_watched(key);
        self.reweigh_entry(key);
        Ok(created)
    }

    /// `XGROUP DESTROY key group`. Returns `true` if a group was dropped.
    ///
    /// # Errors
    /// [`StoreError::WrongType`] if `key` is not a stream.
    pub fn xgroup_destroy(&mut self, key: &[u8], group: &[u8]) -> Result<bool, StoreError> {
        let dropped;
        {
            let Some(s) = self.stream_mut(key, false)? else {
                return Ok(false);
            };
            dropped = s.group_destroy(group);
        }
        if dropped {
            self.bump_if_watched(key);
            self.reweigh_entry(key);
        }
        Ok(dropped)
    }

    /// `XGROUP SETID key group <id|$>`. `Ok(true)` when the group's
    /// position was set; `Ok(false)` when the key or the group is missing.
    ///
    /// # Errors
    /// [`StoreError::WrongType`] if `key` is not a stream.
    pub fn xgroup_setid(
        &mut self,
        key: &[u8],
        group: &[u8],
        mode: GroupCreateMode,
    ) -> Result<bool, StoreError> {
        let touched;
        {
            let Some(s) = self.stream_mut(key, false)? else {
                return Ok(false);
            };
            touched = s.group_setid(group, mode);
        }
        if touched {
            self.bump_if_watched(key);
        }
        Ok(touched)
    }

    /// `XGROUP CREATECONSUMER key group consumer`. `Ok(true)` when a new
    /// consumer was added; `Ok(false)` when it already existed or the key
    /// or the group is missing.
    ///
    /// # Errors
    /// [`StoreError::WrongType`] if `key` is not a stream.
    pub fn xgroup_create_consumer(
        &mut self,
        key: &[u8],
        group: &[u8],
        consumer: &[u8],
        now_ms: u64,
    ) -> Result<bool, StoreError> {
        let Some(s) = self.stream_mut(key, false)? else {
            return Ok(false);
        };
        Ok(s.group_create_consumer(group, consumer, now_ms))
    }

    /// `XGROUP CREATECONSUMER key group consumer TIME seen`: see
    /// [`StreamData::group_consumer_seen`]. `false` on a missing key too.
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// assert!(!s.xgroup_consumer_seen(b"missing", b"g", b"c", 1).unwrap());
    /// ```
    ///
    /// # Errors
    /// [`StoreError::WrongType`] if `key` is not a stream.
    pub fn xgroup_consumer_seen(
        &mut self,
        key: &[u8],
        group: &[u8],
        consumer: &[u8],
        seen_ms: u64,
    ) -> Result<bool, StoreError> {
        let Some(s) = self.stream_mut(key, false)? else {
            return Ok(false);
        };
        Ok(s.group_consumer_seen(group, consumer, seen_ms))
    }

    /// `XGROUP DELCONSUMER key group consumer`. Returns dropped PEL count.
    ///
    /// # Errors
    /// [`StoreError::WrongType`] if `key` is not a stream.
    pub fn xgroup_del_consumer(
        &mut self,
        key: &[u8],
        group: &[u8],
        consumer: &[u8],
    ) -> Result<u64, StoreError> {
        let Some(s) = self.stream_mut(key, false)? else {
            return Ok(0);
        };
        Ok(s.group_del_consumer(group, consumer))
    }

    /// `XREADGROUP GROUP g c [COUNT n] [NOACK] STREAMS key id`.
    ///
    /// # Errors
    /// [`StoreError::WrongType`] if `key` is not a stream;
    /// [`StoreError::NoSuchKey`] if the key or the group is missing.
    #[allow(clippy::too_many_arguments)]
    pub fn xreadgroup(
        &mut self,
        key: &[u8],
        group: &[u8],
        consumer: &[u8],
        last_seen: ReadGroupId,
        count: Option<usize>,
        ack: AckMode,
        now_ms: u64,
    ) -> Result<super::GroupBatch, StoreError> {
        let result;
        {
            let Some(s) = self.stream_mut(key, false)? else {
                return Err(StoreError::NoSuchKey);
            };
            result = s.readgroup(group, consumer, last_seen, count, ack, now_ms)?;
        }
        if !result.is_empty() {
            self.bump_if_watched(key);
        }
        Ok(result)
    }

    /// Non-destructive: would `XREADGROUP … STREAMS key >` yield new
    /// entries for `group` right now? True iff the stream's last id is
    /// past the group's last-delivered id. Used by the cross-shard BLOCK
    /// arbiter's readiness peek — never advances the group cursor. False
    /// for a missing key / group.
    ///
    /// # Errors
    /// [`StoreError::WrongType`] if `key` is not a stream.
    pub fn xreadgroup_has_new(&mut self, key: &[u8], group: &[u8]) -> Result<bool, StoreError> {
        Ok(self
            .stream_ref(key)?
            .and_then(|s| s.group(group).map(|g| s.last_id() > g.last_delivered_id()))
            .unwrap_or(false))
    }

    /// `XACK key group id [id ...]`. Returns count of PEL removals.
    ///
    /// # Errors
    /// [`StoreError::WrongType`] if `key` is not a stream.
    pub fn xack(&mut self, key: &[u8], group: &[u8], ids: &[StreamId]) -> Result<u64, StoreError> {
        let n;
        {
            let Some(s) = self.stream_mut(key, false)? else {
                return Ok(0);
            };
            n = s.ack(group, ids);
        }
        if n > 0 {
            self.bump_if_watched(key);
        }
        Ok(n)
    }

    /// `XPENDING key group` — summary form.
    ///
    /// # Errors
    /// [`StoreError::WrongType`] if `key` is not a stream.
    pub fn xpending_summary(
        &mut self,
        key: &[u8],
        group: &[u8],
    ) -> Result<Option<PendingSummary>, StoreError> {
        Ok(self.stream_ref(key)?.and_then(|s| s.pending_summary(group)))
    }

    /// `XPENDING key group [IDLE ms] start end count [consumer]` —
    /// extended form.
    ///
    /// # Errors
    /// [`StoreError::WrongType`] if `key` is not a stream.
    #[allow(clippy::too_many_arguments)]
    pub fn xpending_extended(
        &mut self,
        key: &[u8],
        group: &[u8],
        idle_min_ms: Option<u64>,
        start: StreamId,
        end: StreamId,
        count: usize,
        consumer_filter: Option<&[u8]>,
        now_ms: u64,
    ) -> Result<Option<PendingExtended>, StoreError> {
        Ok(self.stream_ref(key)?.and_then(|s| {
            s.pending_extended(group, idle_min_ms, start, end, count, consumer_filter, now_ms)
        }))
    }
}
