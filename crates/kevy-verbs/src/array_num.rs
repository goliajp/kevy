//! How `AROP` reads a value as a number, as Redis does. Redis stores an
//! array value that spells a canonical number inline: an integer as an
//! integer, and a decimal whose double has its two lowest bits clear and
//! prints back as the same text as that double. `AROP` then computes with
//! what was stored, so such a decimal enters the sum as its double
//! (`1682.13` as 1682.1300000000001…), while any other text is read as an
//! x87 long double.

use kevy_num::LongDouble;

use crate::args::arg_i64;

/// A value as `AROP` reads it: the number, and whether it is an integer
/// (which the bitwise operations then take as it is).
pub(crate) fn number(v: &[u8]) -> Option<(LongDouble, bool)> {
    if let Some(i) = arg_i64(v) {
        return Some((LongDouble::from_i64(i), true));
    }
    if let Some(d) = inline_double(v) {
        return Some((LongDouble::from(d), false));
    }
    LongDouble::parse_exact(v).map(|x| (x, false))
}

/// The double `v` is stored as, when it is stored as one: an optional
/// `-`, digits and exactly one `.`, read as a double whose two lowest
/// bits are clear and whose canonical text (or that text with `.0`
/// added) is `v` itself.
fn inline_double(v: &[u8]) -> Option<f64> {
    let body = v.strip_prefix(b"-").unwrap_or(v);
    let dots = body.iter().filter(|&&c| c == b'.').count();
    if dots != 1 || !body.iter().all(|&c| c == b'.' || c.is_ascii_digit()) {
        return None;
    }
    let d = kevy_num::parse_exact(v)?;
    if !d.is_finite() || d.to_bits() & 3 != 0 {
        return None;
    }
    let mut text = Vec::new();
    canonical(&mut text, d);
    let dotted = v.len() == text.len() + 2 && v.starts_with(&text) && v.ends_with(b".0");
    (text == v || dotted).then_some(d)
}

/// Redis's canonical text of a finite double: `0` / `-0`, an integer as
/// one while it is within 2^62, otherwise the fpconv digits.
fn canonical(out: &mut Vec<u8>, d: f64) {
    const SAFE: f64 = 4_611_686_018_427_387_904.0;
    if d == 0.0 {
        out.extend_from_slice(if d.is_sign_negative() { b"-0" } else { b"0" });
    } else if d.abs() <= SAFE && d.fract() == 0.0 {
        out.extend_from_slice((d as i64).to_string().as_bytes());
    } else {
        kevy_num::write_grisu2(out, d);
    }
}

#[cfg(test)]
mod tests {
    use super::inline_double;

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
        assert!(inline_double(b"1.0").is_some(), "printed as 1, then .0 added");
        assert!(inline_double(b"-0.0").is_some());
    }
}
