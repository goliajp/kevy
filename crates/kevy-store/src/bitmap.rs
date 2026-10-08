//! Bit and byte-range ops on string-typed values — `SETBIT` / `GETBIT` /
//! `BITCOUNT` / `BITPOS` / `GETRANGE` / `SETRANGE`, and the [`BitOp`]
//! operator behind `BITOP`. Redis treats strings as byte arrays addressed
//! at the bit level; this module exposes those reads / writes against the
//! existing string value encodings (`Value::Str` / `Value::ArcBulk` /
//! `Value::Int`).

#[cfg(not(feature = "std"))]
use crate::nostd_prelude::*;
use crate::util::range_bounds;
use alloc::borrow::Cow;
use alloc::sync::Arc;
use core::num::NonZeroU64;

use crate::value::{SmallBytes, Value};
use crate::{Entry, STRING_MAX_BYTES, Store, StoreError};

impl Store {
    /// `GETBIT key offset` — read the bit at `offset` (MSB-first
    /// within each byte, matching Redis). Returns `0` for missing
    /// key or offset past the end. Errors on wrong type.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `key` is not a string.
    pub fn getbit(&mut self, key: &[u8], offset: u64) -> Result<u8, StoreError> {
        let bytes = match self.get(key)? {
            Some(cow) => cow,
            None => return Ok(0),
        };
        let byte_idx = (offset / 8) as usize;
        let bit_idx = 7 - (offset % 8) as u8;
        if byte_idx >= bytes.len() {
            return Ok(0);
        }
        Ok((bytes[byte_idx] >> bit_idx) & 1)
    }

    /// `SETBIT key offset value` — set the bit at `offset` to `value`
    /// (0 or 1). Extends the underlying string with zero-padding if
    /// `offset / 8 >= current_len`. Returns the PREVIOUS bit value.
    /// Errors on wrong type or `value > 1`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::OutOfRange`] when `value` is above 1 or
    /// `offset` is past the bits a string may hold
    /// ([`crate::STRING_MAX_BYTES`] × 8), and [`StoreError::WrongType`]
    /// when `key` is not a string.
    pub fn setbit(&mut self, key: &[u8], offset: u64, value: u8) -> Result<u8, StoreError> {
        if value > 1 || offset >= STRING_MAX_BYTES as u64 * 8 {
            return Err(StoreError::OutOfRange);
        }
        let byte_idx = (offset / 8) as usize;
        let bit_idx = 7 - (offset % 8) as u8;

        let flip = |b: &mut u8| {
            let prev = (*b >> bit_idx) & 1;
            if value == 1 {
                *b |= 1 << bit_idx;
            } else {
                *b &= !(1u8 << bit_idx);
            }
            prev
        };
        if let Some(bytes) = self.bytes_in_place(key, byte_idx + 1) {
            return Ok(flip(&mut bytes[byte_idx]));
        }
        // past the end, or not a bulk value only this key holds: copy,
        // grow, write back
        let mut owned: Vec<u8> = match self.get(key)? {
            Some(Cow::Borrowed(b)) => b.to_vec(),
            Some(Cow::Owned(v)) => v,
            None => Vec::new(),
        };
        if byte_idx >= owned.len() {
            owned.resize(byte_idx + 1, 0);
        }
        let prev = flip(&mut owned[byte_idx]);
        self.set_bytes_keep_ttl(key, owned);
        Ok(prev)
    }

    /// The string at `key` writable in place, when it is a bulk value
    /// nothing else holds (no snapshot, no reply still being sent) and at
    /// least `len` bytes long: a write inside it then copies nothing.
    /// `None` sends the caller to the copying path, which also answers a
    /// missing or wrong-typed key.
    pub(crate) fn bytes_in_place(&mut self, key: &[u8], len: usize) -> Option<&mut [u8]> {
        match &mut self.live_entry_mut(key)?.value {
            Value::ArcBulk(a) if a.len() >= len => Arc::get_mut(a).map(|b| &mut b[..]),
            _ => None,
        }
    }

