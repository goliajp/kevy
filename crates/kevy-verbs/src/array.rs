//! The array commands that write: `ARSET`, `ARMSET`, `ARDEL`,
//! `ARDELRANGE`, `ARINSERT`, `ARRING`, `ARSEEK`. The reads are in
//! `array_read`; the index grammar and the reply forms both use are here.
//!
//! Every argument is checked before the key's type (`ARINSERT` takes no
//! argument but its values), and a write whose indices would run past
//! [`kevy_store::ARRAY_MAX_INDEX`] is refused whole.

use kevy_resp::{ArgvView, encode_bulk, encode_error, encode_integer};
use kevy_store::{ARRAY_MAX_INDEX, Store, StoreError};

use crate::args::{arg_i64, rest_borrowed};
use crate::reply::{store_err, wrong_args};
use crate::{Effect, changed};

pub(crate) const INVALID_INDEX: &str = "ERR invalid array index";

/// An index as Redis reads one: a strict decimal `i64` when it is one
/// (negative refused), otherwise C's `strtoull` (leading blanks, one sign,
/// `-N` wrapping to `2^64 - N`, nothing after the digits, no overflow).
/// `u64::MAX` comes back as is; most commands then refuse it.
pub(crate) fn parse_index(b: &[u8]) -> Option<u64> {
    // digits alone: both readings give the decimal value, or refuse it
    // past u64
    if !b.is_empty() && b.len() <= 20 && b.iter().all(u8::is_ascii_digit) {
        return b
            .iter()
            .try_fold(0u64, |n, &d| n.checked_mul(10)?.checked_add(u64::from(d - b'0')));
    }
    if let Some(n) = arg_i64(b) {
        return u64::try_from(n).ok();
    }
    // C's isspace, which unlike trim_ascii counts the vertical tab
    let blank = b.iter().take_while(|c| b" \t\n\x0b\x0c\r".contains(c)).count();
    let s = &b[blank..];
    let (neg, digits) = match s.split_first() {
        Some((b'-', d)) => (true, d),
        Some((b'+', d)) => (false, d),
        _ => (false, s),
    };
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let n: u64 = std::str::from_utf8(digits).ok()?.parse().ok()?;
    Some(if neg { n.wrapping_neg() } else { n })
}

/// [`parse_index`] for a position that must hold a value: `u64::MAX`
/// refused.
pub(crate) fn index(b: &[u8]) -> Option<u64> {
    parse_index(b).filter(|&i| i <= ARRAY_MAX_INDEX)
}

/// A `u64` reply: an integer while it fits an `i64`, the decimal as a bulk
/// string past that.
pub(crate) fn emit_u64(out: &mut Vec<u8>, n: u64) {
    match i64::try_from(n) {
        Ok(n) => encode_integer(out, n),
        Err(_) => encode_bulk(out, n.to_string().as_bytes()),
    }
}

/// `f` over the values `args[from..]`; a single value, the common write,
/// is passed without building a list.
fn with_values<A: ArgvView + ?Sized, R>(args: &A, from: usize, f: impl FnOnce(&[&[u8]]) -> R) -> R {
    if args.len() == from + 1 { f(&[&args[from]]) } else { f(&rest_borrowed(args, from)) }
}

/// Indices `args[from..]`, every one checked; `None` at the first bad one.
fn indices<A: ArgvView + ?Sized>(args: &A, from: usize, step: usize) -> Option<Vec<u64>> {
    (from..args.len()).step_by(step).map(|i| index(&args[i])).collect()
}

/// One command of this group; `None` = not in the group.
pub(crate) fn exec<A: ArgvView + ?Sized>(
    cmd: &[u8],
    store: &mut Store,
    args: &A,
    out: &mut Vec<u8>,
) -> Option<Effect> {
    let (name, min, pairs) = match cmd {
        b"ARSET" => ("arset", 4, false),
        b"ARMSET" => ("armset", 4, true),
        b"ARDEL" => ("ardel", 3, false),
        b"ARDELRANGE" => ("ardelrange", 4, true),
        b"ARINSERT" => ("arinsert", 3, false),
        b"ARRING" => ("arring", 4, false),
        b"ARSEEK" => ("arseek", 3, false),
        _ => return None,
    };
    let n = args.len();
    if n < min || (pairs && !n.is_multiple_of(2)) || (cmd == b"ARSEEK" && n != 3) {
        wrong_args(out, name);
        return Some(Effect::Unchanged);
    }
    let done = match cmd {
        b"ARSET" => arset(store, args),
        b"ARMSET" => armset(store, args),
        b"ARDEL" => ardel(store, args),
        b"ARDELRANGE" => ardelrange(store, args),
        b"ARINSERT" => arinsert(store, args),
        b"ARRING" => arring(store, args),
        _ => arseek(store, args),
    };
    Some(match done {
        Ok((reply, effect)) => {
            emit_u64(out, reply);
            effect
        }
        Err(Refused::Store(e)) => {
            store_err(out, e);
            Effect::Unchanged
        }
        Err(Refused::Arg(msg)) => {
            encode_error(out, msg);
            Effect::Unchanged
        }
    })
}

