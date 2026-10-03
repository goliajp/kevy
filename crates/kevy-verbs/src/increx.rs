//! `INCREX key [BYINT n | BYFLOAT f] [SATURATE] [LBOUND low] [UBOUND high]
//! [EX s | PX ms | EXAT ts | PXAT ms-ts | PERSIST] [ENX]`: an increment
//! kept inside bounds, the deadline set in the same call. Recorded as the
//! `SET` it amounts to, or the `DEL` when its deadline had passed — forms
//! every reader of the log already knows.
//!
//! The increment is read where it stands among the options; the bounds,
//! read as its kind, and the deadline only once all are in.

use kevy_num::LongDouble;
use kevy_resp::{ArgvView, encode_array_len, encode_bulk, encode_error, encode_integer};
use kevy_store::{Increx, IncrexBounds, IncrexTtl, IncrexWrite, Store};

use crate::Effect;
use crate::args::{arg_i64, upper_verb};
use crate::reply::{ERR_SYNTAX, store_err, wrong_args};
use crate::set_options::{Deadline, Ttl, deadline, now_ms};

const ERR_BY_INT: &str = "ERR Increment is not an integer or out of range";
const ERR_BY_FLOAT: &str = "ERR Increment is not a valid float";
const ERR_BY_INF: &str = "ERR BYFLOAT increment cannot be Infinity";
const ERR_ORDER: &str = "ERR LBOUND can't be greater than UBOUND";
const ERR_ENX: &str = "ERR ENX flag requires an expiration";

#[derive(Clone, Copy)]
enum Step {
    Int(i64),
    Float(LongDouble),
}

struct Opts<'a> {
    step: Option<Step>,
    saturate: bool,
    low: Option<&'a [u8]>,
    high: Option<&'a [u8]>,
    /// `Clear` while none was given.
    ttl: Ttl<'a>,
    enx: bool,
}

/// The call, its options read and checked.
enum Plan {
    Int(i64, IncrexBounds<i64>, IncrexTtl),
    Float(LongDouble, IncrexBounds<LongDouble>, IncrexTtl),
}

pub(crate) fn increx<A: ArgvView + ?Sized>(
    store: &mut Store,
    args: &A,
    out: &mut Vec<u8>,
) -> Effect {
    if args.len() < 2 {
        wrong_args(out, "increx");
        return Effect::Unchanged;
    }
    let plan = match plan(args) {
        Ok(p) => p,
        Err(e) => {
            encode_error(out, &e);
            return Effect::Unchanged;
        }
    };
    let key = &args[1];
    let done = match plan {
        Plan::Int(by, bounds, ttl) => store.increx_int(key, by, bounds, ttl).map(|r| {
            encode_array_len(out, 2);
            encode_integer(out, r.value);
            encode_integer(out, r.step);
            (r.value.to_string().into_bytes(), r.write)
        }),
        Plan::Float(by, bounds, ttl) => store.increx_float(key, by, bounds, ttl).map(|r| {
            let Increx { value, step, write, .. } = r;
            encode_array_len(out, 2);
            encode_bulk(out, &value);
            encode_bulk(out, &step);
            (value, write)
        }),
    };
    match done {
        Ok((value, write)) => record(key, value, write),
        Err(e) => {
            store_err(out, e);
            Effect::Unchanged
        }
    }
}

/// The increment first, then the bounds as its kind, then the deadline.
fn plan<A: ArgvView + ?Sized>(args: &A) -> Result<Plan, String> {
    let o = parse(args)?;
    Ok(match o.step.unwrap_or(Step::Int(1)) {
        Step::Int(by) => {
            let bounds = int_bounds(&o)?;
            Plan::Int(by, bounds, ttl(&o)?)
        }
        Step::Float(by) => {
            let bounds = float_bounds(&o)?;
            Plan::Float(by, bounds, ttl(&o)?)
        }
    })
}

