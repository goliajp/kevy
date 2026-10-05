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
        let mut s = LongDoubleSum::new();
        values.into_iter().for_each(|v| s.add(v));
        s.total()
    }
}

/// A sum taking its values one at a time, for a caller that pushes them
/// from its own loop: [`LongDouble::sum`] without an iterator to pull.
///
/// ```
/// use kevy_num::{LongDouble, LongDoubleSum};
/// let mut s = LongDoubleSum::new();
/// for n in [1, 2, 3] {
///     s.add(LongDouble::from_i64(n));
/// }
/// assert_eq!(s.total(), Some(LongDouble::from_i64(6)));
/// ```
#[derive(Clone, Copy, Debug)]
pub struct LongDoubleSum {
    /// The exact sum, while `rounded` is `None`.
    exact: Exact,
    /// The rounded sum, from the first value that left the exact path.
    rounded: Option<LongDouble>,
    any: bool,
    /// Whether the next value may take [`LongDoubleSum::quick`]: the sum is
    /// still exact and at most 2^64 in magnitude.
    fast: bool,
}

impl Default for LongDoubleSum {
    fn default() -> Self {
        Self::new()
    }
}

impl LongDoubleSum {
    /// No values yet.
    ///
    /// ```
    /// assert_eq!(kevy_num::LongDoubleSum::new().total(), None);
    /// ```
    #[must_use]
    pub const fn new() -> Self {
        LongDoubleSum { exact: Exact::EMPTY, rounded: None, any: false, fast: false }
    }

    /// Add `v` after every value added so far.
    ///
    /// ```
    /// use kevy_num::{LongDouble, LongDoubleSum};
    /// let mut s = LongDoubleSum::new();
    /// s.add(LongDouble::from(0.5));
    /// assert_eq!(s.total(), Some(LongDouble::from(0.5)));
    /// ```
    #[inline]
    pub fn add(&mut self, v: LongDouble) {
        if let Some(acc) = &mut self.rounded {
            *acc = *acc + v;
        } else if !self.exact.add(v) {
            // not exact past this point: round from here on (the first
            // value itself, when it is an infinity or a NaN)
            self.rounded = Some(if self.any { self.exact.value() + v } else { v });
        }
        self.any = true;
        self.fast = self.rounded.is_none() && self.exact.acc.unsigned_abs() <= 1 << 64;
    }

    /// [`LongDoubleSum::add`] for a double, without building the long
    /// double first.
    ///
    /// ```
    /// use kevy_num::{LongDouble, LongDoubleSum};
    /// let mut s = LongDoubleSum::new();
    /// s.add_f64(0.5);
    /// s.add_f64(-0.25);
    /// assert_eq!(s.total(), Some(LongDouble::from(0.25)));
    /// ```
    #[inline(always)]
    pub fn add_f64(&mut self, v: f64) {
        let bits = v.to_bits();
        let field = (bits >> 52) & 0x7ff;
        // a normal, nonzero double straight to the exact sum
        if field != 0 && field != 0x7ff {
            let m = (bits & ((1 << 52) - 1)) | (1 << 52);
            if self.quick(v.is_sign_negative(), m, field as i64 - 1075) {
                return;
            }
        }
        self.add_slow(LongDouble::from(v));
    }

    /// [`LongDoubleSum::add`] for an integer.
    ///
    /// ```
    /// use kevy_num::{LongDouble, LongDoubleSum};
    /// let mut s = LongDoubleSum::new();
    /// s.add_i64(i64::MIN);
    /// s.add_i64(1);
    /// assert_eq!(s.total(), Some(LongDouble::from_i64(i64::MIN + 1)));
    /// ```
    #[inline(always)]
    pub fn add_i64(&mut self, n: i64) {
        if n != 0 && self.quick(n < 0, n.unsigned_abs(), 0) {
            return;
        }
        self.add_slow(LongDouble::from_i64(n));
    }

