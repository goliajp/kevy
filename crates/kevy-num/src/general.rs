//! [`LongDouble`] printed as C's `printf("%.<P>Lg")` prints it, and cut
//! to an integer as C casts it.

use alloc::vec::Vec;

use crate::big::Big;
use crate::ext::{LongDouble, Value};

impl LongDouble {
    /// Append the value as `printf("%.<precision>Lg")` does: `precision`
    /// significant digits (at least one), rounded to nearest with ties to
    /// even on the exact value; scientific notation when the decimal
    /// exponent is below -4 or not below `precision`; trailing zeros
    /// dropped. A NaN prints as `nan`, with a `-` when its sign is set,
    /// as glibc prints it.
    ///
    /// ```
    /// use kevy_num::LongDouble;
    /// let text = |s: &[u8], p| {
    ///     let mut out = Vec::new();
    ///     LongDouble::parse_exact(s).unwrap().write_general(&mut out, p);
    ///     String::from_utf8(out).unwrap()
    /// };
    /// assert_eq!(text(b"0.1", 17), "0.1", "read as a long double, 0.1 is close enough");
    /// let mut out = Vec::new();
    /// LongDouble::from(0.1).write_general(&mut out, 17);
    /// assert_eq!(out, b"0.10000000000000001", "the double nearest 0.1 is not");
    /// assert_eq!(text(b"9223372036854775807", 17), "9.2233720368547758e+18");
    /// assert_eq!(text(b"1e309", 17), "1e+309");
    /// assert_eq!(text(b"0.0001", 3), "0.0001");
    /// assert_eq!(text(b"0.00001", 3), "1e-05");
    /// assert_eq!(text(b"-2.5", 1), "-2");
    /// ```
    pub fn write_general(&self, out: &mut Vec<u8>, precision: u32) {
        if self.negative {
            out.push(b'-');
        }
        let (m, e) = match self.value {
            Value::NotANumber => return out.extend_from_slice(b"nan"),
            Value::Infinite => return out.extend_from_slice(b"inf"),
            Value::Zero => return out.push(b'0'),
            Value::Finite { m, e } => (m, e),
        };
        let p = precision.max(1) as usize;
        let (digits, exp) = significant(m, e, p);
        if exp < -4 || exp >= p as i64 {
            out.push(digits[0]);
            let frac = trim_zeros(&digits[1..]);
            if !frac.is_empty() {
                out.push(b'.');
                out.extend_from_slice(frac);
            }
            out.push(b'e');
            out.push(if exp < 0 { b'-' } else { b'+' });
            let abs = exp.unsigned_abs();
            if abs < 10 {
                out.push(b'0');
            }
            out.extend_from_slice(alloc::format!("{abs}").as_bytes());
        } else if exp < 0 {
            out.extend_from_slice(b"0.");
            out.extend(core::iter::repeat_n(b'0', (-exp - 1) as usize));
            out.extend_from_slice(trim_zeros(&digits));
        } else {
            let int = exp as usize + 1;
            out.extend_from_slice(&digits[..int]);
            let frac = trim_zeros(&digits[int..]);
            if !frac.is_empty() {
                out.push(b'.');
                out.extend_from_slice(frac);
            }
        }
    }

    /// `n` exactly: every `i64` is a long double.
    ///
    /// ```
    /// use kevy_num::LongDouble;
    /// let mut out = Vec::new();
    /// LongDouble::from_i64(i64::MIN).write_general(&mut out, 20);
    /// assert_eq!(out, b"-9223372036854775808");
    /// ```
    #[must_use]
    #[inline]
    pub fn from_i64(n: i64) -> LongDouble {
        let value = match n.unsigned_abs() {
            0 => Value::Zero,
            m => {
                let shift = m.leading_zeros();
                Value::Finite { m: m << shift, e: -i64::from(shift) }
            }
        };
        LongDouble { negative: n < 0, value }
    }

    /// The value cut toward zero to an `i64`, as a C cast does where it is
    /// defined; `None` for an infinity, a NaN, or a value whose integer
    /// part is outside `i64`.
    ///
    /// ```
    /// use kevy_num::LongDouble;
    /// let cut = |s: &[u8]| LongDouble::parse_exact(s).unwrap().trunc_i64();
    /// assert_eq!(cut(b"-3.9"), Some(-3));
    /// assert_eq!(cut(b"-9223372036854775808.5"), Some(i64::MIN), "the .5 rounds away on reading");
    /// assert_eq!(cut(b"9223372036854775808"), None);
    /// assert_eq!(cut(b"inf"), None);
    /// ```
    #[must_use]
    pub fn trunc_i64(&self) -> Option<i64> {
        let magnitude: u64 = match self.value {
            Value::Zero => 0,
            Value::Finite { m, e } if e >= 0 => {
                if e >= 64 || m.leading_zeros() < e as u32 {
                    return None;
                }
                m << e
            }
            Value::Finite { m, e } => m.checked_shr((-e) as u32).unwrap_or(0),
            Value::Infinite | Value::NotANumber => return None,
        };
        if self.negative {
            0i64.checked_sub_unsigned(magnitude)
        } else {
            i64::try_from(magnitude).ok()
        }
    }
}

/// `m · 2^e` rounded to `p` significant decimal digits: the digits and
/// the decimal exponent of the first one.
fn significant(m: u64, e: i64, p: usize) -> (Vec<u8>, i64) {
    // the exact value as an integer times 10^-k
    let mut x = Big::from_u64(m);
    let k = if e >= 0 {
        x.shl(e as u64);
        0
    } else {
        let k = (-e) as u64;
        // m · 2^-k = m · 5^k / 10^k
        x.mul_pow10(k);
        x.shr(k);
        k as i64
    };
    let mut d = x.to_decimal();
    let mut exp = d.len() as i64 - 1 - k;
    if d.len() > p {
        let half = d[p];
        let above = half > b'5'
            || (half == b'5' && (d[p + 1..].iter().any(|&c| c != b'0') || d[p - 1] % 2 == 1));
        d.truncate(p);
        if above && carry(&mut d) {
            d.insert(0, b'1');
            d.truncate(p);
            exp += 1;
        }
    }
    d.resize(p, b'0');
    (d, exp)
}

/// Add one at the last digit; whether it carried out of the first.
fn carry(d: &mut [u8]) -> bool {
    for c in d.iter_mut().rev() {
        if *c == b'9' {
            *c = b'0';
        } else {
            *c += 1;
            return false;
        }
    }
    true
}

fn trim_zeros(d: &[u8]) -> &[u8] {
    let end = d.iter().rposition(|&c| c != b'0').map_or(0, |i| i + 1);
    &d[..end]
}
