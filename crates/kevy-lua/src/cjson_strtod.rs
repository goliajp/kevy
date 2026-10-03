//! The number at the front of a byte string as glibc's `strtod` reads it:
//! an optional sign, then `inf` / `infinity`, `nan` with an optional
//! `(...)`, a hexadecimal number with an optional `p` exponent, or a
//! decimal one with an optional `e` exponent.

/// The value and how many bytes it took, or `None` when no number starts
/// the text.
pub(crate) fn strtod(s: &[u8]) -> Option<(f64, usize)> {
    let at = |i: usize| s.get(i).copied().unwrap_or(0);
    let (neg, i) = match at(0) {
        b'-' => (true, 1),
        b'+' => (false, 1),
        _ => (false, 0),
    };
    let sign = |v: f64| if neg { -v } else { v };
    if let Some((v, used)) = inf_or_nan(s, i) {
        return Some((sign(v), used));
    }
    if at(i) == b'0' && (at(i + 1) | 0x20) == b'x' {
        let hex_start = i + 2;
        let starts = at(hex_start).is_ascii_hexdigit()
            || (at(hex_start) == b'.' && at(hex_start + 1).is_ascii_hexdigit());
        if starts {
            let (v, used) = hex(s, hex_start);
            return Some((sign(v), used));
        }
        // "0x" with no digits after it: the 0 alone
        return Some((sign(0.0), i + 1));
    }
    let digits_from = |mut j: usize| {
        while at(j).is_ascii_digit() {
            j += 1;
        }
        j
    };
    let int_end = digits_from(i);
    let mut end = int_end;
    if at(end) == b'.' {
        end = digits_from(end + 1);
    }
    if end == i || (end == i + 1 && at(i) == b'.') {
        return None;
    }
    if (at(end) | 0x20) == b'e' {
        let mut j = end + 1;
        if matches!(at(j), b'+' | b'-') {
            j += 1;
        }
        if at(j).is_ascii_digit() {
            end = digits_from(j);
        }
    }
    let text = std::str::from_utf8(&s[i..end]).ok()?;
    let v: f64 = text.parse().ok()?;
    Some((sign(v), end))
}

/// `inf`, `infinity` or `nan(...)` at `i`, any case.
fn inf_or_nan(s: &[u8], i: usize) -> Option<(f64, usize)> {
    let at = |i: usize| s.get(i).copied().unwrap_or(0);
    let word = |w: &[u8]| s.get(i..i + w.len()).is_some_and(|x| x.eq_ignore_ascii_case(w));
    if word(b"inf") {
        return Some((f64::INFINITY, if word(b"infinity") { i + 8 } else { i + 3 }));
    }
    if !word(b"nan") {
        return None;
    }
    let mut end = i + 3;
    if at(end) == b'(' {
        let close = (end + 1..s.len()).find(|&j| !(at(j).is_ascii_alphanumeric() || at(j) == b'_'));
        if let Some(j) = close.filter(|&j| at(j) == b')') {
            end = j + 1;
        }
    }
    Some((f64::NAN, end))
}

/// A hexadecimal number from `i`, after its `0x`.
fn hex(s: &[u8], mut i: usize) -> (f64, usize) {
    let at = |i: usize| s.get(i).copied().unwrap_or(0);
    let (mut mantissa, mut exp, mut seen_point, mut sticky) = (0u128, 0i64, false, false);
    loop {
        let c = at(i);
        if c == b'.' && !seen_point {
            seen_point = true;
        } else if let Some(d) = char::from(c).to_digit(16) {
            if mantissa >> 120 == 0 {
                mantissa = mantissa << 4 | u128::from(d);
                if seen_point {
                    exp -= 4;
                }
            } else {
                sticky |= d != 0;
                if !seen_point {
                    exp += 4;
                }
            }
        } else {
            break;
        }
        i += 1;
    }
    if (at(i) | 0x20) == b'p' {
        let mut j = i + 1;
        let neg = at(j) == b'-';
        if matches!(at(j), b'+' | b'-') {
            j += 1;
        }
        if at(j).is_ascii_digit() {
            let mut e = 0i64;
            while at(j).is_ascii_digit() {
                e = (e * 10 + i64::from(at(j) - b'0')).min(1 << 20);
                j += 1;
            }
            exp += if neg { -e } else { e };
            i = j;
        }
    }
    let m = (mantissa | u128::from(sticky)) as f64;
    (m * 2f64.powi(exp.clamp(-2200, 2200) as i32), i)
}

#[cfg(test)]
mod tests {
    use super::strtod;

    #[test]
    fn reads_what_strtod_reads() {
        assert_eq!(strtod(b"1.5x"), Some((1.5, 3)));
        assert_eq!(strtod(b"1."), Some((1.0, 2)));
        assert_eq!(strtod(b"1e"), Some((1.0, 1)));
        assert_eq!(strtod(b"1e+"), Some((1.0, 1)));
        assert_eq!(strtod(b"-"), None);
        assert_eq!(strtod(b"."), None);
        assert_eq!(strtod(b"+1"), Some((1.0, 2)));
        assert_eq!(strtod(b"0x10"), Some((16.0, 4)));
        assert_eq!(strtod(b"0x"), Some((0.0, 1)));
        assert_eq!(strtod(b"0x1p4"), Some((16.0, 5)));
        assert_eq!(strtod(b"Infinity"), Some((f64::INFINITY, 8)));
        assert_eq!(strtod(b"-inf]"), Some((f64::NEG_INFINITY, 4)));
        let (nan, used) = strtod(b"-nan").unwrap();
        assert!(nan.is_nan() && nan.is_sign_negative() && used == 4);
        assert_eq!(strtod(b"nan(0x1)").map(|p| p.1), Some(8));
        assert_eq!(strtod(b"1e400"), Some((f64::INFINITY, 5)));
    }
}