    /// The common step, kept small enough to inline into a caller's loop:
    /// `±m · 2^e` (`m` nonzero) onto an exact sum of at most 2^64, at or
    /// below its scale. False, changing nothing, for anything else.
    ///
    /// A scale is set only by a nonzero value, so by the time this can
    /// apply, `any` is set and `negative_zero` is clear for good.
    #[inline(always)]
    fn quick(&mut self, negative: bool, m: u64, e: i64) -> bool {
        let tz = m.trailing_zeros();
        let (m, e) = (m >> tz, e + i64::from(tz));
        let x = &mut self.exact;
        if !self.fast || e < x.scale || e - x.scale >= 63 {
            return false;
        }
        // |acc| <= 2^64 and term < 2^116: no overflow
        let term = i128::from(m) << (e - x.scale);
        let next = if negative { x.acc - term } else { x.acc + term };
        // inside [-2^64, 2^64): a long double outright, and still fast
        if (next as u128).wrapping_add(1 << 64) >> 65 != 0 {
            return false;
        }
        x.acc = next;
        true
    }

    /// [`LongDoubleSum::add`], out of the callers' loops.
    #[cold]
    #[inline(never)]
    fn add_slow(&mut self, v: LongDouble) {
        self.add(v);
    }

    /// The sum; `None` when nothing was added.
    ///
    /// ```
    /// use kevy_num::{LongDouble, LongDoubleSum};
    /// let mut s = LongDoubleSum::new();
    /// s.add(LongDouble::from_i64(-4));
    /// assert_eq!(s.total(), Some(LongDouble::from_i64(-4)));
    /// ```
    #[must_use]
    pub fn total(&self) -> Option<LongDouble> {
        if !self.any {
            return None;
        }
        Some(self.rounded.unwrap_or_else(|| self.exact.value()))
    }
}

/// The running sum while it is exact.
#[derive(Clone, Copy, Debug)]
struct Exact {
    /// The sum in units of `2^scale`.
    acc: i128,
    scale: i64,
    /// Whether every value so far was `-0`: the sign an all-zero sum keeps.
    negative_zero: bool,
}

impl Exact {
    /// The sum of nothing.
    const EMPTY: Exact = Exact { acc: 0, scale: i64::MAX, negative_zero: true };

    /// Add `v`; false, leaving the sum as it was, when the result would
    /// not be exact or `v` is not finite.
    #[inline]
    fn add(&mut self, v: LongDouble) -> bool {
        match v.value {
            Value::Zero => {
                self.negative_zero &= v.negative;
                true
            }
            Value::Finite { m, e } => self.add_parts(v.negative, m, e),
            _ => false,
        }
    }

    /// Add `±m · 2^e`, `m` nonzero.
    #[inline]
    fn add_parts(&mut self, negative: bool, m: u64, e: i64) -> bool {
        let tz = m.trailing_zeros();
        let (m, e) = (m >> tz, e + i64::from(tz));
        // the usual step: no lower scale, a shift that cannot overflow
        if e >= self.scale && e - self.scale < 63 {
            let term = i128::from(m) << (e - self.scale);
            let next =
                if negative { self.acc.checked_sub(term) } else { self.acc.checked_add(term) };
            let Some(next) = next else { return false };
            // below 2^64 the sum is a long double outright
            if next.unsigned_abs() >> 64 == 0 || representable(next, self.scale) {
                self.acc = next;
                self.negative_zero = false;
                return true;
            }
            return false;
        }
        self.add_rescaled(negative, m, e)
    }

    /// [`Exact::add`] for a value below the current scale, or far above it.
    fn add_rescaled(&mut self, negative: bool, m: u64, e: i64) -> bool {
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
        let next = if negative { acc - term } else { acc + term };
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
    fn the_direct_entries_sum_as_add_does() {
        let mut r = Rng(0x1234_5678_9ABC_DEF1);
        for _ in 0..20_000 {
            let n = 1 + (r.next() % 40) as usize;
            let (mut direct, mut general) =
                (super::LongDoubleSum::new(), super::LongDoubleSum::new());
            for _ in 0..n {
                if r.next() & 1 == 0 {
                    let x = match r.next() % 4 {
                        0 => f64::from_bits(r.next()),
                        1 => (r.next() % 1000) as f64 + 0.5,
                        2 => f64::from_bits(r.next() % 4096),
                        _ => -((r.next() % 100) as f64) * 0.1,
                    };
                    direct.add_f64(x);
                    general.add(LongDouble::from(x));
                } else {
                    let x = r.next() as i64 >> (r.next() % 64);
                    direct.add_i64(x);
                    general.add(LongDouble::from_i64(x));
                }
            }
            assert_eq!(direct.total(), general.total());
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
