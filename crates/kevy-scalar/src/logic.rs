//! Boolean operators with PostgreSQL's three-valued logic, the
//! comparison operators, and the `::bool` text vocabulary — the operator
//! side of the scalar face (functions live in the sibling modules).

use crate::{Scalar, ScalarError};

/// Three-valued `AND`: `false` dominates, otherwise `NULL` if either
/// side is unknown (PG: `NULL AND false = false`).
///
/// # Errors
///
/// Returns [`ScalarError::Type`] when either operand is neither a boolean
/// nor NULL.
///
/// # Examples
///
/// ```
/// use kevy_scalar::{Scalar, logic_and};
/// // Three-valued: FALSE dominates, so it answers without knowing the
/// // unknown side.
/// assert_eq!(logic_and(&Scalar::Bool(false), &Scalar::Null).unwrap(), Scalar::Bool(false));
/// assert_eq!(logic_and(&Scalar::Bool(true), &Scalar::Null).unwrap(), Scalar::Null);
/// ```
pub fn logic_and(a: &Scalar, b: &Scalar) -> Result<Scalar, ScalarError> {
    match (as_bool3(a, "and", 0)?, as_bool3(b, "and", 1)?) {
        (Some(false), _) | (_, Some(false)) => Ok(Scalar::Bool(false)),
        (Some(true), Some(true)) => Ok(Scalar::Bool(true)),
        _ => Ok(Scalar::Null),
    }
}

/// Three-valued `OR`: `true` dominates (PG: `NULL OR true = true`).
///
/// # Errors
///
/// Returns [`ScalarError::Type`] when either operand is neither a boolean
/// nor NULL.
///
/// # Examples
///
/// ```
/// use kevy_scalar::{Scalar, logic_or};
/// // The mirror: TRUE dominates.
/// assert_eq!(logic_or(&Scalar::Bool(true), &Scalar::Null).unwrap(), Scalar::Bool(true));
/// assert_eq!(logic_or(&Scalar::Bool(false), &Scalar::Null).unwrap(), Scalar::Null);
/// ```
pub fn logic_or(a: &Scalar, b: &Scalar) -> Result<Scalar, ScalarError> {
    match (as_bool3(a, "or", 0)?, as_bool3(b, "or", 1)?) {
        (Some(true), _) | (_, Some(true)) => Ok(Scalar::Bool(true)),
        (Some(false), Some(false)) => Ok(Scalar::Bool(false)),
        _ => Ok(Scalar::Null),
    }
}

/// Three-valued `NOT`: `NOT NULL` is `NULL`.
///
/// # Errors
///
/// Returns [`ScalarError::Type`] when the operand is neither a boolean nor
/// NULL.
///
/// # Examples
///
/// ```
/// use kevy_scalar::{Scalar, logic_not};
/// assert_eq!(logic_not(&Scalar::Bool(true)).unwrap(), Scalar::Bool(false));
/// // NOT UNKNOWN is UNKNOWN, not TRUE.
/// assert_eq!(logic_not(&Scalar::Null).unwrap(), Scalar::Null);
/// ```
pub fn logic_not(a: &Scalar) -> Result<Scalar, ScalarError> {
    Ok(match as_bool3(a, "not", 0)? {
        Some(v) => Scalar::Bool(!v),
        None => Scalar::Null,
    })
}

fn as_bool3(v: &Scalar, func: &'static str, arg: usize) -> Result<Option<bool>, ScalarError> {
    match v {
        Scalar::Null => Ok(None),
        Scalar::Bool(b) => Ok(Some(*b)),
        _ => Err(ScalarError::Type { func, arg }),
    }
}