    /// Store `owned` as `key`'s string, in the byte-array encoding (never
    /// int), keeping any TTL the key had.
    pub(crate) fn set_bytes_keep_ttl(&mut self, key: &[u8], owned: Vec<u8>) {
        let new_val = if owned.is_empty() {
            Value::Str(SmallBytes::from_slice(&[]))
        } else {
            Value::ArcBulk(Arc::new(owned.into_boxed_slice()))
        };
        // Entry stores `expire_at_ns: Option<NonZeroU64>` (absolute ns).
        let ttl_ns = self.live_entry(key).and_then(|e| e.expire_at_ns.map(NonZeroU64::get));
        self.insert_entry(SmallBytes::from_slice(key), Entry::new(new_val, ttl_ns));
    }

    /// `BITCOUNT key [start end]` — count set bits over a byte range
    /// (inclusive, negative from the end). `None` = the whole string.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `key` is not a string.
    pub fn bitcount(&mut self, key: &[u8], range: Option<(i64, i64)>) -> Result<u64, StoreError> {
        self.bitcount_in(key, range.map(|(s, e)| (s, e, BitUnit::Byte)))
    }

    /// `BITCOUNT key [start end [BYTE | BIT]]`: the set bits in the range,
    /// counted in bytes or in bits as Redis counts them.
    ///
    /// ```
    /// use kevy_store::{BitUnit, SetCondition, Store};
    /// let mut s = Store::new();
    /// s.set(b"k", b"foobar".to_vec(), None, SetCondition::Always);
    /// assert_eq!(s.bitcount_in(b"k", Some((1, 1, BitUnit::Byte))).unwrap(), 6);
    /// assert_eq!(s.bitcount_in(b"k", Some((5, 30, BitUnit::Bit))).unwrap(), 17);
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `key` is not a string.
    pub fn bitcount_in(
        &mut self,
        key: &[u8],
        range: Option<(i64, i64, BitUnit)>,
    ) -> Result<u64, StoreError> {
        let Some(bytes) = self.get(key)? else { return Ok(0) };
        // two negatives the wrong way round count nothing, before either
        // is read against the length (BITPOS has no such rule)
        if range.is_some_and(|(s, e, _)| s < 0 && e < 0 && s > e) {
            return Ok(0);
        }
        let bits = bytes.len() as i64 * 8;
        let Some((from, to)) = bit_span(bits, range) else { return Ok(0) };
        let (first, last) = ((from / 8) as usize, (to / 8) as usize);
        Ok((first..=last)
            .map(|i| u64::from((bytes[i] & span_mask(i, from, to)).count_ones()))
            .sum())
    }

    /// `BITPOS key bit [start [end]]` over a byte range — see
    /// [`Self::bitpos_in`].
    ///
    /// # Errors
    ///
    /// The same as [`Self::bitpos_in`].
    pub fn bitpos(
        &mut self,
        key: &[u8],
        bit: u8,
        range: Option<(i64, i64)>,
    ) -> Result<Option<u64>, StoreError> {
        let (start, end) = range.map_or((None, None), |(s, e)| (Some(s), Some(e)));
        self.bitpos_in(key, bit, start, end, BitUnit::Byte)
    }

