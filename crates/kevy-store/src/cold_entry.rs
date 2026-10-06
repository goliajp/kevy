//! How a list, set, sorted set, stream or array command reaches a value
//! that may be cold. A read finds its entry with one probe, and only a
//! cold stub takes the slow path that reads the record back (served, or
//! promoted on its second access). A write first brings a cold value of
//! its type back in place, so the code behind it only ever sees hot
//! values; while no value is cold that is one branch. A cold value of
//! another type is WRONGTYPE without a disk read, as a hot one is.

use crate::value::Value;
use crate::{Entry, Store, StoreError};

impl Store {
    /// The live entry for a read of a `tag` value.
    #[inline]
    pub(crate) fn read_entry(&mut self, key: &[u8], tag: u8) -> Result<Option<&Entry>, StoreError> {
        let Some(slot) = self.live_slot(key) else { return Ok(None) };
        if self.slot_is_cold(slot) {
            return self.read_cold(key, tag);
        }
        Ok(self.map.slot(slot).map(|(_, e)| e))
    }

    /// [`Self::read_entry`] for a read that takes any of `tags` (SORT,
    /// the set algebra over sets and sorted sets).
    #[inline]
    pub(crate) fn read_entry_of(
        &mut self,
        key: &[u8],
        tags: &[u8],
    ) -> Result<Option<&Entry>, StoreError> {
        let Some(slot) = self.live_slot(key) else { return Ok(None) };
        let tag = match self.map.slot(slot).map(|(_, e)| &e.value) {
            Some(Value::Cold(c)) => c.type_tag,
            _ => return Ok(self.map.slot(slot).map(|(_, e)| e)),
        };
        if !tags.contains(&tag) {
            return Err(StoreError::WrongType);
        }
        self.read_cold(key, tag)
    }

    #[inline]
    fn slot_is_cold(&self, slot: usize) -> bool {
        matches!(self.map.slot(slot), Some((_, Entry { value: Value::Cold(_), .. })))
    }

    #[cold]
    #[inline(never)]
    fn read_cold(&mut self, key: &[u8], tag: u8) -> Result<Option<&Entry>, StoreError> {
        self.tier_serve(key, tag)
    }
}
