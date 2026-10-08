//! [`Scalar`]: a 16-byte value that is a byte string or a number held in
//! binary. The tag byte at offset 15 tells them apart: `0..=15` is the
//! length of a string held inline, `0xFF` a string on the heap, and three
//! more values the numbers, so a number or a short string allocates
//! nothing.

use alloc::boxed::Box;
use core::fmt;
use core::mem;
use core::ptr::{self, NonNull};

/// The longest string held inline.
const INLINE_MAX: usize = 15;
const TAG_HEAP: u8 = 0xFF;
const TAG_INT: u8 = 0xF0;
const TAG_REAL: u8 = 0xF1;
/// A real whose text carries a trailing `.0` past its canonical form.
const TAG_REAL_DOTTED: u8 = 0xF2;

#[repr(C, align(8))]
#[derive(Clone, Copy)]
struct Inline {
    data: [u8; INLINE_MAX],
    tag: u8,
}

/// A string on the heap: an exact allocation of `len` bytes, the length
/// in 7 little-endian bytes.
#[repr(C)]
#[derive(Clone, Copy)]
struct Heap {
    ptr: NonNull<u8>,
    #[cfg(target_pointer_width = "32")]
    _pad: [u8; 4],
    len: [u8; 7],
    tag: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Num {
    bits: u64,
    _pad: [u8; 7],
    tag: u8,
}

/// A byte string, or a number stored as one: an `i64`, or an `f64` with a
/// flag for a trailing `.0` in the text it was read from. Which numbers a
/// caller stores as numbers, and how it prints them back, is the caller's
/// rule; this type only holds the three shapes in one 16-byte slot.
///
/// ```
/// use kevy_bytes::{Scalar, ScalarRef};
/// assert_eq!(core::mem::size_of::<Scalar>(), 16);
/// assert_eq!(Scalar::int(-7).get(), ScalarRef::Int(-7));
/// assert_eq!(Scalar::real(1.5, true).get(), ScalarRef::Real { value: 1.5, dotted: true });
/// assert_eq!(Scalar::bytes(b"hello").get(), ScalarRef::Bytes(b"hello"));
/// ```
#[repr(C)]
pub union Scalar {
    inline: Inline,
    heap: Heap,
    num: Num,
}

const _: () = assert!(mem::size_of::<Scalar>() == 16);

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
    ///
    /// ```
    /// use kevy_bytes::{Scalar, ScalarRef};
    /// assert_eq!(Scalar::bytes(b"abc").get(), ScalarRef::Bytes(b"abc"));
    /// ```
    Bytes(&'a [u8]),
    /// A signed 64-bit integer.
    ///
    /// ```
    /// use kevy_bytes::{Scalar, ScalarRef};
    /// assert_eq!(Scalar::int(i64::MIN).get(), ScalarRef::Int(i64::MIN));
    /// ```
    Int(i64),
    /// A double, and whether its text ended in a `.0` its canonical form
    /// does not have.
    ///
    /// ```
    /// use kevy_bytes::{Scalar, ScalarRef};
    /// assert_eq!(Scalar::real(3.0, true).get(), ScalarRef::Real { value: 3.0, dotted: true });
    /// ```
    Real {
        /// The number.
        ///
        /// ```
        /// use kevy_bytes::{Scalar, ScalarRef};
        /// let ScalarRef::Real { value, .. } = Scalar::real(-0.5, false).get() else { panic!() };
        /// assert_eq!(value, -0.5);
        /// ```
        value: f64,
        /// The trailing `.0`.
        ///
        /// ```
        /// use kevy_bytes::{Scalar, ScalarRef};
        /// let ScalarRef::Real { dotted, .. } = Scalar::real(2.0, false).get() else { panic!() };
        /// assert!(!dotted);
        /// ```
        dotted: bool,
    },
}

// SAFETY: the heap variant owns its allocation outright (clone copies it)
// and nothing in any variant is shared or interior-mutable, so moving a
// Scalar to another thread hands over sole ownership.
unsafe impl Send for Scalar {}
// SAFETY: shared references only read.
unsafe impl Sync for Scalar {}

impl Scalar {
    /// A byte string: inline up to 15 bytes, past that an allocation of
    /// exactly its length.
    ///
    /// ```
    /// assert_eq!(kevy_bytes::Scalar::bytes(&[b'x'; 15]).heap_bytes(), 0);
    /// assert_eq!(kevy_bytes::Scalar::bytes(&[b'x'; 16]).heap_bytes(), 16);
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if `b` is 2^56 bytes or longer, which does not fit the length
    /// field. No allocation that large can exist, so a slice passed in never
    /// reaches it in practice.
    pub fn bytes(b: &[u8]) -> Scalar {
        if b.len() <= INLINE_MAX {
            let mut data = [0u8; INLINE_MAX];
            data[..b.len()].copy_from_slice(b);
            return Scalar { inline: Inline { data, tag: b.len() as u8 } };
        }
        let len = b.len();
        assert!((len as u64) < 1 << 56, "a string past 2^56 bytes does not fit the length field");
        let owned: Box<[u8]> = b.into();
        // a non-empty boxed slice's pointer is never null
        let ptr = NonNull::new(Box::into_raw(owned).cast::<u8>()).expect("non-null box");
        let mut le = [0u8; 7];
        le.copy_from_slice(&(len as u64).to_le_bytes()[..7]);
        Scalar {
            heap: Heap {
                ptr,
                #[cfg(target_pointer_width = "32")]
                _pad: [0; 4],
                len: le,
                tag: TAG_HEAP,
            },
        }
    }

