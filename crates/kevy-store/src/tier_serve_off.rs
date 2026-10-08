//! Funnel and peek passthroughs for builds without the tier backend.

use alloc::vec::Vec;

use crate::value::Value;
use crate::{Entry, Store, StoreError};
use kevy_bytes::SmallBytes;

impl Store {
    #[inline]
    pub(crate) fn tier_resolve(&mut self, _key: &[u8], _want: u8) -> Result<(), StoreError> {
        Ok(())
    }

    #[inline]
    pub(crate) fn thaw(&mut self, _key: &[u8], _tag: u8) -> Result<(), StoreError> {
        Ok(())
    }

    #[inline]
    pub(crate) fn tier_serve(
        &mut self,
        key: &[u8],
        _want: u8,
    ) -> Result<Option<&Entry>, StoreError> {
        Ok(self.live_entry(key))
    }

    #[inline]
    pub(crate) fn tier_peek_value(
        &self,
        _key: &[u8],
        _v: &Value,
    ) -> Result<Option<Value>, StoreError> {
        Ok(None)
    }

    /// No tier backend on this target — `f` runs with nothing to
    /// peek past.
    #[inline]
    pub fn peek_scope<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        f(self)
    }

    /// No tier backend on this target — the plain hot-row read.
    pub fn peek_hash_fields(
        &mut self,
        key: &[u8],
        fields: &[&[u8]],
    ) -> Result<Option<Vec<Option<Vec<u8>>>>, StoreError> {
        self.purge_hash_ttl(key);
        match self.live_entry(key) {
            None => Ok(None),
            Some(e) => match &e.value {
                Value::Hash(h) => {
                    Ok(Some(fields.iter().map(|f| h.get(*f).map(SmallBytes::to_vec)).collect()))
                }
                Value::SegHash(h) => {
                    Ok(Some(fields.iter().map(|f| h.get(f).map(SmallBytes::to_vec)).collect()))
                }
                Value::SmallHashInline(h) => {
                    Ok(Some(fields.iter().map(|f| h.get(f).map(<[u8]>::to_vec)).collect()))
                }
                Value::PackedRow(r) => {
                    Ok(Some(fields.iter().map(|f| r.get_named(f).map(<[u8]>::to_vec)).collect()))
                }
                _ => Err(StoreError::WrongType),
            },
        }
    }
}