    /// `BITPOS key bit [start [end [BYTE | BIT]]]`: the first bit equal to
    /// `bit` (0 or 1) in the range, MSB first; `None` is Redis's `-1`.
    /// Looking for a 0 with no end given, a string of ones answers the bit
    /// just past it, since the string reads as zero-padded beyond its end.
    ///
    /// ```
    /// use kevy_store::{BitUnit, SetCondition, Store};
    /// let mut s = Store::new();
    /// s.set(b"k", b"\xff\xf0\x00".to_vec(), None, SetCondition::Always);
    /// assert_eq!(s.bitpos_in(b"k", 1, Some(7), Some(15), BitUnit::Bit).unwrap(), Some(7));
    /// assert_eq!(s.bitpos_in(b"k", 0, Some(0), Some(3), BitUnit::Bit).unwrap(), None);
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::OutOfRange`] when `bit` is above 1, and
    /// [`StoreError::WrongType`] when `key` is not a string.
    pub fn bitpos_in(
        &mut self,
        key: &[u8],
        bit: u8,
        start: Option<i64>,
        end: Option<i64>,
        unit: BitUnit,
    ) -> Result<Option<u64>, StoreError> {
        if bit > 1 {
            return Err(StoreError::OutOfRange);
        }
        let Some(bytes) = self.get(key)? else {
            return Ok((bit == 0).then_some(0));
        };
        let bits = bytes.len() as i64 * 8;
        let range = (start.unwrap_or(0), end.unwrap_or(-1), unit);
        let Some((from, to)) = bit_span(bits, Some(range)) else { return Ok(None) };
        for i in (from / 8) as usize..=(to / 8) as usize {
            let b = if bit == 1 { bytes[i] } else { !bytes[i] } & span_mask(i, from, to);
            if b != 0 {
                return Ok(Some(i as u64 * 8 + u64::from(b.leading_zeros())));
            }
        }
        Ok((bit == 0 && end.is_none()).then_some(to as u64 + 1))
    }

    /// `GETRANGE key start end` — substring with Redis-style
    /// negative indexing; `[start, end]` inclusive. Returns empty
    /// `Vec` when key absent or range out of bounds.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `key` is not a string.
    pub fn getrange(&mut self, key: &[u8], start: i64, end: i64) -> Result<Vec<u8>, StoreError> {
        Ok(self.getrange_borrowed(key, start, end)?.into_owned())
    }

    /// [`Self::getrange`] borrowed from the stored value where it can be
    /// (an integer-encoded value is printed first, so its range is owned).
    ///
    /// The bounds go through `range_bounds`, as Redis's do: a negative
    /// start floors at zero, only the end is capped at the last index,
    /// and a start past the last index makes the range empty.
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// s.set_slice(b"k", b"hello", None, kevy_store::SetCondition::Always);
    /// assert_eq!(&*s.getrange_borrowed(b"k", 1, 3)?, b"ell");
    /// assert_eq!(&*s.getrange_borrowed(b"k", 99, 200)?, b"");
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `key` is not a string.
    pub fn getrange_borrowed(
        &mut self,
        key: &[u8],
        start: i64,
        end: i64,
    ) -> Result<Cow<'_, [u8]>, StoreError> {
        let Some(bytes) = self.get(key)? else { return Ok(Cow::Borrowed(&[])) };
        let Some((s, e)) = range_bounds(start, end, bytes.len()) else {
            return Ok(Cow::Borrowed(&[]));
        };
        Ok(match bytes {
            Cow::Borrowed(b) => Cow::Borrowed(&b[s..=e]),
            Cow::Owned(mut v) => {
                v.truncate(e + 1);
                v.drain(..s);
                Cow::Owned(v)
            }
        })
    }

    /// `SETRANGE key offset value` — overwrite bytes at `offset`
    /// with `value`. Extends the string with zero padding if
    /// `offset > len`. Returns the new total length. Preserves
    /// any existing TTL. An empty `value` writes nothing, not even a
    /// missing key, and returns the current length.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::TooLarge`] when the string would pass
    /// [`crate::STRING_MAX_BYTES`], and [`StoreError::WrongType`] when
    /// `key` is not a string.
    pub fn setrange(&mut self, key: &[u8], offset: u64, value: &[u8]) -> Result<usize, StoreError> {
        // nothing to write: no key is made and the string keeps its length
        if value.is_empty() {
            return self.strlen(key);
        }
        if offset.saturating_add(value.len() as u64) > STRING_MAX_BYTES as u64 {
            return Err(StoreError::TooLarge);
        }
        let offset = offset as usize;
        if let Some(bytes) = self.bytes_in_place(key, offset + value.len()) {
            bytes[offset..offset + value.len()].copy_from_slice(value);
            return Ok(bytes.len());
        }
        let mut owned: Vec<u8> = match self.get(key)? {
            Some(Cow::Borrowed(b)) => b.to_vec(),
            Some(Cow::Owned(v)) => v,
            None => Vec::new(),
        };
        let needed = offset + value.len();
        if needed > owned.len() {
            owned.resize(needed, 0);
        }
        owned[offset..offset + value.len()].copy_from_slice(value);
        let new_len = owned.len();
        let new_val = if owned.is_empty() {
            Value::Str(SmallBytes::from_slice(&[]))
        } else {
            Value::ArcBulk(Arc::new(owned.into_boxed_slice()))
        };
        let ttl_ns = self.live_entry(key).and_then(|e| e.expire_at_ns.map(NonZeroU64::get));
        self.insert_entry(SmallBytes::from_slice(key), Entry::new(new_val, ttl_ns));
        Ok(new_len)
    }
}

