//! [`LongDouble::sum`]: values added left to right, each addition rounded,
//! without paying for a rounded addition while none is needed. Each value
//! is `m · 2^e` with `m` odd; the running sum is kept exactly as an `i128`
//! count of `2^scale`, `scale` being the lowest `e` met. While every partial
//! sum is a long double exactly, a rounded addition would have returned
//! that same exact sum, so the result is identical. At the first partial
//! sum that is not, or the first infinity or NaN, the exact sum so far
//! becomes a long double and the rest is added one rounded step at a time.

use crate::ext::{LongDouble, MAX_EXP, MIN_EXP, Value};

/// Headroom kept above the running sum, so one more addend cannot carry
/// out of the `i128`.
const SPARE: u32 = 2;

impl LongDouble {
    /// The sum of `values` in their order, each addition rounded as
    /// [`core::ops::Add`] rounds it; `None` when there are none.
    ///
    /// ```
    /// use kevy_num::LongDouble;
    /// let n = |s: &[u8]| LongDouble::parse_exact(s).unwrap();
    /// let s = LongDouble::sum([n(b"1"), n(b"1e20"), n(b"-1e20")]).unwrap();
    /// assert_eq!(s, n(b"1") + n(b"1e20") + n(b"-1e20"));
    /// assert_eq!(LongDouble::sum([]), None);
    /// ```
    pub fn sum<I: IntoIterator<Item = LongDouble>>(values: I) -> Option<LongDouble> {
        let mut it = values.into_iter();
        let first = it.next()?;
        let Some(mut exact) = Exact::start(first) else {
            return Some(it.fold(first, |acc, x| acc + x));
        };
        for v in it.by_ref() {
            if !exact.add(v) {
                // not exact past this point: round from here on
                return Some(it.fold(exact.value() + v, |acc, x| acc + x));
            }
        }
        Some(exact.value())
    }
}

/// The running sum while it is exact.
struct Exact {
    /// The sum in units of `2^scale`.
    acc: i128,
    scale: i64,
    /// Whether every value so far was `-0`: the sign an all-zero sum keeps.
    negative_zero: bool,
}

impl Exact {
    /// Begin with `v`; `None` when it is an infinity or a NaN.
    fn start(v: LongDouble) -> Option<Exact> {
        let mut x = Exact { acc: 0, scale: i64::MAX, negative_zero: true };
        x.add(v).then_some(x)
    }

    /// Add `v`; false, leaving the sum as it was, when the result would
    /// not be exact or `v` is not finite.
    fn add(&mut self, v: LongDouble) -> bool {
        let (m, e) = match v.value {
            Value::Zero => {
                self.negative_zero &= v.negative;
                return true;
            }
            Value::Finite { m, e } => (m >> m.trailing_zeros(), e + i64::from(m.trailing_zeros())),
            _ => return false,
        };
        // bring the sum and the addend to the lower of the two scales
        let (mut acc, scale) = (self.acc, self.scale.min(e));
        if acc != 0 && self.scale > scale {
            let up = self.scale - scale;
            if up >= i64::from(acc.unsigned_abs().leading_zeros().saturating_sub(SPARE)) {
                return false;
            }
            acc <<= up;
        }
        let up = e - scale;
        if i64::from(64 - m.leading_zeros() + SPARE) + up > 127 {
            return false;
        }
        let term = i128::from(m) << up;
        let next = if v.negative { acc - term } else { acc + term };
        if !representable(next, scale) {
            return false;
        }
        *self = Exact { acc: next, scale, negative_zero: false };
        true
    }

    /// The sum as a long double; exact by construction.
    fn value(&self) -> LongDouble {
        if self.acc == 0 {
            return LongDouble { negative: self.negative_zero, value: Value::Zero };
        }
        let a = self.acc.unsigned_abs();
        let tz = a.trailing_zeros();
        let odd = (a >> tz) as u64;
        // normalise: top bit set unless the floor stops the shift
        let e = self.scale + i64::from(tz);
        let shift = i64::from(odd.leading_zeros()).min(e - MIN_EXP).max(0);
        LongDouble {
            negative: self.acc < 0,
            value: Value::Finite { m: odd << shift, e: e - shift },
        }
    }
}

/// Whether `acc · 2^scale` is a long double exactly: zero, or an odd part
/// of at most 64 bits placed inside the exponent range.
fn representable(acc: i128, scale: i64) -> bool {
    if acc == 0 {
        return true;
    }
    let a = acc.unsigned_abs();
    let tz = a.trailing_zeros();
    let odd_bits = 128 - (a >> tz).leading_zeros();
    let lsb = scale + i64::from(tz);
    // the lowest bit must sit at or above the subnormal floor, and the
    // highest at most where the largest finite value's does
    odd_bits <= 64 && lsb >= MIN_EXP && lsb + i64::from(odd_bits) <= MAX_EXP + 64
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use crate::LongDouble;

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    fn pick(r: &mut Rng) -> LongDouble {
        match r.next() % 9 {
            0 => LongDouble::from_i64(r.next() as i64 >> (r.next() % 64)),
            1 => LongDouble::from(f64::from_bits(r.next())),
            2 => LongDouble::from((r.next() % 2000) as f64 / 8.0 - 125.0),
            3 => LongDouble::from(if r.next() & 1 == 0 { 0.0 } else { -0.0 }),
            4 => LongDouble::from(0.1 * (r.next() % 100) as f64),
            5 => LongDouble::MAX,
            6 => LongDouble::from(f64::from_bits(r.next() % 4096)),
            7 => LongDouble::from_i64(i64::MIN),
            _ => LongDouble::from((r.next() % 1000) as f64 + 0.5),
        }
    }

    fn same(a: LongDouble, b: LongDouble) -> bool {
        // NaN against NaN: the representation, sign included, must agree
        a == b
    }

    #[test]
    fn matches_rounding_every_addition() {
        let mut r = Rng(0x2545_F491_4F6C_DD1D);
        for round in 0..20_000 {
            let n = 1 + (r.next() % 60) as usize;
            // runs that stay on one kind of value reach the exact path far
            let kind = r.next() % 4;
            let vals: Vec<LongDouble> = (0..n)
                .map(|_| match kind {
                    0 => LongDouble::from((r.next() % 1000) as f64 + 0.5),
                    1 => LongDouble::from_i64((r.next() % 100_000) as i64 - 50_000),
                    _ => pick(&mut r),
                })
                .collect();
            let slow = vals.iter().copied().reduce(|a, b| a + b).unwrap();
            let fast = LongDouble::sum(vals.iter().copied()).unwrap();
            assert!(same(fast, slow), "round {round}: {vals:?}: {fast:?} vs {slow:?}");
        }
    }

    #[test]
    fn signs_of_zero_and_the_long_exact_run() {
        let z = |neg: bool| LongDouble::from(if neg { -0.0 } else { 0.0 });
        let one = LongDouble::from_i64(1);
        assert!(LongDouble::sum([z(true), z(true)]).unwrap().negative);
        assert!(!LongDouble::sum([z(true), z(false)]).unwrap().negative);
        assert!(!LongDouble::sum([z(true), one, -one]).unwrap().negative);
        // ten thousand integers stay exact all the way
        let ints: Vec<LongDouble> = (0..10_000).map(|i| LongDouble::from_i64(i * 7919)).collect();
        assert_eq!(
            LongDouble::sum(ints.iter().copied()),
            ints.iter().copied().reduce(|a, b| a + b)
        );
    }
}
