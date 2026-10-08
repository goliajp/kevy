//! `INCREX`: an increment kept inside bounds, the deadline set in the same
//! call. A step that would leave the bounds (or the integer range) is
//! refused and writes nothing; with saturation it stops at the bound
//! instead. Any step taken writes the value and then the deadline, even
//! one that leaves the value where it was.

#[cfg(not(feature = "std"))]
use crate::nostd_prelude::*;
use core::cmp::Ordering;
use kevy_num::LongDouble;

use crate::float_incr::human;
use crate::util::{format_i64_into, itoa_i64_stack, parse_canonical_i64};
use crate::value::{SmallBytes, Value};
use crate::{Entry, Store, StoreError};

/// What `INCREX` does to the deadline once it writes.
///
/// ```
/// assert_ne!(kevy_store::IncrexTtl::Keep, kevy_store::IncrexTtl::Persist);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum IncrexTtl {
    /// Leave it as it is.
    ///
    /// ```
    /// use kevy_store::{IncrexBounds, IncrexTtl, IncrexWrite, Store};
    /// let mut s = Store::new();
    /// let free = IncrexBounds::new(None, None);
    /// const LATER: u64 = 99_999_999_999_999;
    /// s.increx_int(b"n", 1, free, IncrexTtl::At(LATER))?;
    /// assert_eq!(s.increx_int(b"n", 1, free, IncrexTtl::Keep)?.write, IncrexWrite::Kept);
    /// assert_eq!(s.deadline_unix_ms(b"n"), Some(LATER));
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    Keep,
    /// Remove it.
    ///
    /// ```
    /// use kevy_store::{IncrexBounds, IncrexTtl, IncrexWrite, Store};
    /// let mut s = Store::new();
    /// let free = IncrexBounds::new(None, None);
    /// const LATER: u64 = 99_999_999_999_999;
    /// s.increx_int(b"n", 1, free, IncrexTtl::At(LATER))?;
    /// assert_eq!(s.increx_int(b"n", 1, free, IncrexTtl::Persist)?.write, IncrexWrite::Cleared);
    /// assert_eq!(s.deadline_unix_ms(b"n"), None);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    Persist,
    /// Set it to this unix-ms instant; one already past deletes the key.
    ///
    /// ```
    /// use kevy_store::{IncrexBounds, IncrexTtl, IncrexWrite, Store};
    /// let mut s = Store::new();
    /// let free = IncrexBounds::new(None, None);
    /// const LATER: u64 = 99_999_999_999_999;
    /// assert_eq!(s.increx_int(b"n", 1, free, IncrexTtl::At(LATER))?.write, IncrexWrite::Set(LATER));
    /// assert_eq!(s.increx_int(b"n", 1, free, IncrexTtl::At(1))?.write, IncrexWrite::Deleted);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    At(u64),
    /// [`IncrexTtl::At`], but only on a key with no deadline (`ENX`).
    ///
    /// ```
    /// use kevy_store::{IncrexBounds, IncrexTtl, IncrexWrite, Store};
    /// let mut s = Store::new();
    /// let free = IncrexBounds::new(None, None);
    /// const LATER: u64 = 99_999_999_999_999;
    /// assert_eq!(s.increx_int(b"n", 1, free, IncrexTtl::AtIfNone(LATER))?.write, IncrexWrite::Set(LATER));
    /// // the key has a deadline now, so it stays
    /// assert_eq!(s.increx_int(b"n", 1, free, IncrexTtl::AtIfNone(LATER + 1))?.write, IncrexWrite::Kept);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    AtIfNone(u64),
}

