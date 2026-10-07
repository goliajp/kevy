//! The BITOP operator and its byte arithmetic.

#[cfg(not(feature = "std"))]
use crate::nostd_prelude::*;
use alloc::vec;

// the BITOP operator and its byte arithmetic live here, below both the
// server and the embedded surface, so the padding rules (the 0xff tail
// of NOT among them) have a single implementation

/// Operator for the BITOP family.
///
/// ```
/// use kevy_store::BitOp;
/// // NOT takes exactly one source; the callers enforce that, and this
/// // is what it computes.
/// assert_eq!(BitOp::Not.combine(&[vec![0b1010_1010]], 1), vec![0b0101_0101]);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BitOp {
    /// Bitwise AND across source keys.
    ///
    /// ```
    /// use kevy_store::BitOp;
    /// assert_eq!(BitOp::And.combine(&[vec![0b1100], vec![0b1010]], 1), vec![0b1000]);
    /// ```
    And,
    /// Bitwise OR across source keys.
    ///
    /// ```
    /// use kevy_store::BitOp;
    /// assert_eq!(BitOp::Or.combine(&[vec![0b1100], vec![0b1010]], 1), vec![0b1110]);
    /// ```
    Or,
    /// Bitwise XOR across source keys.
    ///
    /// ```
    /// use kevy_store::BitOp;
    /// assert_eq!(BitOp::Xor.combine(&[vec![0b1100], vec![0b1010]], 1), vec![0b0110]);
    /// ```
    Xor,
    /// Bitwise NOT — exactly one source key.
    ///
    /// ```
    /// use kevy_store::BitOp;
    /// assert_eq!(BitOp::Not.combine(&[vec![0x0f]], 1), vec![0xf0]);
    /// ```
    Not,
    /// The bits of the first source set in none of the others:
    /// `X ∧ ¬(Y1 ∨ Y2 …)`.
    ///
    /// ```
    /// use kevy_store::BitOp;
    /// assert_eq!(BitOp::Diff.combine(&[vec![0xf0], vec![0x3c]], 1), vec![0xc0]);
    /// ```
    Diff,
    /// The bits set in some other source and not in the first:
    /// `¬X ∧ (Y1 ∨ Y2 …)`.
    ///
    /// ```
    /// use kevy_store::BitOp;
    /// assert_eq!(BitOp::Diff1.combine(&[vec![0xf0], vec![0x3c]], 1), vec![0x0c]);
    /// ```
    Diff1,
    /// The bits of the first source set in some other: `X ∧ (Y1 ∨ Y2 …)`.
    ///
    /// ```
    /// use kevy_store::BitOp;
    /// assert_eq!(BitOp::AndOr.combine(&[vec![0xf0], vec![0x3c]], 1), vec![0x30]);
    /// ```
    AndOr,
    /// The bits set in exactly one source.
    ///
    /// ```
    /// use kevy_store::BitOp;
    /// let srcs = [vec![0xf0], vec![0x3c], vec![0x0f]];
    /// assert_eq!(BitOp::One.combine(&srcs, 1), vec![0xc3]);
    /// ```
    One,
}

impl BitOp {
    /// The least number of source keys the operator takes: NOT takes one
    /// and only one, DIFF / DIFF1 / ANDOR at least two, the rest one.
    ///
    /// ```
    /// assert_eq!(kevy_store::BitOp::Diff.min_sources(), 2);
    /// ```
    #[must_use]
    pub fn min_sources(self) -> usize {
        match self {
            BitOp::Diff | BitOp::Diff1 | BitOp::AndOr => 2,
            _ => 1,
        }
    }

    /// Combine the source strings under this operator into the `max_len`-byte
    /// destination value (shorter sources zero-padded).
    ///
    /// Two rules are easy to get wrong and both are here. A source shorter
    /// than the result reads as zero past its end — so an AND with a short
    /// source clears the tail, and an OR leaves it alone. And NOT does not
    /// stop at its source: Redis inverts the implicit zeros too, so every
    /// byte past the source is `0xff`.
    ///
    /// ```
    /// use kevy_store::BitOp;
    ///
    /// let long = b"\xff\xff".to_vec();
    /// let short = b"\x0f".to_vec();
    /// // AND: the second byte meets an implicit zero.
    /// assert_eq!(BitOp::And.combine(&[long.clone(), short.clone()], 2), vec![0x0f, 0x00]);
    /// // OR: the implicit zero changes nothing.
    /// assert_eq!(BitOp::Or.combine(&[long.clone(), short], 2), vec![0xff, 0xff]);
    /// // NOT over a two-byte result from a one-byte source: the tail is 0xff.
    /// assert_eq!(BitOp::Not.combine(&[vec![0x00]], 2), vec![0xff, 0xff]);
    /// ```
    #[must_use]
    pub fn combine(self, srcs_bytes: &[Vec<u8>], max_len: usize) -> Vec<u8> {
        let mut out = vec![0u8; max_len];
        match self {
            BitOp::Not => {
                let s = &srcs_bytes[0];
                for (i, b) in s.iter().enumerate() {
                    out[i] = !b;
                }
                // bytes past s.len() stay 0 — Redis sets them to 0xff
                // (NOT of implicit zero). Match Redis:
                for byte in out.iter_mut().skip(s.len()) {
                    *byte = 0xff;
                }
            }
            BitOp::Diff | BitOp::Diff1 | BitOp::AndOr => {
                self.first_against_rest(srcs_bytes, &mut out)
            }
            BitOp::One => exactly_one(srcs_bytes, &mut out),
            // AND, OR, XOR. NOT returned above, so the catch-alls below are
            // XOR — written as `_` rather than `Not => unreachable!()`,
            // which was four arms that can never run and four regions that
            // can never be covered.
            _ => {
                let init = if self == BitOp::And { 0xff } else { 0x00 };
                for byte in out.iter_mut() {
                    *byte = init;
                }
                for s in srcs_bytes {
                    for (i, b) in out.iter_mut().enumerate() {
                        let sb = s.get(i).copied().unwrap_or(0);
                        *b = match self {
                            BitOp::And => *b & sb,
                            BitOp::Or => *b | sb,
                            _ => *b ^ sb,
                        };
                    }
                }
            }
        }
        out
    }

    /// DIFF, DIFF1 and ANDOR: the first source against the OR of the rest.
    fn first_against_rest(self, srcs_bytes: &[Vec<u8>], out: &mut [u8]) {
        let none = Vec::new();
        let (first, rest) = srcs_bytes.split_first().unwrap_or((&none, &[]));
        for (i, b) in out.iter_mut().enumerate() {
            let x = first.get(i).copied().unwrap_or(0);
            let any = rest.iter().fold(0, |acc, s| acc | s.get(i).copied().unwrap_or(0));
            *b = match self {
                BitOp::Diff => x & !any,
                BitOp::Diff1 => !x & any,
                _ => x & any,
            };
        }
    }
}

/// ONE: the bits set in exactly one source. `out` holds the bits seen once
/// so far, `more` those seen twice or more.
fn exactly_one(srcs_bytes: &[Vec<u8>], out: &mut [u8]) {
    let mut more = vec![0u8; out.len()];
    for s in srcs_bytes {
        for (i, (once, more)) in out.iter_mut().zip(&mut more).enumerate() {
            let sb = s.get(i).copied().unwrap_or(0);
            *more |= *once & sb;
            *once = (*once ^ sb) & !*more;
        }
    }
}
