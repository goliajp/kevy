//! `XNACK` (Redis 8.8): pending entries handed back to their group
//! unacknowledged. A released entry stays pending but belongs to no
//! consumer; a claim takes it whatever its minimum idle time.

#[cfg(not(feature = "std"))]
use crate::nostd_prelude::*;

use super::{PelEntry, RELEASED_DELIVERY, StreamId};
use crate::StoreError;
use crate::value::SmallBytes;

/// What `XNACK` does to a released entry's delivery count.
///
/// ```
/// assert_ne!(kevy_store::NackMode::Silent, kevy_store::NackMode::Fatal);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum NackMode {
    /// The delivery did not count: one fewer, down to 0.
    ///
    /// ```
    /// use kevy_store::*;
    /// let mut s = Store::new();
    /// let id = StreamId::new(1, 0);
    /// s.xadd(b"s", XAddIdSpec::Explicit(id), vec![(b"f".to_vec(), b"v".to_vec())], MissingStream::Create, 0)?;
    /// s.xgroup_create(b"s", b"g", GroupCreateMode::AtId(StreamId::MIN), MissingStream::Refuse)?;
    /// s.xreadgroup(b"s", b"g", b"c", ReadGroupId::New, None, AckMode::Pending, 0)?;
    /// let count = |s: &Store| s.stream_group_peek(b"s", b"g").unwrap().pending_entry(id).unwrap().delivery_count;
    /// assert_eq!(count(&s), 1);
    /// s.xnack(b"s", b"g", &[id], NackMode::Silent, None, NackUnpending::Skip)?;
    /// assert_eq!(count(&s), 0);
    /// s.xnack(b"s", b"g", &[id], NackMode::Silent, None, NackUnpending::Skip)?;
    /// assert_eq!(count(&s), 0, "not below 0");
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    Silent,
    /// The delivery failed: the count stays.
    ///
    /// ```
    /// use kevy_store::*;
    /// let mut s = Store::new();
    /// let id = StreamId::new(1, 0);
    /// s.xadd(b"s", XAddIdSpec::Explicit(id), vec![(b"f".to_vec(), b"v".to_vec())], MissingStream::Create, 0)?;
    /// s.xgroup_create(b"s", b"g", GroupCreateMode::AtId(StreamId::MIN), MissingStream::Refuse)?;
    /// s.xreadgroup(b"s", b"g", b"c", ReadGroupId::New, None, AckMode::Pending, 0)?;
    /// let count = |s: &Store| s.stream_group_peek(b"s", b"g").unwrap().pending_entry(id).unwrap().delivery_count;
    /// s.xnack(b"s", b"g", &[id], NackMode::Fail, None, NackUnpending::Skip)?;
    /// assert_eq!(count(&s), 1);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    Fail,
    /// The entry must not be tried again: the count goes to `i64::MAX`.
    ///
    /// ```
    /// use kevy_store::*;
    /// let mut s = Store::new();
    /// let id = StreamId::new(1, 0);
    /// s.xadd(b"s", XAddIdSpec::Explicit(id), vec![(b"f".to_vec(), b"v".to_vec())], MissingStream::Create, 0)?;
    /// s.xgroup_create(b"s", b"g", GroupCreateMode::AtId(StreamId::MIN), MissingStream::Refuse)?;
    /// s.xreadgroup(b"s", b"g", b"c", ReadGroupId::New, None, AckMode::Pending, 0)?;
    /// let count = |s: &Store| s.stream_group_peek(b"s", b"g").unwrap().pending_entry(id).unwrap().delivery_count;
    /// s.xnack(b"s", b"g", &[id], NackMode::Fatal, None, NackUnpending::Skip)?;
    /// assert_eq!(count(&s), i64::MAX as u64);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    Fatal,
}

/// What `XNACK` does with an ID the group does not hold pending.
///
/// ```
/// assert_ne!(kevy_store::NackUnpending::Skip, kevy_store::NackUnpending::Release);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum NackUnpending {
    /// Leave it: only pending IDs are released.
    ///
    /// ```
    /// use kevy_store::*;
    /// let mut s = Store::new();
    /// let id = StreamId::new(1, 0);
    /// s.xadd(b"s", XAddIdSpec::Explicit(id), vec![(b"f".to_vec(), b"v".to_vec())], MissingStream::Create, 0)?;
    /// s.xgroup_create(b"s", b"g", GroupCreateMode::AtId(StreamId::MIN), MissingStream::Refuse)?;
    /// assert_eq!(s.xnack(b"s", b"g", &[id], NackMode::Fail, None, NackUnpending::Skip)?, Some(0));
    /// assert!(s.stream_group_peek(b"s", b"g").unwrap().pending_entry(id).is_none());
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    Skip,
    /// `FORCE`: an ID the stream holds is made a released entry, its
    /// delivery count starting at 0.
    ///
    /// ```
    /// use kevy_store::*;
    /// let mut s = Store::new();
    /// let id = StreamId::new(1, 0);
    /// s.xadd(b"s", XAddIdSpec::Explicit(id), vec![(b"f".to_vec(), b"v".to_vec())], MissingStream::Create, 0)?;
    /// s.xgroup_create(b"s", b"g", GroupCreateMode::AtId(StreamId::MIN), MissingStream::Refuse)?;
    /// let count = |s: &Store| s.stream_group_peek(b"s", b"g").unwrap().pending_entry(id).unwrap().delivery_count;
    /// assert_eq!(s.xnack(b"s", b"g", &[id], NackMode::Fail, None, NackUnpending::Release)?, Some(1));
    /// assert_eq!(count(&s), 0);
    /// // an ID the stream does not hold is not made pending
    /// assert_eq!(s.xnack(b"s", b"g", &[StreamId::new(9, 0)], NackMode::Fail, None, NackUnpending::Release)?, Some(0));
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    Release,
}

