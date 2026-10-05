//! [`Scalar`]: a 24-byte value that is a byte string as [`SmallBytes`]
//! holds it, or a number held in binary. The number variants use tag bytes
//! the byte string never writes (it writes `0..=23` inline and `0xFF` on
//! the heap), so a number costs the same 24 bytes and no allocation.

use core::fmt;
use core::mem::{self, ManuallyDrop};

use crate::SmallBytes;

const TAG_INT: u8 = 0xF0;
const TAG_REAL: u8 = 0xF1;
/// A real whose text carries a trailing `.0` past its canonical form.
const TAG_REAL_DOTTED: u8 = 0xF2;

#[repr(C)]
#[derive(Clone, Copy)]
struct Num {
    bits: u64,
    _pad: [u8; 15],
    tag: u8,
}

/// A byte string, or a number stored as one: an `i64`, or an `f64` with a
/// flag for a trailing `.0` in the text it was read from. Which numbers a
/// caller stores as numbers, and how it prints them back, is the caller's
/// rule; this type only holds the three shapes in one 24-byte slot.
///
/// ```
/// use kevy_bytes::{Scalar, ScalarRef};
/// assert_eq!(core::mem::size_of::<Scalar>(), 24);
/// assert_eq!(Scalar::int(-7).get(), ScalarRef::Int(-7));
/// assert_eq!(Scalar::real(1.5, true).get(), ScalarRef::Real { value: 1.5, dotted: true });
/// assert_eq!(Scalar::bytes(b"hello").get(), ScalarRef::Bytes(b"hello"));
/// ```
#[repr(C)]
pub union Scalar {
    bytes: ManuallyDrop<SmallBytes>,
    num: Num,
}

const _: () = assert!(mem::size_of::<Scalar>() == 24);

/// What a [`Scalar`] holds, borrowed.
///
/// ```
/// use kevy_bytes::{Scalar, ScalarRef};
/// let s = Scalar::real(0.25, false);
/// assert!(matches!(s.get(), ScalarRef::Real { value, dotted: false } if value == 0.25));
/// ```
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScalarRef<'a> {
    /// A byte string.
    Bytes(&'a [u8]),
    /// A signed 64-bit integer.
    Int(i64),
    /// A double, and whether its text ended in a `.0` its canonical form
    /// does not have.
    Real {
        /// The number.
        value: f64,
        /// The trailing `.0`.
        dotted: bool,
    },
}

// SAFETY: a `Scalar` is a `SmallBytes` (Send + Sync, see its impls) or plain
// bits; neither has shared ownership or interior mutability.
unsafe impl Send for Scalar {}
// SAFETY: as above, shared references only read.
unsafe impl Sync for Scalar {}

impl Scalar {
    /// A byte string, inline up to 23 bytes.
    ///
    /// ```
    /// assert_eq!(kevy_bytes::Scalar::bytes(&[b'x'; 24]).heap_bytes(), 24);
    /// ```
    pub fn bytes(b: &[u8]) -> Scalar {
        Scalar { bytes: ManuallyDrop::new(SmallBytes::from_slice(b)) }
    }

    /// An integer.
    ///
    /// ```
    /// assert_eq!(kevy_bytes::Scalar::int(i64::MIN).heap_bytes(), 0);
    /// ```
    pub fn int(n: i64) -> Scalar {
        Scalar { num: Num { bits: n as u64, _pad: [0; 15], tag: TAG_INT } }
    }

    /// A double; `dotted` records a trailing `.0` in its text.
    ///
    /// ```
    /// use kevy_bytes::{Scalar, ScalarRef};
    /// let s = Scalar::real(-0.0, false);
    /// assert!(matches!(s.get(), ScalarRef::Real { value, .. } if value.is_sign_negative()));
    /// ```
    pub fn real(v: f64, dotted: bool) -> Scalar {
        let tag = if dotted { TAG_REAL_DOTTED } else { TAG_REAL };
        Scalar { num: Num { bits: v.to_bits(), _pad: [0; 15], tag } }
    }

