//! `DELEX key [IFEQ value | IFNE value | IFDEQ digest | IFDNE digest]`:
//! `DEL` of one key, or, with a condition, of a string whose value (or
//! digest) it holds. Recorded as the `DEL` it performed, which every
//! reader of the log already knows.

use kevy_resp::{ArgvView, encode_error, encode_integer};
use kevy_store::{Store, StoreError};

use crate::Effect;
use crate::reply::{store_err, wrong_args};
use crate::set_options::{Cond, met};

const ERR_COND: &str = "ERR Invalid condition. Use IFEQ, IFNE, IFDEQ, or IFDNE";
const ERR_NOT_STRING: &str = "ERR Key should be of string type if conditions are specified";

pub(crate) fn delex<A: ArgvView + ?Sized>(
    store: &mut Store,
    args: &A,
    out: &mut Vec<u8>,
) -> Effect {
    let key = match args.len() {
        2 => {
            let n = store.del(&[&args[1]]);
            encode_integer(out, n as i64);
            return if n > 0 { removed(&args[1]) } else { Effect::Unchanged };
        }
        4 => &args[1],
        _ => {
            wrong_args(out, "delex");
            return Effect::Unchanged;
        }
    };
    let Some(cond) = condition(&args[2], &args[3]) else {
        encode_error(out, ERR_COND);
        return Effect::Unchanged;
    };
    let hit = match store.get(key) {
        Ok(None) => Ok(false),
        Ok(Some(v)) => met(cond, true, Some(&v)),
        Err(StoreError::WrongType) => Err(ERR_NOT_STRING),
        Err(e) => {
            store_err(out, e);
            return Effect::Unchanged;
        }
    };
    match hit {
        Ok(true) => {
            store.del(&[key]);
            encode_integer(out, 1);
            removed(key)
        }
        Ok(false) => {
            encode_integer(out, 0);
            Effect::Unchanged
        }
        Err(e) => {
            encode_error(out, e);
            Effect::Unchanged
        }
    }
}

fn condition<'a>(word: &[u8], value: &'a [u8]) -> Option<Cond<'a>> {
    [
        (&b"IFEQ"[..], Cond::Eq(value)),
        (b"IFNE", Cond::Ne(value)),
        (b"IFDEQ", Cond::DigestEq(value)),
        (b"IFDNE", Cond::DigestNe(value)),
    ]
    .into_iter()
    .find(|(w, _)| word.eq_ignore_ascii_case(w))
    .map(|(_, c)| c)
}

/// What a removal is recorded as: the `DEL` of the key.
fn removed(key: &[u8]) -> Effect {
    Effect::Record(vec![b"DEL".to_vec(), key.to_vec()])
}