/// The bounds and saturation an `INCREX` step keeps.
///
/// ```
/// let k = kevy_store::IncrexBounds::new(Some(0), None).saturating();
/// assert!(k.saturate);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct IncrexBounds<T> {
    /// The lowest value allowed (`LBOUND`).
    ///
    /// ```
    /// use kevy_store::{IncrexBounds, IncrexTtl, IncrexWrite, Store};
    /// let mut s = Store::new();
    /// let floor = IncrexBounds::new(Some(-2), None);
    /// assert_eq!(floor.low, Some(-2));
    /// assert_eq!(s.increx_int(b"n", -3, floor, IncrexTtl::Keep)?.write, IncrexWrite::Refused);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    pub low: Option<T>,
    /// The highest value allowed (`UBOUND`).
    ///
    /// ```
    /// use kevy_store::{IncrexBounds, IncrexTtl, IncrexWrite, Store};
    /// let mut s = Store::new();
    /// let cap = IncrexBounds::new(None, Some(10));
    /// assert_eq!(cap.high, Some(10));
    /// assert_eq!(s.increx_int(b"n", 10, cap, IncrexTtl::Keep)?.value, 10);
    /// assert_eq!(s.increx_int(b"n", 1, cap, IncrexTtl::Keep)?.write, IncrexWrite::Refused);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    pub high: Option<T>,
    /// Stop at a bound instead of refusing (`SATURATE`).
    ///
    /// ```
    /// use kevy_store::{IncrexBounds, IncrexTtl, Store};
    /// let mut s = Store::new();
    /// let cap = IncrexBounds::new(None, Some(3)).saturating();
    /// let r = s.increx_int(b"n", 7, cap, IncrexTtl::Keep)?;
    /// assert_eq!((r.value, r.step), (3, 3));
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    pub saturate: bool,
}

impl<T> IncrexBounds<T> {
    /// `LBOUND low` / `UBOUND high`, either left out; a step past one is
    /// refused.
    ///
    /// ```
    /// let k = kevy_store::IncrexBounds::new(Some(1i64), Some(9));
    /// assert_eq!((k.low, k.high, k.saturate), (Some(1), Some(9), false));
    /// ```
    #[must_use]
    pub const fn new(low: Option<T>, high: Option<T>) -> Self {
        Self { low, high, saturate: false }
    }

    /// `SATURATE`: a step past a bound stops at it instead.
    ///
    /// ```
    /// assert!(kevy_store::IncrexBounds::<i64>::new(None, None).saturating().saturate);
    /// ```
    #[must_use]
    pub fn saturating(self) -> Self {
        Self { saturate: true, ..self }
    }
}

/// What an `INCREX` call did to the key.
///
/// ```
/// assert_ne!(kevy_store::IncrexWrite::Refused, kevy_store::IncrexWrite::Kept);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum IncrexWrite {
    /// The step left the bounds: nothing was written.
    ///
    /// ```
    /// use kevy_store::{IncrexBounds, IncrexTtl, IncrexWrite, Store};
    /// let mut s = Store::new();
    /// let r = s.increx_int(b"n", 5, IncrexBounds::new(None, Some(4)), IncrexTtl::Keep)?;
    /// assert_eq!((r.value, r.step, r.write), (0, 0, IncrexWrite::Refused));
    /// assert_eq!(s.exists(&[&b"n"[..]]), 0);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    Refused,
    /// The value was written; the deadline stayed as it was.
    ///
    /// ```
    /// use kevy_store::{IncrexBounds, IncrexTtl, IncrexWrite, Store};
    /// let mut s = Store::new();
    /// let free = IncrexBounds::new(None, None);
    /// assert_eq!(s.increx_int(b"n", 2, free, IncrexTtl::Keep)?.write, IncrexWrite::Kept);
    /// assert_eq!(s.deadline_unix_ms(b"n"), None);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    Kept,
    /// The value was written and the deadline removed.
    ///
    /// ```
    /// use kevy_store::{IncrexBounds, IncrexTtl, IncrexWrite, Store};
    /// let mut s = Store::new();
    /// let free = IncrexBounds::new(None, None);
    /// s.increx_int(b"n", 1, free, IncrexTtl::At(99_999_999_999_999))?;
    /// assert_eq!(s.increx_int(b"n", 1, free, IncrexTtl::Persist)?.write, IncrexWrite::Cleared);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    Cleared,
    /// The value was written with this unix-ms deadline.
    ///
    /// ```
    /// use kevy_store::{IncrexBounds, IncrexTtl, IncrexWrite, Store};
    /// let mut s = Store::new();
    /// let free = IncrexBounds::new(None, None);
    /// let w = s.increx_int(b"n", 1, free, IncrexTtl::At(99_999_999_999_999))?.write;
    /// assert_eq!(w, IncrexWrite::Set(99_999_999_999_999));
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    Set(u64),
    /// The value was written under a deadline already past: the key is gone.
    ///
    /// ```
    /// use kevy_store::{IncrexBounds, IncrexTtl, IncrexWrite, Store};
    /// let mut s = Store::new();
    /// let free = IncrexBounds::new(None, None);
    /// assert_eq!(s.increx_int(b"n", 1, free, IncrexTtl::At(1))?.write, IncrexWrite::Deleted);
    /// assert_eq!(s.exists(&[&b"n"[..]]), 0);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    Deleted,
}

