//! The sum of two finite long doubles in fixed-width arithmetic: the
//! larger operand's significand sits 62 bits up a `u128`, the smaller is
//! shifted down to meet it, and whatever falls off the bottom is kept as
//! one sticky bit. 62 guard bits are more than rounding needs even when a
//! subtraction cancels a bit, so the result is the exactly rounded sum.

use crate::ext::{LongDouble, MAX_EXP, MIN_EXP, Value};

/// Guard bits below the larger operand's significand.
const GUARD: i64 = 62;

/// `a + b`, each `(negative, m, e)` for `m · 2^e`, rounded once.
pub(crate) fn finite(a: (bool, u64, i64), b: (bool, u64, i64)) -> LongDouble {
    // the larger exponent first; with a larger exponent it is a normal
    // value, so it is also the larger magnitude
    let (big, small) = if (a.2, a.1) >= (b.2, b.1) { (a, b) } else { (b, a) };
    let ((neg, mb, eb), (sneg, ms, es)) = (big, small);
    if eb == es {
        let value = if neg == sneg {
            round(u128::from(mb) + u128::from(ms), eb, false)
        } else {
            round(u128::from(mb - ms), eb, false)
        };
        // an exact cancellation is +0
        let negative = neg && value != Value::Zero;
        return LongDouble { negative, value };
    }
    let d = (eb - es) as u64;
    let wide = u128::from(ms) << GUARD;
    let (shifted, sticky) =
        if d >= 128 { (0, ms != 0) } else { (wide >> d, wide & ((1u128 << d) - 1) != 0) };
    let top = u128::from(mb) << GUARD;
    let sum = if neg == sneg {
        top + shifted
    } else {
        // below the window the true difference is a little less than this
        top - shifted - u128::from(sticky)
    };
    LongDouble { negative: neg, value: round(sum, eb - GUARD, sticky) }
}

/// `n · 2^e`, plus a sticky fraction below it when `sticky`, rounded to a
/// 64-bit significand, ties to even.
fn round(n: u128, e: i64, sticky: bool) -> Value {
    if n == 0 {
        return Value::Zero;
    }
    let top = e + i64::from(128 - n.leading_zeros()) - 1;
    let mut lsb = (top - 63).max(MIN_EXP);
    let drop = lsb - e;
    let mut kept = if drop <= 0 {
        n << (-drop)
    } else if drop > 128 {
        0
    } else {
        let d = drop as u32;
        let half = d >= 1 && (n >> (d - 1)) & 1 == 1;
        let below = sticky || (d >= 2 && n & ((1u128 << (d - 1)) - 1) != 0);
        let kept = if d == 128 { 0 } else { n >> d };
        kept + u128::from(half && (below || kept & 1 == 1))
    };
    if kept >> 64 != 0 {
        kept >>= 1;
        lsb += 1;
    }
    if kept == 0 {
        return Value::Zero;
    }
    if lsb > MAX_EXP {
        return Value::Infinite;
    }
    Value::Finite { m: kept as u64, e: lsb }
}

#[cfg(test)]
mod tests {
    use super::finite;
    use crate::big::Big;
    use crate::ext::{LongDouble, MAX_EXP, MIN_EXP, Value, round};

    /// The sum through an exact big integer, the way it was computed
    /// before: the reference.
    fn by_big(a: (bool, u64, i64), b: (bool, u64, i64)) -> LongDouble {
        let e = a.2.min(b.2);
        let (mut x, mut y) = (Big::from_u64(a.1), Big::from_u64(b.1));
        x.shl((a.2 - e) as u64);
        y.shl((b.2 - e) as u64);
        if a.0 == b.0 {
            return LongDouble { negative: a.0, value: round(x.add(&y), e, false) };
        }
        let (d, y_larger) = x.abs_diff(&y);
        let negative = if y_larger { b.0 } else { a.0 };
        LongDouble { negative: negative && !d.is_zero(), value: round(d, e, false) }
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    /// A valid operand: normal (top bit set) or subnormal at the floor,
    /// exponents clustered so that differences of 0..200 are common.
    fn operand(r: &mut Rng) -> (bool, u64, i64) {
        let neg = r.next() & 1 == 1;
        let shape = r.next() % 6;
        let mut m = match shape {
            0 => u64::MAX,
            1 => 1 << 63,
            2 => (1 << 63) | (r.next() & 0xff),
            _ => r.next() | 1 << 63,
        };
        let e = match r.next() % 5 {
            0 => MIN_EXP,
            1 => MAX_EXP - (r.next() % 3) as i64,
            2 => MIN_EXP + (r.next() % 200) as i64,
            _ => (r.next() % 400) as i64 - 200,
        };
        if e == MIN_EXP && r.next() & 1 == 1 {
            m >>= r.next() % 64;
            m = m.max(1);
        }
        (neg, m, e)
    }

    #[test]
    fn matches_the_exact_big_integer_sum() {
        let mut r = Rng(0x9E37_79B9_7F4A_7C15);
        for _ in 0..2_000_000 {
            let (a, b) = (operand(&mut r), operand(&mut r));
            assert_eq!(finite(a, b), by_big(a, b), "{a:?} + {b:?}");
        }
    }

    #[test]
    fn edges() {
        let one = (false, 1 << 63, -63);
        let neg_one = (true, 1 << 63, -63);
        assert_eq!(finite(one, neg_one).value, Value::Zero);
        assert!(!finite(one, neg_one).negative, "x - x is +0");
        let max = (false, u64::MAX, MAX_EXP);
        assert_eq!(finite(max, max).value, Value::Infinite);
        // the smallest subnormals cancel and add exactly
        let tiny = (false, 1, MIN_EXP);
        assert_eq!(finite(tiny, tiny).value, Value::Finite { m: 2, e: MIN_EXP });
        for (a, b) in [(one, (false, 1, MIN_EXP)), ((false, 1 << 63, 0), (true, 1, -200))] {
            assert_eq!(finite(a, b), by_big(a, b));
        }
    }
}