/// Why a command wrote nothing.
enum Refused {
    Arg(&'static str),
    Store(StoreError),
}

impl From<StoreError> for Refused {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

/// The reply number and what the command did.
type Done = Result<(u64, Effect), Refused>;

fn arset<A: ArgvView + ?Sized>(store: &mut Store, args: &A) -> Done {
    let start = index(&args[2]).ok_or(Refused::Arg(INVALID_INDEX))?;
    with_values(args, 3, |vals| {
        if start.checked_add(vals.len() as u64 - 1).is_none_or(|end| end > ARRAY_MAX_INDEX) {
            return Err(Refused::Arg("ERR array index overflow"));
        }
        Ok((store.arset(&args[1], start, vals)?, Effect::Write))
    })
}

fn armset<A: ArgvView + ?Sized>(store: &mut Store, args: &A) -> Done {
    let at = indices(args, 2, 2).ok_or(Refused::Arg(INVALID_INDEX))?;
    let pairs: Vec<(u64, &[u8])> =
        at.into_iter().zip((3..args.len()).step_by(2).map(|i| &args[i])).collect();
    Ok((store.armset(&args[1], &pairs)?, Effect::Write))
}

fn ardel<A: ArgvView + ?Sized>(store: &mut Store, args: &A) -> Done {
    let at = indices(args, 2, 1).ok_or(Refused::Arg(INVALID_INDEX))?;
    let gone = store.ardel(&args[1], &at)?;
    Ok((gone, changed(gone > 0)))
}

fn ardelrange<A: ArgvView + ?Sized>(store: &mut Store, args: &A) -> Done {
    let at = indices(args, 2, 1).ok_or(Refused::Arg(INVALID_INDEX))?;
    let spans: Vec<(u64, u64)> = at.as_chunks::<2>().0.iter().map(|&[lo, hi]| (lo, hi)).collect();
    let gone = store.ardelrange(&args[1], &spans)?;
    Ok((gone, changed(gone > 0)))
}

fn arinsert<A: ArgvView + ?Sized>(store: &mut Store, args: &A) -> Done {
    match with_values(args, 2, |vals| store.arinsert(&args[1], vals)) {
        Ok(last) => Ok((last, Effect::Write)),
        Err(StoreError::OutOfRange) => Err(Refused::Arg("ERR insert index overflow")),
        Err(e) => Err(e.into()),
    }
}

fn arring<A: ArgvView + ?Sized>(store: &mut Store, args: &A) -> Done {
    let size = arg_i64(&args[2]).ok_or(Refused::Arg("ERR invalid size"))?;
    let size = u64::try_from(size)
        .ok()
        .filter(|&s| s > 0)
        .ok_or(Refused::Arg("ERR size must be positive"))?;
    Ok((with_values(args, 3, |vals| store.arring(&args[1], size, vals))?, Effect::Write))
}

fn arseek<A: ArgvView + ?Sized>(store: &mut Store, args: &A) -> Done {
    let at = parse_index(&args[2]).ok_or(Refused::Arg(INVALID_INDEX))?;
    let moved = store.arseek(&args[1], at)?;
    Ok((u64::from(moved), changed(moved)))
}

#[cfg(test)]
mod tests {
    use super::parse_index;

    #[test]
    fn indices_read_as_redis_reads_them() {
        let max = u64::MAX;
        for (arg, want) in [
            ("0", Some(0)),
            ("01", Some(1)),
            ("+1", Some(1)),
            ("+0", Some(0)),
            ("00", Some(0)),
            ("-0", Some(0)),
            ("-00", Some(0)),
            (" 1", Some(1)),
            ("\t1", Some(1)),
            ("\x0b1", Some(1)),
            (" +1", Some(1)),
            (" -2", Some(max - 1)),
            ("-02", Some(max - 1)),
            ("-18446744073709551614", Some(2)),
            ("18446744073709551615", Some(max)),
            ("18446744073709551616", None),
            ("99999999999999999999", None),
            ("000000000000000000000001", Some(1)),
            ("9223372036854775808", Some(1 << 63)),
            ("007", Some(7)),
            ("-1", None),
            ("-2", None),
            (" -1", Some(max)),
            ("-01", Some(max)),
            ("1 ", None),
            ("0x1", None),
            ("1e2", None),
            ("", None),
            ("18446744073709551616", None),
        ] {
            assert_eq!(parse_index(arg.as_bytes()), want, "{arg:?}");
        }
    }
}