    #[inline]
    fn tag(&self) -> u8 {
        // SAFETY: every variant is 24 initialised bytes with its tag at
        // offset 23, which is where `Num::tag` sits.
        unsafe { self.num.tag }
    }

    /// The value, borrowed.
    ///
    /// ```
    /// use kevy_bytes::{Scalar, ScalarRef};
    /// assert_eq!(Scalar::bytes(b"").get(), ScalarRef::Bytes(b""));
    /// ```
    #[inline]
    pub fn get(&self) -> ScalarRef<'_> {
        match self.tag() {
            // SAFETY: a number tag is only written by `int` / `real`, which
            // store the bits in `num`.
            TAG_INT => ScalarRef::Int(unsafe { self.num.bits } as i64),
            TAG_REAL | TAG_REAL_DOTTED => ScalarRef::Real {
                // SAFETY: as above.
                value: f64::from_bits(unsafe { self.num.bits }),
                dotted: self.tag() == TAG_REAL_DOTTED,
            },
            // SAFETY: any other tag is the byte string's own.
            _ => ScalarRef::Bytes(unsafe { self.bytes.as_slice() }),
        }
    }

    /// Bytes held on the heap: a byte string's spilled buffer; 0 otherwise.
    ///
    /// ```
    /// assert_eq!(kevy_bytes::Scalar::real(1.0, false).heap_bytes(), 0);
    /// ```
    pub fn heap_bytes(&self) -> usize {
        match self.tag() {
            TAG_INT | TAG_REAL | TAG_REAL_DOTTED => 0,
            // SAFETY: a byte-string tag, so `bytes` is the live variant.
            _ => unsafe { self.bytes.heap_bytes() },
        }
    }

    fn is_num(&self) -> bool {
        matches!(self.tag(), TAG_INT | TAG_REAL | TAG_REAL_DOTTED)
    }
}

impl Drop for Scalar {
    fn drop(&mut self) {
        if !self.is_num() {
            // SAFETY: a byte-string tag, so `bytes` is live, and it is
            // dropped once, here.
            unsafe { ManuallyDrop::drop(&mut self.bytes) }
        }
    }
}

impl Clone for Scalar {
    fn clone(&self) -> Scalar {
        if self.is_num() {
            // SAFETY: a number tag, so `num` is live; it is plain bits.
            Scalar { num: unsafe { self.num } }
        } else {
            // SAFETY: a byte-string tag, so `bytes` is live.
            Scalar { bytes: ManuallyDrop::new(SmallBytes::clone(unsafe { &self.bytes })) }
        }
    }
}

impl PartialEq for Scalar {
    /// Equal when they hold the same shape and value; a number never equals
    /// a byte string, whatever its text.
    fn eq(&self, o: &Scalar) -> bool {
        self.get() == o.get()
    }
}

impl fmt::Debug for Scalar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.get().fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::{Scalar, ScalarRef};

    #[test]
    fn every_shape_survives_clone_and_drop() {
        let long = [b'y'; 100];
        let all = [
            Scalar::bytes(b""),
            Scalar::bytes(&[b'x'; 23]),
            Scalar::bytes(&long),
            Scalar::int(0),
            Scalar::int(i64::MAX),
            Scalar::real(f64::NAN, false),
            Scalar::real(-2.5, true),
        ];
        let copies: Vec<Scalar> = all.to_vec();
        for (a, b) in all.iter().zip(&copies) {
            match (a.get(), b.get()) {
                (
                    ScalarRef::Real { value: x, dotted: p },
                    ScalarRef::Real { value: y, dotted: q },
                ) => {
                    assert_eq!((x.to_bits(), p), (y.to_bits(), q));
                }
                (x, y) => assert_eq!(x, y),
            }
        }
        assert_eq!(copies[2].get(), ScalarRef::Bytes(&long));
        assert_eq!(copies[2].heap_bytes(), 100);
        assert_ne!(Scalar::int(1), Scalar::bytes(b"1"));
    }
}