    /// An integer.
    ///
    /// ```
    /// assert_eq!(kevy_bytes::Scalar::int(i64::MIN).heap_bytes(), 0);
    /// ```
    pub fn int(n: i64) -> Scalar {
        Scalar { num: Num { bits: n as u64, _pad: [0; 7], tag: TAG_INT } }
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
        Scalar { num: Num { bits: v.to_bits(), _pad: [0; 7], tag } }
    }

    #[inline]
    fn tag(&self) -> u8 {
        // SAFETY: every variant is 16 initialised bytes with its tag at
        // offset 15, where `Inline::tag` sits.
        unsafe { self.inline.tag }
    }

    /// The heap string's length; only for the heap variant.
    #[inline]
    fn heap_len(&self) -> usize {
        let mut le = [0u8; 8];
        // SAFETY: called only under the heap tag, so `heap` is live.
        le[..7].copy_from_slice(unsafe { &self.heap.len });
        u64::from_le_bytes(le) as usize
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
            t @ 0..=15 => {
                // SAFETY: an inline tag means `inline` is live, its tag the
                // count of initialised bytes at the front of `data`.
                ScalarRef::Bytes(unsafe { &self.inline.data[..t as usize] })
            }
            TAG_HEAP => {
                // SAFETY: the heap tag means `heap` is live, and its pointer
                // owns `heap_len` bytes for as long as self does.
                ScalarRef::Bytes(unsafe {
                    core::slice::from_raw_parts(self.heap.ptr.as_ptr(), self.heap_len())
                })
            }
            // SAFETY: a number tag is written only with `num`.
            TAG_INT => ScalarRef::Int(unsafe { self.num.bits } as i64),
            tag => {
                // SAFETY: the remaining tags are the two real ones, written
                // only with `num`.
                let bits = unsafe { self.num.bits };
                ScalarRef::Real { value: f64::from_bits(bits), dotted: tag == TAG_REAL_DOTTED }
            }
        }
    }

    /// Bytes held on the heap: a long string's exact length; 0 otherwise.
    ///
    /// ```
    /// assert_eq!(kevy_bytes::Scalar::real(1.0, false).heap_bytes(), 0);
    /// ```
    pub fn heap_bytes(&self) -> usize {
        if self.tag() == TAG_HEAP { self.heap_len() } else { 0 }
    }
}

impl Drop for Scalar {
    fn drop(&mut self) {
        if self.tag() == TAG_HEAP {
            let len = self.heap_len();
            // SAFETY: the heap tag means `heap.ptr` came from a boxed slice
            // of `len` bytes, owned by this value and freed once, here.
            unsafe {
                drop(Box::from_raw(ptr::slice_from_raw_parts_mut(self.heap.ptr.as_ptr(), len)));
            }
        }
    }
}

impl Clone for Scalar {
    fn clone(&self) -> Scalar {
        match self.get() {
            ScalarRef::Bytes(b) if b.len() > INLINE_MAX => Scalar::bytes(b),
            // SAFETY: every other shape is plain bits, copied as they are.
            _ => Scalar { inline: unsafe { self.inline } },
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
    use alloc::vec::Vec;

    use super::{Scalar, ScalarRef};

    #[test]
    fn every_shape_survives_clone_and_drop() {
        let long = [b'y'; 100];
        let all = [
            Scalar::bytes(b""),
            Scalar::bytes(&[b'x'; 15]),
            Scalar::bytes(&[b'z'; 16]),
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
        assert_eq!(copies[3].get(), ScalarRef::Bytes(&long));
        assert_eq!(copies[3].heap_bytes(), 100);
        assert_eq!(copies[2].get(), ScalarRef::Bytes(&[b'z'; 16]));
        assert_ne!(Scalar::int(1), Scalar::bytes(b"1"));
    }
}
