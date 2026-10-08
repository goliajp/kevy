//! Binary operators over [`Scalar`] — the `+ - * /` the sql face's
//! constant folder delegates here so operator semantics live with the
//! rest of the library. Calendar arithmetic follows probe 10: the
//! month half of an interval moves via kevy-time's clamped
//! `add_months`, the micros half is exact.

use crate::datetime::{MICROS_PER_DAY, MICROS_PER_SEC};
use crate::{Scalar, ScalarError};

/// Apply `a <op> b` where `op` is one of `+ - * /`.
///
/// # Errors
///
/// Returns [`ScalarError::Domain`] for an integer division by zero, a
/// result outside the range of its type (bigint, date, timestamp or
/// interval), an unknown operator, or operand types the operator does not
/// support.
///
/// # Examples
///
/// ```
/// use kevy_scalar::{Scalar, binop};
/// assert_eq!(binop('+', &Scalar::Int(2), &Scalar::Int(3)).unwrap(), Scalar::Int(5));
/// // Strict in NULL, like the function library.
/// assert_eq!(binop('*', &Scalar::Int(2), &Scalar::Null).unwrap(), Scalar::Null);
/// ```
// LOC-WAIVER: a pure type-dispatch match table — one arm per
// (operator, operand-type) pair, no control flow beyond the match.
pub fn binop(op: char, a: &Scalar, b: &Scalar) -> Result<Scalar, ScalarError> {
    use Scalar as S;
    if a.is_null() || b.is_null() {
        return Ok(S::Null);
    }
    match (op, a, b) {
        // ── numbers ──
        ('+', S::Int(x), S::Int(y)) => checked(x.checked_add(*y)),
        ('-', S::Int(x), S::Int(y)) => checked(x.checked_sub(*y)),
        ('*', S::Int(x), S::Int(y)) => checked(x.checked_mul(*y)),
        ('/', S::Int(_), S::Int(0)) => {
            Err(ScalarError::Domain { func: "/", what: "division by zero" })
        }
        // PG integer division truncates toward zero; MIN / -1 overflows.
        ('/', S::Int(x), S::Int(y)) => checked(x.checked_div(*y)),
        (_, S::Int(_) | S::Float(_), S::Int(_) | S::Float(_)) => float_op(op, a, b),
        // ── timestamp/date ± interval (both operand orders for +) ──
        ('+', S::Timestamp(us), S::Interval { months, days, micros })
        | ('+', S::Interval { months, days, micros }, S::Timestamp(us)) => {
            shift(Some(*us), Some(*months), span(*days, *micros))
        }
        ('-', S::Timestamp(us), S::Interval { months, days, micros }) => {
            shift(Some(*us), months.checked_neg(), span(*days, *micros).and_then(i64::checked_neg))
        }
        ('+', S::Date(d), S::Interval { months, days, micros })
        | ('+', S::Interval { months, days, micros }, S::Date(d)) => {
            shift(d.checked_mul(MICROS_PER_DAY), Some(*months), span(*days, *micros))
        }
        ('-', S::Date(d), S::Interval { months, days, micros }) => shift(
            d.checked_mul(MICROS_PER_DAY),
            months.checked_neg(),
            span(*days, *micros).and_then(i64::checked_neg),
        ),
        // date ± int = date (whole days, PG rule).
        ('+', S::Date(d), S::Int(n)) | ('+', S::Int(n), S::Date(d)) => date(d.checked_add(*n)),
        ('-', S::Date(d), S::Int(n)) => date(d.checked_sub(*n)),
        // ── differences ──
        // PG pulls whole days out of a timestamp difference ("2 days",
        // not "48:00:00").
        ('-', S::Timestamp(a), S::Timestamp(b)) => {
            let diff = a.checked_sub(*b).ok_or(out_of_range("interval out of range"))?;
            Ok(S::Interval {
                months: 0,
                days: diff / MICROS_PER_DAY,
                micros: diff % MICROS_PER_DAY,
            })
        }
        ('-', S::Date(a), S::Date(b)) => checked(a.checked_sub(*b)), // days, an integer in PG
        // ── interval ± interval ──
        (
            '+',
            S::Interval { months: m1, days: d1, micros: u1 },
            S::Interval { months: m2, days: d2, micros: u2 },
        ) => interval(m1.checked_add(*m2), d1.checked_add(*d2), u1.checked_add(*u2)),
        (
            '-',
            S::Interval { months: m1, days: d1, micros: u1 },
            S::Interval { months: m2, days: d2, micros: u2 },
        ) => interval(m1.checked_sub(*m2), d1.checked_sub(*d2), u1.checked_sub(*u2)),
        _ => Err(ScalarError::Domain { func: "operator", what: "operand types not supported" }),
    }
}

fn checked(v: Option<i64>) -> Result<Scalar, ScalarError> {
    v.map(Scalar::Int).ok_or(ScalarError::Domain { func: "operator", what: "bigint out of range" })
}

fn float_op(op: char, a: &Scalar, b: &Scalar) -> Result<Scalar, ScalarError> {
    let f = |v: &Scalar| match v {
        Scalar::Int(i) => *i as f64,
        Scalar::Float(x) => *x,
        _ => f64::NAN,
    };
    let (x, y) = (f(a), f(b));
    let out = match op {
        '+' => x + y,
        '-' => x - y,
        '*' => x * y,
        '/' => {
            if y == 0.0 {
                return Err(ScalarError::Domain { func: "/", what: "division by zero" });
            }
            x / y
        }
        _ => {
            return Err(ScalarError::Domain { func: "operator", what: "unknown operator" });
        }
    };
    Ok(Scalar::Float(out))
}

fn out_of_range(what: &'static str) -> ScalarError {
    ScalarError::Domain { func: "operator", what }
}

/// A date whose midnight fits a timestamp, the bound `parse_date` keeps.
fn date(d: Option<i64>) -> Result<Scalar, ScalarError> {
    d.filter(|d| d.checked_mul(MICROS_PER_DAY).is_some())
        .map(Scalar::Date)
        .ok_or(out_of_range("date out of range"))
}

fn interval(
    months: Option<i64>,
    days: Option<i64>,
    micros: Option<i64>,
) -> Result<Scalar, ScalarError> {
    match (months, days, micros) {
        (Some(months), Some(days), Some(micros)) => Ok(Scalar::Interval { months, days, micros }),
        _ => Err(out_of_range("interval out of range")),
    }
}

/// An interval's day and microsecond parts as microseconds.
fn span(days: i64, micros: i64) -> Option<i64> {
    days.checked_mul(MICROS_PER_DAY)?.checked_add(micros)
}

/// Move a timestamp by an interval: months through the clamped
/// calendar walk, micros exactly. Any part that overflowed arrives as
/// None and the result is out of range.
fn shift(us: Option<i64>, months: Option<i64>, micros: Option<i64>) -> Result<Scalar, ScalarError> {
    let moved = || {
        let (us, months) = (us?, months?);
        let secs = us.div_euclid(MICROS_PER_SEC);
        let frac = us.rem_euclid(MICROS_PER_SEC);
        let moved = if months != 0 { kevy_time::checked_add_months(secs, months)? } else { secs };
        moved.checked_mul(MICROS_PER_SEC)?.checked_add(frac)?.checked_add(micros?)
    };
    moved().map(Scalar::Timestamp).ok_or(out_of_range("timestamp out of range"))
}