/// An `INCREX` result: the value after the call, the step taken, and what
/// was written.
///
/// ```
/// use kevy_store::{IncrexBounds, IncrexTtl, IncrexWrite, Store};
/// let mut s = Store::new();
/// let free = IncrexBounds::new(None, None);
/// let r = s.increx_int(b"n", 3, free, IncrexTtl::Keep)?;
/// assert_eq!((r.value, r.step, r.write), (3, 3, IncrexWrite::Kept));
/// # Ok::<(), kevy_store::StoreError>(())
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Increx<T> {
    /// The value after the call (the old one when refused).
    ///
    /// ```
    /// use kevy_store::{IncrexBounds, IncrexTtl, IncrexWrite, Store};
    /// let mut s = Store::new();
    /// let cap = IncrexBounds::new(None, Some(5));
    /// assert_eq!(s.increx_int(b"n", 4, cap, IncrexTtl::Keep)?.value, 4);
    /// assert_eq!(s.increx_int(b"n", 4, cap, IncrexTtl::Keep)?.value, 4, "refused: the old value");
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    pub value: T,
    /// How far the value moved: `0` when refused.
    ///
    /// ```
    /// use kevy_store::{IncrexBounds, IncrexTtl, Store};
    /// let mut s = Store::new();
    /// let floor = IncrexBounds::new(Some(-1), None).saturating();
    /// assert_eq!(s.increx_int(b"n", -5, floor, IncrexTtl::Keep)?.step, -1);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    pub step: T,
    /// What became of the key.
    ///
    /// ```
    /// use kevy_store::{IncrexBounds, IncrexTtl, IncrexWrite, Store};
    /// let mut s = Store::new();
    /// let free = IncrexBounds::new(None, None);
    /// assert_eq!(s.increx_int(b"n", 1, free, IncrexTtl::Persist)?.write, IncrexWrite::Kept, "no deadline to remove");
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    pub write: IncrexWrite,
}

/// Where a step lands: `None` when it is refused.
fn land<T: Copy>(
    raw: Option<T>,
    max: T,
    bounds: IncrexBounds<T>,
    cmp: impl Fn(&T, &T) -> Ordering,
) -> Option<T> {
    let mut t = match raw {
        Some(t) => t,
        None if bounds.saturate => max,
        None => return None,
    };
    if let Some(h) = bounds.high.filter(|h| cmp(&t, h) == Ordering::Greater) {
        if !bounds.saturate {
            return None;
        }
        t = h;
    }
    if let Some(l) = bounds.low.filter(|l| cmp(&t, l) == Ordering::Less) {
        if !bounds.saturate {
            return None;
        }
        t = l;
    }
    Some(t)
}

impl Store {
    /// `INCREX key BYINT by …`.
    ///
    /// ```
    /// use kevy_store::{IncrexBounds, IncrexTtl, Store};
    /// let mut s = Store::new();
    /// let cap = IncrexBounds::new(None, Some(5));
    /// let step = |s: &mut Store, cap| s.increx_int(b"n", 4, cap, IncrexTtl::Keep).map(|r| (r.value, r.step));
    /// assert_eq!(step(&mut s, cap)?, (4, 4));
    /// assert_eq!(step(&mut s, cap)?, (4, 0), "refused");
    /// let cap = cap.saturating();
    /// assert_eq!(step(&mut s, cap)?, (5, 1), "stopped at the bound");
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `key` is not a string, and
    /// [`StoreError::NotInteger`] when its value is not a base-10 integer. A
    /// step that overflows or leaves the bounds is not an error: it is
    /// reported as refused.
    pub fn increx_int(
        &mut self,
        key: &[u8],
        by: i64,
        bounds: IncrexBounds<i64>,
        ttl: IncrexTtl,
    ) -> Result<Increx<i64>, StoreError> {
        self.tier_resolve(key, crate::value::COLD_TAG_STRING)?;
        let cur = match self.live_entry(key).map(|e| &e.value) {
            None => 0,
            Some(Value::Int(n)) => *n,
            Some(Value::Str(v)) => {
                parse_canonical_i64(v.as_slice()).ok_or(StoreError::NotInteger)?
            }
            Some(Value::ArcBulk(a)) => parse_canonical_i64(a).ok_or(StoreError::NotInteger)?,
            Some(_) => return Err(StoreError::WrongType),
        };
        let max = if by < 0 { i64::MIN } else { i64::MAX };
        let Some(t) = land(cur.checked_add(by), max, bounds, Ord::cmp) else {
            return Ok(Increx { value: cur, step: 0, write: IncrexWrite::Refused });
        };
        let write = self.increx_write(key, Value::Int(t), ttl);
        Ok(Increx { value: t, step: t.wrapping_sub(cur), write })
    }

