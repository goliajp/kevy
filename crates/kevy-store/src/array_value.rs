//! How an array holds a value. Redis stores a value that spells a
//! canonical number as that number: an integer as an integer, and a
//! decimal whose double has its two lowest bits clear and prints back as
//! the same text as a double. kevy stores the same values as numbers, in
//! the same 24-byte slot a short string takes, and prints them back to
//! the text they were written as, so a reply never shows the difference
//! and `AROP` sums them without reading text.

#[cfg(not(feature = "std"))]
use crate::nostd_prelude::*;
use kevy_bytes::Scalar;

/// A value as an array holds it: a byte string, or a number that prints
/// back to the text it was written as.
///
/// ```
/// use kevy_store::{ArrayValue, Store};
/// let mut s = Store::new();
/// s.arset(b"a", 0, &[b"42".as_slice(), b"1.5".as_slice(), b"0.1".as_slice()])?;
/// let a = s.array(b"a")?.expect("created");
/// assert_eq!(a.get(0), Some(ArrayValue::Int(42)));
/// assert_eq!(a.get(1), Some(ArrayValue::Real { value: 1.5, dotted: false }));
/// // 0.1's double has its low bits set: it stays text
/// assert_eq!(a.get(2), Some(ArrayValue::Bytes(b"0.1")));
/// # Ok::<(), kevy_store::StoreError>(())
/// ```
pub use kevy_bytes::ScalarRef as ArrayValue;

/// The slot for `v`.
pub(crate) fn classify(v: &[u8]) -> Scalar {
    if let Some(n) = canonical_int(v) {
        return Scalar::int(n);
    }
    if let Some((d, dotted)) = inline_double(v) {
        return Scalar::real(d, dotted);
    }
    Scalar::bytes(v)
}

/// The text of `v`: a byte string as it is, a number as it was written.
/// `scratch` holds the text of a number.
///
/// ```
/// use kevy_store::{ArrayValue, array_text};
/// let mut scratch = Vec::new();
/// assert_eq!(array_text(ArrayValue::Real { value: 2.0, dotted: true }, &mut scratch), b"2.0");
/// assert_eq!(array_text(ArrayValue::Int(-3), &mut scratch), b"-3");
/// assert_eq!(array_text(ArrayValue::Bytes(b"x"), &mut scratch), b"x");
/// ```
pub fn array_text<'a>(v: ArrayValue<'a>, scratch: &'a mut Vec<u8>) -> &'a [u8] {
    scratch.clear();
    match v {
        ArrayValue::Bytes(b) => return b,
        ArrayValue::Int(n) => write_int(scratch, n),
        ArrayValue::Real { value, dotted } => {
            canonical(scratch, value);
            if dotted {
                scratch.extend_from_slice(b".0");
            }
        }
    }
    scratch
}

/// `v` as an `i64` when it is one written canonically: an optional `-`,
/// digits without a leading zero (or `0` alone), inside the range.
fn canonical_int(v: &[u8]) -> Option<i64> {
    let digits = v.strip_prefix(b"-").unwrap_or(v);
    let lead_ok = match digits {
        [b'0'] => v.len() == 1,
        [b'1'..=b'9', ..] => true,
        _ => false,
    };
    if !lead_ok || digits.len() > 19 || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    // ASCII digits with an optional sign, so the text is valid UTF-8
    core::str::from_utf8(v).ok()?.parse().ok()
}

/// The double `v` is stored as, when it is stored as one, and whether its
/// text added `.0` to the canonical form: an optional `-`, digits and
/// exactly one `.`, read as a double whose two lowest bits are clear and
/// whose canonical text (or that text with `.0` added) is `v` itself.
fn inline_double(v: &[u8]) -> Option<(f64, bool)> {
    let body = v.strip_prefix(b"-").unwrap_or(v);
    let dots = body.iter().filter(|&&c| c == b'.').count();
    if dots != 1 || !body.iter().all(|&c| c == b'.' || c.is_ascii_digit()) {
        return None;
    }
    let d = kevy_num::parse_exact(v)?;
    if !d.is_finite() || d.to_bits() & 3 != 0 {
        return None;
    }
    let mut text = Vec::with_capacity(32);
    canonical(&mut text, d);
    if text == v {
        return Some((d, false));
    }
    let dotted = v.len() == text.len() + 2 && v.starts_with(&text) && v.ends_with(b".0");
    dotted.then_some((d, true))
}

/// Redis's canonical text of a finite double: `0` / `-0`, an integer as
/// one while it is within 2^62, otherwise the fpconv digits.
fn canonical(out: &mut Vec<u8>, d: f64) {
    const SAFE: f64 = 4_611_686_018_427_387_904.0;
    if d == 0.0 {
        out.extend_from_slice(if d.is_sign_negative() { b"-0" } else { b"0" });
    } else if d.abs() <= SAFE && (d as i64) as f64 == d {
        write_int(out, d as i64);
    } else {
        kevy_num::write_grisu2(out, d);
    }
}

fn write_int(out: &mut Vec<u8>, n: i64) {
    let mut buf = [0u8; 20];
    let mut at = buf.len();
    let mut m = n.unsigned_abs();
    loop {
        at -= 1;
        buf[at] = b'0' + (m % 10) as u8;
        m /= 10;
        if m == 0 {
            break;
        }
    }
    if n < 0 {
        out.push(b'-');
    }
    out.extend_from_slice(&buf[at..]);
}

#[cfg(test)]
mod tests {
    use super::{array_text, canonical_int, classify, inline_double};

    #[test]
    fn which_decimals_are_stored_as_doubles() {
        // two low bits clear and the same text back
        assert!(inline_double(b"1682.13").is_some());
        assert!(inline_double(b"1.13").is_some());
        // low bits set, or text that does not come back
        assert!(inline_double(b"0.1").is_none());
        assert!(inline_double(b"1682.130").is_none());
        assert!(inline_double(b"+1682.13").is_none());
        assert!(inline_double(b"1682.13e0").is_none());
        assert!(inline_double(b"7").is_none(), "no point: an integer, stored as one");
        assert_eq!(inline_double(b"1.0"), Some((1.0, true)), "printed as 1, then .0 added");
        assert!(inline_double(b"-0.0").is_some());
    }

    #[test]
    fn integers_are_the_canonical_ones() {
        for ok in ["0", "7", "-7", "9223372036854775807", "-9223372036854775808"] {
            assert!(canonical_int(ok.as_bytes()).is_some(), "{ok}");
        }
        for no in ["", "-", "-0", "007", "+7", " 7", "9223372036854775808", "1e3", "１"] {
            assert!(canonical_int(no.as_bytes()).is_none(), "{no}");
        }
    }

    #[test]
    fn every_stored_value_prints_back_as_written() {
        let mut scratch = Vec::new();
        for v in [
            "0",
            "-1",
            "123",
            "1.5",
            "-0.0",
            "1.0",
            "1682.13",
            "0.1",
            "-0",
            "007",
            "abc",
            "",
            "4611686018427387904.0",
            "1e300",
            "-9223372036854775808",
            "123456789.25",
        ] {
            let s = classify(v.as_bytes());
            assert_eq!(array_text(s.get(), &mut scratch), v.as_bytes(), "{v}");
        }
    }
}
