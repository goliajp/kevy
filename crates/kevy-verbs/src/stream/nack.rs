//! `XNACK key group SILENT|FAIL|FATAL IDS numids id… [RETRYCOUNT n]
//! [FORCE]`: pending entries released back to their group. The command
//! reads no clock, so it is recorded as it ran.
//!
//! The key and the group are looked for before any argument is read; the
//! IDs are read last.

use core::ops::Range;

use kevy_resp::{ArgvView, encode_error, encode_integer};
use kevy_store::{NackMode, NackUnpending, Store, parse_explicit_id};

use super::group::no_key_or_group;
use super::opts::BAD_ID;
use crate::Effect;
use crate::args::arg_i64;
use crate::reply::{ERR_NOT_INT, store_err, wrong_args};

struct Opts {
    mode: NackMode,
    ids: Range<usize>,
    retry: Option<u64>,
    unpending: NackUnpending,
}

pub(super) fn cmd_xnack<A: ArgvView + ?Sized>(
    store: &mut Store,
    args: &A,
    out: &mut Vec<u8>,
) -> Effect {
    if args.len() < 7 {
        wrong_args(out, "xnack");
        return Effect::Unchanged;
    }
    let there = match store.type_of(&args[1]) {
        "stream" => store.stream_group_peek(&args[1], &args[2]).is_some(),
        "none" => false,
        _ => {
            store_err(out, kevy_store::StoreError::WrongType);
            return Effect::Unchanged;
        }
    };
    if !there {
        no_key_or_group(out, &args[1], &args[2]);
        return Effect::Unchanged;
    }
    let o = match parse(args) {
        Ok(o) => o,
        Err(e) => {
            encode_error(out, &e);
            return Effect::Unchanged;
        }
    };
    let Ok(ids) = o.ids.map(|i| parse_explicit_id(&args[i])).collect::<Result<Vec<_>, _>>() else {
        encode_error(out, BAD_ID);
        return Effect::Unchanged;
    };
    match store.xnack(&args[1], &args[2], &ids, o.mode, o.retry, o.unpending) {
        Ok(Some(n)) => {
            encode_integer(out, n as i64);
            if n > 0 { Effect::Write } else { Effect::Unchanged }
        }
        // looked for above, and nothing ran in between
        Ok(None) => {
            no_key_or_group(out, &args[1], &args[2]);
            Effect::Unchanged
        }
        Err(e) => {
            store_err(out, e);
            Effect::Unchanged
        }
    }
}

/// The mode at argument 3, then `IDS`, `RETRYCOUNT` and `FORCE` in any
/// order, a repeated one the last word.
fn parse<A: ArgvView + ?Sized>(args: &A) -> Result<Opts, String> {
    let mode = [
        (&b"SILENT"[..], NackMode::Silent),
        (b"FAIL", NackMode::Fail),
        (b"FATAL", NackMode::Fatal),
    ]
    .into_iter()
    .find(|(w, _)| args[3].eq_ignore_ascii_case(w))
    .map(|(_, m)| m)
    .ok_or("ERR mode must be SILENT, FAIL, or FATAL")?;
    let (mut ids, mut retry, mut unpending) = (None, None, NackUnpending::Skip);
    let mut i = 4;
    while i < args.len() {
        let a = &args[i];
        if a.eq_ignore_ascii_case(b"IDS") {
            let n = args
                .get(i + 1)
                .and_then(arg_i64)
                .filter(|&n| n > 0)
                .ok_or("ERR numids must be a positive integer")?;
            let end = (i + 2).checked_add(n as usize).filter(|&e| e <= args.len());
            let end = end.ok_or("ERR number of IDs doesn't match numids")?;
            ids = Some(i + 2..end);
            i = end;
        } else if a.eq_ignore_ascii_case(b"RETRYCOUNT") && i + 1 < args.len() {
            let n = arg_i64(&args[i + 1]).ok_or(ERR_NOT_INT)?;
            retry =
                Some(u64::try_from(n).map_err(|_| "ERR Invalid RETRYCOUNT value, must be >= 0")?);
            i += 2;
        } else if a.eq_ignore_ascii_case(b"FORCE") {
            unpending = NackUnpending::Release;
            i += 1;
        } else {
            return Err(format!("ERR Unrecognized XNACK option '{}'", String::from_utf8_lossy(a)));
        }
    }
    let ids = ids.ok_or("ERR syntax error, expected IDS keyword")?;
    Ok(Opts { mode, ids, retry, unpending })
}