    /// `INCREX key BYFLOAT by …` in `long double`, as Redis computes it:
    /// the value and the step as text. A sum past the format's range is
    /// out of bounds.
    ///
    /// ```
    /// use kevy_num::LongDouble;
    /// use kevy_store::{IncrexBounds, IncrexTtl, Store};
    /// let mut s = Store::new();
    /// let free = IncrexBounds::new(None, None);
    /// let step = LongDouble::parse_exact(b"0.25").unwrap();
    /// let r = s.increx_float(b"f", step, free, IncrexTtl::Keep)?;
    /// assert_eq!((r.value, r.step), (b"0.25".to_vec(), b"0.25".to_vec()));
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `key` is not a string, and
    /// [`StoreError::NotFloat`] when its value is not a number. A sum out of
    /// range or outside the bounds is not an error: it is reported as refused.
    pub fn increx_float(
        &mut self,
        key: &[u8],
        by: LongDouble,
        bounds: IncrexBounds<LongDouble>,
        ttl: IncrexTtl,
    ) -> Result<Increx<Vec<u8>>, StoreError> {
        self.tier_resolve(key, crate::value::COLD_TAG_STRING)?;
        let read = |b: &[u8]| LongDouble::parse_exact(b).ok_or(StoreError::NotFloat);
        let cur = match self.live_entry(key).map(|e| &e.value) {
            None => LongDouble::from(0.0),
            Some(Value::Int(n)) => read(format_i64_into(*n, &mut itoa_i64_stack()))?,
            Some(Value::Str(v)) => read(v.as_slice())?,
            Some(Value::ArcBulk(a)) => read(a)?,
            Some(_) => return Err(StoreError::WrongType),
        };
        let sum = Some(cur + by).filter(LongDouble::is_finite);
        let max = if by.compare(&LongDouble::from(0.0)) == Some(Ordering::Less) {
            -LongDouble::MAX
        } else {
            LongDouble::MAX
        };
        let cmp = |a: &LongDouble, b: &LongDouble| a.compare(b).unwrap_or(Ordering::Equal);
        let Some(t) = land(sum, max, bounds, cmp) else {
            return Ok(Increx {
                value: human(cur),
                step: b"0".to_vec(),
                write: IncrexWrite::Refused,
            });
        };
        let value = human(t);
        let write = self.increx_write(key, Value::Str(SmallBytes::from_slice(&value)), ttl);
        Ok(Increx { value, step: human(t + -cur), write })
    }

    /// Store an `INCREX` result, keeping the deadline, then apply `ttl`.
    fn increx_write(&mut self, key: &[u8], value: Value, ttl: IncrexTtl) -> IncrexWrite {
        match self.live_entry_mut(key) {
            Some(e) => {
                let before = e.value.weight();
                e.value = value;
                self.reweigh_scalar(key, before);
            }
            None => {
                self.insert_entry(SmallBytes::from_slice(key), Entry::new(value, None));
            }
        }
        let at = match ttl {
            IncrexTtl::Persist if self.persist(key) => return IncrexWrite::Cleared,
            IncrexTtl::AtIfNone(ms) if self.deadline_unix_ms(key).is_none() => ms,
            IncrexTtl::At(ms) => ms,
            _ => return IncrexWrite::Kept,
        };
        self.expire_at_unix_ms(key, at);
        if self.is_live(key) { IncrexWrite::Set(at) } else { IncrexWrite::Deleted }
    }
}