/// The options, read left to right: a repeat, a missing value or two
/// deadlines are a syntax error, and so is an unknown word — after the
/// increment, if it came first.
fn parse<A: ArgvView + ?Sized>(args: &A) -> Result<Opts<'_>, String> {
    let mut o =
        Opts { step: None, saturate: false, low: None, high: None, ttl: Ttl::Clear, enx: false };
    let mut i = 2;
    while i < args.len() {
        let mut buf = [0u8; 32];
        let word = upper_verb(&args[i], &mut buf);
        let no_ttl = matches!(o.ttl, Ttl::Clear);
        match word {
            b"SATURATE" if !o.saturate => o.saturate = true,
            b"ENX" if !o.enx && !matches!(o.ttl, Ttl::Persist) => o.enx = true,
            b"PERSIST" if no_ttl && !o.enx => o.ttl = Ttl::Persist,
            _ => {
                let v = args.get(i + 1).ok_or(ERR_SYNTAX)?;
                match word {
                    b"BYINT" if o.step.is_none() => {
                        o.step = Some(Step::Int(arg_i64(v).ok_or(ERR_BY_INT)?));
                    }
                    b"BYFLOAT" if o.step.is_none() => o.step = Some(Step::Float(increment(v)?)),
                    b"LBOUND" if o.low.is_none() => o.low = Some(v),
                    b"UBOUND" if o.high.is_none() => o.high = Some(v),
                    b"EX" if no_ttl => o.ttl = Ttl::Ex(v),
                    b"PX" if no_ttl => o.ttl = Ttl::Px(v),
                    b"EXAT" if no_ttl => o.ttl = Ttl::ExAt(v),
                    b"PXAT" if no_ttl => o.ttl = Ttl::PxAt(v),
                    _ => return Err(ERR_SYNTAX.into()),
                }
                i += 1;
            }
        }
        i += 1;
    }
    Ok(o)
}

fn increment(v: &[u8]) -> Result<LongDouble, &'static str> {
    match LongDouble::parse_exact(v) {
        None => Err(ERR_BY_FLOAT),
        Some(by) if !by.is_finite() => Err(ERR_BY_INF),
        Some(by) => Ok(by),
    }
}

fn int_bounds(o: &Opts<'_>) -> Result<IncrexBounds<i64>, String> {
    let read = |v: Option<&[u8]>, name: &str| {
        v.map(|v| arg_i64(v).ok_or_else(|| format!("ERR {name} is not an integer or out of range")))
            .transpose()
    };
    let (low, high) = (read(o.low, "LBOUND")?, read(o.high, "UBOUND")?);
    if matches!((low, high), (Some(l), Some(h)) if l > h) {
        return Err(ERR_ORDER.into());
    }
    let b = IncrexBounds::new(low, high);
    Ok(if o.saturate { b.saturating() } else { b })
}

fn float_bounds(o: &Opts<'_>) -> Result<IncrexBounds<LongDouble>, String> {
    let read = |v: Option<&[u8]>, name: &str| {
        v.map(|v| {
            LongDouble::parse_exact(v).ok_or_else(|| format!("ERR {name} is not a valid float"))
        })
        .transpose()
    };
    let (low, high) = (read(o.low, "LBOUND")?, read(o.high, "UBOUND")?);
    // a bound not given is the format's finite end, so `UBOUND -inf`
    // alone is below it
    let (l, h) = (low.unwrap_or(-LongDouble::MAX), high.unwrap_or(LongDouble::MAX));
    if l.compare(&h) == Some(core::cmp::Ordering::Greater) {
        return Err(ERR_ORDER.into());
    }
    let b = IncrexBounds::new(low, high);
    Ok(if o.saturate { b.saturating() } else { b })
}

/// The deadline, checked as `SET` checks one, made absolute.
fn ttl(o: &Opts<'_>) -> Result<IncrexTtl, String> {
    let at = match deadline(o.ttl, "increx")? {
        Some(Deadline::At(ms)) => ms,
        Some(Deadline::In(ms)) => now_ms() + ms,
        None if o.enx => return Err(ERR_ENX.into()),
        None if matches!(o.ttl, Ttl::Persist) => return Ok(IncrexTtl::Persist),
        None => return Ok(IncrexTtl::Keep),
    };
    Ok(if o.enx { IncrexTtl::AtIfNone(at) } else { IncrexTtl::At(at) })
}

/// What the call is recorded as.
fn record(key: &[u8], value: Vec<u8>, write: IncrexWrite) -> Effect {
    let set = |tail: &[&[u8]]| {
        let mut r = vec![b"SET".to_vec(), key.to_vec(), value.clone()];
        r.extend(tail.iter().map(|t| t.to_vec()));
        Effect::Record(r)
    };
    match write {
        IncrexWrite::Refused => Effect::Unchanged,
        IncrexWrite::Kept => set(&[b"KEEPTTL"]),
        IncrexWrite::Cleared => set(&[]),
        IncrexWrite::Set(at) => set(&[b"PXAT", at.to_string().as_bytes()]),
        IncrexWrite::Deleted => Effect::Record(vec![b"DEL".to_vec(), key.to_vec()]),
        _ => Effect::Unchanged,
    }
}
