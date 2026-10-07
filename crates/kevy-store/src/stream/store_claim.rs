//! `Store::xclaim` and `Store::xautoclaim`: pending entries change owner.

#[cfg(not(feature = "std"))]
use crate::nostd_prelude::*;

use super::{ClaimMode, EntryBatch, StreamId, XClaimOpts};
use crate::{Store, StoreError};

impl Store {
    /// `XCLAIM key group consumer min-idle-ms id [id ...] [...]`.
    /// Returns the (id, field-value) pairs successfully claimed —
    /// dispatcher trims to ID-only when `JUSTID` is set.
    ///
    /// # Errors
    /// [`StoreError::WrongType`] if `key` is not a stream;
    /// [`StoreError::NoSuchKey`] if the key or the group is missing.
    pub fn xclaim(
        &mut self,
        key: &[u8],
        group: &[u8],
        new_owner: &[u8],
        ids: &[StreamId],
        opts: &XClaimOpts,
        now_ms: u64,
    ) -> Result<EntryBatch, StoreError> {
        let claimed;
        let payloads;
        {
            let Some(s) = self.stream_mut(key, false)? else {
                return Err(StoreError::NoSuchKey);
            };
            claimed = s.claim(group, new_owner, ids, opts, now_ms)?;
            payloads = s.payloads_for(&claimed);
        }
        if !claimed.is_empty() {
            self.bump_if_watched(key);
        }
        Ok(payloads)
    }

    /// `XAUTOCLAIM key group consumer min-idle-ms start [COUNT n]
    /// [JUSTID]`. Returns the cursor + claimed payloads + deleted IDs.
    ///
    /// # Errors
    /// [`StoreError::WrongType`] if `key` is not a stream;
    /// [`StoreError::NoSuchKey`] if the key or the group is missing.
    #[allow(clippy::too_many_arguments)]
    pub fn xautoclaim(
        &mut self,
        key: &[u8],
        group: &[u8],
        new_owner: &[u8],
        min_idle_ms: u64,
        start: StreamId,
        count: usize,
        mode: ClaimMode,
        now_ms: u64,
    ) -> Result<(StreamId, EntryBatch, Vec<StreamId>), StoreError> {
        let payloads;
        let next_cursor;
        let deleted_ids;
        {
            let Some(s) = self.stream_mut(key, false)? else {
                return Err(StoreError::NoSuchKey);
            };
            let r = s.autoclaim(group, new_owner, min_idle_ms, start, count, mode, now_ms)?;
            payloads = s.payloads_for(&r.claimed_ids);
            next_cursor = r.next_cursor;
            deleted_ids = r.deleted_ids;
        }
        if !payloads.is_empty() {
            self.bump_if_watched(key);
        }
        Ok((next_cursor, payloads, deleted_ids))
    }
}