/// The unit of a `BITCOUNT` / `BITPOS` range.
///
/// ```
/// use kevy_store::BitUnit;
/// assert_ne!(BitUnit::Byte, BitUnit::Bit);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BitUnit {
    /// Offsets count bytes, as Redis's default.
    ///
    /// ```
    /// use kevy_store::{BitUnit, SetCondition, Store};
    /// let mut s = Store::new();
    /// s.set(b"k", b"foobar".to_vec(), None, SetCondition::Always);
    /// // byte 0 is `f`, 0b0110_0110
    /// assert_eq!(s.bitcount_in(b"k", Some((0, 0, BitUnit::Byte))).unwrap(), 4);
    /// assert_eq!(s.bitcount_in(b"k", Some((-1, -1, BitUnit::Byte))).unwrap(), 4, "`r` is 0b0111_0010");
    /// ```
    Byte,
    /// Offsets count bits, MSB first.
    ///
    /// ```
    /// use kevy_store::{BitUnit, SetCondition, Store};
    /// let mut s = Store::new();
    /// s.set(b"k", b"foobar".to_vec(), None, SetCondition::Always);
    /// // `f` is 0b0110_0110: bit 0 is clear, bits 1 and 2 are set
    /// assert_eq!(s.bitcount_in(b"k", Some((0, 0, BitUnit::Bit))).unwrap(), 0);
    /// assert_eq!(s.bitcount_in(b"k", Some((1, 2, BitUnit::Bit))).unwrap(), 2);
    /// ```
    Bit,
}

/// The inclusive bit range `[start, end]` of a string `bits` long, read
/// as Redis reads it: negative from the end, floored at 0, the end capped
/// at the last bit. `None` (no range) is the whole string; an empty
/// result is `None`.
fn bit_span(bits: i64, range: Option<(i64, i64, BitUnit)>) -> Option<(i64, i64)> {
    let Some((start, end, unit)) = range else {
        return (bits > 0).then_some((0, bits - 1));
    };
    let len = if unit == BitUnit::Bit { bits } else { bits / 8 };
    let from_end = |x: i64| if x < 0 { len.saturating_add(x).max(0) } else { x };
    let (s, e) = (from_end(start), from_end(end).min(len - 1));
    if s > e {
        return None;
    }
    Some(if unit == BitUnit::Bit { (s, e) } else { (s * 8, e * 8 + 7) })
}

/// The bits of byte `i` that fall inside `[from, to]`.
fn span_mask(i: usize, from: i64, to: i64) -> u8 {
    let lo = (from - i as i64 * 8).clamp(0, 8) as u32;
    let hi = (i as i64 * 8 + 7 - to).clamp(0, 8) as u32;
    (0xffu16 >> lo) as u8 & (0xffu16 << hi) as u8
}