impl NackMode {
    fn count_after(self, count: u64) -> u64 {
        match self {
            NackMode::Silent => count.saturating_sub(1),
            NackMode::Fail => count,
            NackMode::Fatal => i64::MAX.unsigned_abs(),
        }
    }
}

impl crate::Store {
    /// `XNACK key group SILENT|FAIL|FATAL IDS n id… [RETRYCOUNT n]
    /// [FORCE]`: each pending ID released to the group, its delivery count
    /// moved as `mode` says or set to `retry`; an ID the group does not
    /// hold pending is handled as `unpending` says. How many IDs were released, or
    /// `None` when the key or the group is missing.
    ///
    /// ```
    /// use kevy_store::*;
    /// let mut s = Store::new();
    /// let id = StreamId::new(1, 0);
    /// s.xadd(b"s", XAddIdSpec::Explicit(id), vec![(b"f".to_vec(), b"v".to_vec())], MissingStream::Create, 0)?;
    /// s.xgroup_create(b"s", b"g", GroupCreateMode::AtId(StreamId::MIN), MissingStream::Refuse)?;
    /// assert_eq!(s.xnack(b"s", b"g", &[id], NackMode::Fail, None, NackUnpending::Skip)?, Some(0), "not pending");
    /// assert_eq!(s.xnack(b"s", b"g", &[id], NackMode::Fail, Some(4), NackUnpending::Release)?, Some(1));
    /// assert_eq!(s.stream_group_peek(b"s", b"g").unwrap().pending_entry(id).unwrap().delivery_count, 4);
    /// assert_eq!(s.xnack(b"s", b"nope", &[id], NackMode::Fail, None, NackUnpending::Skip)?, None);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// [`StoreError::WrongType`] if `key` holds a value that is not a stream.
    pub fn xnack(
        &mut self,
        key: &[u8],
        group: &[u8],
        ids: &[StreamId],
        mode: NackMode,
        retry: Option<u64>,
        unpending: NackUnpending,
    ) -> Result<Option<u64>, StoreError> {
        let mut released = 0u64;
        {
            let Some(s) = self.stream_mut(key, false)? else { return Ok(None) };
            let held = |id: &StreamId| s.entries.contains_key(id);
            let present: Vec<bool> = ids.iter().map(held).collect();
            let Some(g) = s.groups.get_mut(group) else { return Ok(None) };
            for (id, present) in ids.iter().zip(present) {
                let count = match g.pel.get(id) {
                    Some(p) => {
                        let p = p.clone();
                        g.disown(&p);
                        p.delivery_count
                    }
                    None if unpending == NackUnpending::Release && present => 0,
                    None => continue,
                };
                let row = PelEntry {
                    consumer: SmallBytes::new(),
                    delivery_time_ms: RELEASED_DELIVERY,
                    delivery_count: retry.unwrap_or_else(|| mode.count_after(count)),
                };
                g.pel.insert(*id, row);
                released += 1;
            }
        }
        if released > 0 {
            self.bump_if_watched(key);
            self.reweigh_entry(key);
        }
        Ok(Some(released))
    }
}

#[cfg(test)]
mod tests {
    use crate::*;

    /// A released entry has no owner, not even the consumer named by the
    /// empty string: acknowledging, claiming or dropping one leaves that
    /// consumer's count alone.
    #[test]
    fn a_released_entry_counts_toward_no_consumer() {
        let mut s = Store::new();
        let id = StreamId::new;
        for ms in 1..=5 {
            let f = vec![(b"f".to_vec(), b"v".to_vec())];
            s.xadd(b"s", XAddIdSpec::Explicit(id(ms, 0)), f, MissingStream::Create, 0).unwrap();
        }
        s.xgroup_create(b"s", b"g", GroupCreateMode::AtId(StreamId::MIN), MissingStream::Refuse)
            .unwrap();
        s.xreadgroup(b"s", b"g", b"c", ReadGroupId::New, Some(4), AckMode::Pending, 10).unwrap();
        s.xreadgroup(b"s", b"g", b"", ReadGroupId::New, None, AckMode::Pending, 10).unwrap();
        let ids = [id(1, 0), id(2, 0), id(3, 0), id(4, 0)];
        assert_eq!(
            s.xnack(b"s", b"g", &ids, NackMode::Silent, None, NackUnpending::Skip).unwrap(),
            Some(4)
        );
        let counts = |s: &Store| {
            let g = s.stream_group_peek(b"s", b"g").unwrap();
            (g.consumer(b"").unwrap().pending_count(), g.consumer(b"c").unwrap().pending_count())
        };
        assert_eq!(counts(&s), (1, 0));
        s.xack(b"s", b"g", &[id(1, 0)]).unwrap();
        s.xdelex(b"s", &[id(2, 0)], TrimRefs::DelRef, |_| {}).unwrap();
        s.xtrim_refs(b"s", TrimTo::MinId(id(4, 0)), TrimMode::Exact, TrimRefs::DelRef).unwrap();
        assert_eq!(s.stream_group_peek(b"s", b"g").unwrap().pending_count(), 2);
        assert_eq!(counts(&s), (1, 0), "acknowledged and dropped released entries");
        s.xclaim(b"s", b"g", b"c", &[id(4, 0)], &XClaimOpts::default(), 20).unwrap();
        assert_eq!(counts(&s), (1, 1), "a claim moves a released entry to its claimer only");
    }
}
