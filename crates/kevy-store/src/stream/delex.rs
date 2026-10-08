//! `XDELEX` / `XACKDEL` (Redis 8.2): deleting entries with a say over the
//! pending references consumer groups hold to them, as `XADD` / `XTRIM`'s
//! `KEEPREF | DELREF | ACKED` have over a trim.

#[cfg(not(feature = "std"))]
use crate::nostd_prelude::*;

use super::{StreamData, StreamId, TrimRefs};
use crate::StoreError;

/// A pending reference a deletion dropped: the group that held it, and
/// the entry.
///
/// ```
/// use kevy_store::*;
/// let mut s = Store::new();
/// let id = StreamId::new(1, 0);
/// s.xadd(b"s", XAddIdSpec::Explicit(id), vec![(b"f".to_vec(), b"v".to_vec())], MissingStream::Create, 0)?;
/// s.xgroup_create(b"s", b"g", GroupCreateMode::AtId(StreamId::MIN), MissingStream::Refuse)?;
/// s.xreadgroup(b"s", b"g", b"c", ReadGroupId::New, None, AckMode::Pending, 0)?;
/// let dropped: Vec<DroppedRef> = s.xdelex(b"s", &[id], TrimRefs::DelRef, |_| {})?;
/// assert_eq!(dropped, [(b"g".to_vec(), id)]);
/// # Ok::<(), kevy_store::StoreError>(())
/// ```
pub type DroppedRef = (Vec<u8>, StreamId);

impl StreamData {
    /// Delete `id` as `refs` says: `1` deleted, `-1` not in the stream,
    /// `2` kept because some group has not read or not acknowledged it
    /// (`ACKED`, asked before whether the stream holds the ID at all).
    /// `DELREF` drops every group's reference to the ID, even one the
    /// stream no longer holds.
    fn delete_as(&mut self, id: StreamId, refs: TrimRefs, dropped: &mut Vec<DroppedRef>) -> i64 {
        if refs == TrimRefs::DelRef {
            self.drop_refs(id, dropped);
        }
        if refs == TrimRefs::Acked && !self.acked_by_all(id) {
            return 2;
        }
        if !self.entries.contains_key(&id) {
            return -1;
        }
        self.del_ids(&[id]);
        1
    }

    fn drop_refs(&mut self, id: StreamId, dropped: &mut Vec<DroppedRef>) {
        for (name, g) in self.groups.iter_mut() {
            if g.drop_pending(&id).is_some() {
                dropped.push((name.to_vec(), id));
            }
        }
    }
}

impl crate::Store {
    /// `XDELEX key [KEEPREF | DELREF | ACKED] IDS n id…`: each ID's code,
    /// in order, handed to `f` — `1` deleted, `-1` not in the stream, `2`
    /// kept by `ACKED` — and the group references `DELREF` dropped. A
    /// missing key answers `-1` for each.
    ///
    /// ```
    /// use kevy_store::{MissingStream, Store, StreamId, TrimRefs, XAddIdSpec};
    /// let mut s = Store::new();
    /// let id = StreamId::new(1, 0);
    /// s.xadd(b"s", XAddIdSpec::Explicit(id), vec![(b"f".to_vec(), b"v".to_vec())], MissingStream::Create, 0)?;
    /// let mut codes = Vec::new();
    /// s.xdelex(b"s", &[id, id], TrimRefs::KeepRef, |c| codes.push(c))?;
    /// assert_eq!(codes, [1, -1]);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// [`StoreError::WrongType`] if `key` holds a value that is not a stream.
    pub fn xdelex(
        &mut self,
        key: &[u8],
        ids: &[StreamId],
        refs: TrimRefs,
        mut f: impl FnMut(i64),
    ) -> Result<Vec<DroppedRef>, StoreError> {
        let mut dropped = Vec::new();
        let mut deleted = false;
        {
            let Some(s) = self.stream_mut(key, false)? else {
                ids.iter().for_each(|_| f(-1));
                return Ok(dropped);
            };
            for id in ids {
                let code = s.delete_as(*id, refs, &mut dropped);
                deleted |= code == 1;
                f(code);
            }
        }
        self.stream_changed(key, deleted || !dropped.is_empty());
        Ok(dropped)
    }

    /// `XACKDEL key group [KEEPREF | DELREF | ACKED] IDS n id…`: each ID
    /// acknowledged in `group`, then deleted as `refs` says — `-1` when the
    /// group does not hold it pending, `1` acknowledged and deleted (or
    /// already gone), `2` acknowledged but kept by `ACKED`. The references
    /// dropped come back, the group's own acknowledgements first among
    /// them. A missing key or group answers `-1` for each.
    ///
    /// ```
    /// use kevy_store::*;
    /// let mut s = Store::new();
    /// let id = StreamId::new(1, 0);
    /// s.xadd(b"s", XAddIdSpec::Explicit(id), vec![(b"f".to_vec(), b"v".to_vec())], MissingStream::Create, 0)?;
    /// s.xgroup_create(b"s", b"g", GroupCreateMode::AtId(StreamId::MIN), MissingStream::Refuse)?;
    /// s.xreadgroup(b"s", b"g", b"c", ReadGroupId::New, None, AckMode::Pending, 0)?;
    /// let mut codes = Vec::new();
    /// let dropped = s.xackdel(b"s", b"g", &[id, id], TrimRefs::KeepRef, |c| codes.push(c))?;
    /// assert_eq!((codes, dropped), (vec![1, -1], vec![(b"g".to_vec(), id)]));
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// [`StoreError::WrongType`] if `key` holds a value that is not a stream.
    pub fn xackdel(
        &mut self,
        key: &[u8],
        group: &[u8],
        ids: &[StreamId],
        refs: TrimRefs,
        mut f: impl FnMut(i64),
    ) -> Result<Vec<DroppedRef>, StoreError> {
        let mut dropped = Vec::new();
        {
            let s = self.stream_mut(key, false)?.filter(|s| s.group(group).is_some());
            let Some(s) = s else {
                ids.iter().for_each(|_| f(-1));
                return Ok(dropped);
            };
            for id in ids {
                if s.ack(group, &[*id]) == 0 {
                    f(-1);
                    continue;
                }
                dropped.push((group.to_vec(), *id));
                // acknowledged, so an entry already gone counts as deleted
                f(s.delete_as(*id, refs, &mut dropped).max(1));
            }
        }
        self.stream_changed(key, !dropped.is_empty());
        Ok(dropped)
    }

    fn stream_changed(&mut self, key: &[u8], changed: bool) {
        if changed {
            self.bump_if_watched(key);
            self.reweigh_entry(key);
        }
    }
}
