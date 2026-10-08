//! Read-modify-write string ops: `APPEND` / `GETSET` / `GETDEL`
//! (INCRBYFLOAT is in `float_incr.rs`). Each handles every string
//! encoding — `Value::Str`, `Value::Int` and `Value::ArcBulk` — since a
//! string is a string to the client whichever encoding holds it.

#[cfg(not(feature = "std"))]
use crate::nostd_prelude::*;
use crate::string_set::pick_value_for_set_owned;
use crate::util::{format_i64_into, itoa_i64_stack};
use crate::value::{SmallBytes, Value};
use crate::{Entry, Store, StoreError};

impl Store {
    /// Append to a string, creating it if absent, and return the new
    /// length. An integer-encoded value is formatted back to bytes first —
    /// APPEND leaves nothing integer-encoded.
    ///
    /// # Errors
    ///
    /// [`StoreError::WrongType`] if `key` holds a value that is not a string,
    /// and [`StoreError::TooLarge`] if the string would pass
    /// [`crate::STRING_MAX_BYTES`]; nothing is written then.
    pub fn append(&mut self, key: &[u8], data: &[u8]) -> Result<usize, StoreError> {
        self.append_ready(key, data.len())?;
        let outcome = match self.live_entry_mut(key) {
            Some(e) => match (e.value.weight(), &mut e.value) {
                (before, Value::Str(v)) => {
                    // SmallBytes is immutable; pop out, grow via Vec, re-wrap.
                    let mut owned = core::mem::take(v).into_vec();
                    owned.extend_from_slice(data);
                    let new_len = owned.len();
                    *v = SmallBytes::from_vec(owned);
                    AppendOutcome::Reweigh(new_len, before)
                }
                // Int — materialise digits, append, re-pick the
                // encoding (canonical results go straight back to Int).
                (before, Value::Int(n)) => {
                    let mut buf = itoa_i64_stack();
                    let mut owned = format_i64_into(*n, &mut buf).to_vec();
                    owned.extend_from_slice(data);
                    let new_len = owned.len();
                    e.value = pick_value_for_set_owned(owned);
                    AppendOutcome::Reweigh(new_len, before)
                }
                // APPEND on Arc-backed bulk → materialise to a fresh
                // Vec (no other reader has refs to the old Arc post-replace),
                // append, then pick the new encoding via SET routing rules.
                (before, Value::ArcBulk(a)) => {
                    let mut owned: Vec<u8> = a.as_ref().to_vec();
                    owned.extend_from_slice(data);
                    let new_len = owned.len();
                    e.value = pick_value_for_set_owned(owned);
                    AppendOutcome::Reweigh(new_len, before)
                }
                _ => return Err(StoreError::WrongType),
            },
            None => AppendOutcome::Insert,
        };
        match outcome {
            AppendOutcome::Reweigh(new_len, before) => {
                self.reweigh_scalar(key, before);
                Ok(new_len)
            }
            AppendOutcome::Insert => {
                self.insert_entry(
                    SmallBytes::from_slice(key),
                    Entry::new(Value::Str(SmallBytes::from_slice(data)), None),
                );
                Ok(data.len())
            }
        }
    }
    /// Page a cold string in, and check that `add` more bytes keep it
    /// within [`crate::STRING_MAX_BYTES`] (an integer-encoded value is at
    /// most 20).
    fn append_ready(&mut self, key: &[u8], add: usize) -> Result<(), StoreError> {
        self.tier_resolve(key, crate::value::COLD_TAG_STRING)?;
        let held = match self.live_entry(key).map(|e| &e.value) {
            Some(Value::Str(v)) => v.len(),
            Some(Value::ArcBulk(a)) => a.len(),
            _ => 0,
        };
        if held + add > crate::STRING_MAX_BYTES { Err(StoreError::TooLarge) } else { Ok(()) }
    }

    /// `GETSET` — set to `val`, return the previous string (WRONGTYPE if the old
    /// value isn't a string). Clears any TTL, like SET.
    ///
    /// # Errors
    ///
    /// [`StoreError::WrongType`] if `key` holds a value that is not a string;
    /// nothing is written then.
    pub fn getset(&mut self, key: &[u8], val: Vec<u8>) -> Result<Option<Vec<u8>>, StoreError> {
        self.tier_resolve(key, crate::value::COLD_TAG_STRING)?;
        let old = match self.live_entry(key) {
            Some(e) => match &e.value {
                Value::Str(v) => Some(v.to_vec()),
                Value::Int(n) => {
                    let mut buf = itoa_i64_stack();
                    Some(format_i64_into(*n, &mut buf).to_vec())
                }
                Value::ArcBulk(a) => Some(a.as_ref().to_vec()),
                _ => return Err(StoreError::WrongType),
            },
            None => None,
        };
        // Route through the SET encoding rules so a canonical-int new
        // value takes the Int fast path, same as a plain SET would.
        self.insert_entry(
            SmallBytes::from_slice(key),
            Entry::new(pick_value_for_set_owned(val), None),
        );
        Ok(old)
    }

    /// `GETDEL` — get then delete (WRONGTYPE if non-string).
    ///
    /// # Errors
    ///
    /// [`StoreError::WrongType`] if `key` holds a value that is not a string;
    /// the key is kept then.
    pub fn getdel(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.tier_resolve(key, crate::value::COLD_TAG_STRING)?;
        match self.live_entry(key) {
            None => return Ok(None),
            Some(e) => match &e.value {
                Value::Str(_) | Value::Int(_) | Value::ArcBulk(_) => {}
                _ => return Err(StoreError::WrongType),
            },
        }
        match self.remove_entry(key) {
            Some(Entry { value: Value::Str(v), .. }) => Ok(Some(v.into_vec())),
            Some(Entry { value: Value::Int(n), .. }) => {
                let mut buf = itoa_i64_stack();
                Ok(Some(format_i64_into(n, &mut buf).to_vec()))
            }
            Some(Entry { value: Value::ArcBulk(a), .. }) => Ok(Some(a.as_ref().to_vec())),
            _ => Ok(None),
        }
    }
}

enum AppendOutcome {
    /// The new length, and what the value weighed before the append.
    Reweigh(usize, u64),
    Insert,
}