/// A comparison operator (`=`, `<>`, `<`, `<=`, `>`, `>=`) with strict
/// NULL propagation. Same-type comparisons only, plus the int↔float
/// numeric promotion; PG orders `false < true`, text compares bytewise
/// (C collation — the corpus subset's semantics).
///
/// # Errors
///
/// Returns [`ScalarError::Type`] when the operands are of types that do
/// not compare (for example text against an integer), or when `op` is not
/// one of the comparison operators. Either operand being NULL is not an
/// error: the answer is NULL.
///
/// # Examples
///
/// ```
/// use kevy_scalar::{Scalar, cmp_op};
/// assert_eq!(cmp_op("<", &Scalar::Int(1), &Scalar::Int(2)).unwrap(), Scalar::Bool(true));
/// // Comparison with NULL is UNKNOWN, not false — the trap SQL exists
/// // to make explicit.
/// assert_eq!(cmp_op("=", &Scalar::Null, &Scalar::Null).unwrap(), Scalar::Null);
/// ```
pub fn cmp_op(op: &str, a: &Scalar, b: &Scalar) -> Result<Scalar, ScalarError> {
    use core::cmp::Ordering;
    let ord = match (a, b) {
        (Scalar::Null, _) | (_, Scalar::Null) => return Ok(Scalar::Null),
        (Scalar::Bool(x), Scalar::Bool(y)) => x.cmp(y),
        (Scalar::Int(x), Scalar::Int(y)) => x.cmp(y),
        (Scalar::Float(x), Scalar::Float(y)) => float_cmp(*x, *y),
        (Scalar::Int(x), Scalar::Float(y)) => float_cmp(*x as f64, *y),
        (Scalar::Float(x), Scalar::Int(y)) => float_cmp(*x, *y as f64),
        (Scalar::Text(x), Scalar::Text(y)) => x.as_bytes().cmp(y.as_bytes()),
        (Scalar::Timestamp(x), Scalar::Timestamp(y)) => x.cmp(y),
        (Scalar::Date(x), Scalar::Date(y)) => x.cmp(y),
        // A date compares against a timestamp at its midnight (PG's
        // date→timestamp promotion).
        (Scalar::Date(x), Scalar::Timestamp(y)) => {
            (i128::from(*x) * 86_400_000_000).cmp(&i128::from(*y))
        }
        (Scalar::Timestamp(x), Scalar::Date(y)) => {
            i128::from(*x).cmp(&(i128::from(*y) * 86_400_000_000))
        }
        _ => return Err(ScalarError::Type { func: "compare", arg: 1 }),
    };
    let hit = match op {
        "=" => ord == Ordering::Equal,
        "<>" | "!=" => ord != Ordering::Equal,
        "<" => ord == Ordering::Less,
        "<=" => ord != Ordering::Greater,
        ">" => ord == Ordering::Greater,
        ">=" => ord != Ordering::Less,
        _ => return Err(ScalarError::Type { func: "compare", arg: 0 }),
    };
    Ok(Scalar::Bool(hit))
}

/// PG's boolean input vocabulary (`boolin`): case-insensitive,
/// whitespace-trimmed `t/f true/false y/n yes/no on/off 1/0`.
/// Anything else is a cast error (the caller reports it by name).
/// # Examples
///
/// ```
/// use kevy_scalar::parse_pg_bool;
/// // PG's accepted spellings, case-folded.
/// assert_eq!(parse_pg_bool("t"), Some(true));
/// assert_eq!(parse_pg_bool("TRUE"), Some(true));
/// assert_eq!(parse_pg_bool("no"), Some(false));
/// // Anything else is None, so a caller cannot read a typo as false.
/// assert_eq!(parse_pg_bool("maybe"), None);
/// ```
pub fn parse_pg_bool(text: &str) -> Option<bool> {
    match text.trim().to_ascii_lowercase().as_str() {
        "t" | "true" | "y" | "yes" | "on" | "1" => Some(true),
        "f" | "false" | "n" | "no" | "off" | "0" => Some(false),
        _ => None,
    }
}

/// PG's float order: NaN equals NaN and sorts after every number;
/// otherwise IEEE order, so -0 equals 0.
fn float_cmp(x: f64, y: f64) -> core::cmp::Ordering {
    use core::cmp::Ordering;
    match (x.is_nan(), y.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => x.partial_cmp(&y).expect("neither is NaN"),
    }
}
