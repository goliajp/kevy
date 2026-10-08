//! `XDELEX key [KEEPREF | DELREF | ACKED] IDS n id…` and `XACKDEL key
//! group [KEEPREF | DELREF | ACKED] IDS n id…`: one code per ID. Recorded
//! as the `XACK`s of the references they dropped, then the `XDEL` of what
//! they deleted — frames every reader of the log already takes.
//!
//! The options are read before the key; the IDs only once the key (and
//! the group) turn out to be there.

use core::ops::Range;

use kevy_resp::{ArgvView, encode_array_len, encode_error, encode_integer};
use kevy_store::{DroppedRef, Store, StoreError, StreamId, TrimRefs, parse_explicit_id};

use super::opts::{BAD_ID, refs_word};
use crate::Effect;
use crate::args::arg_i64;
use crate::reply::{ERR_SYNTAX, store_err, wrong_args};

pub(super) fn cmd_xdelex<A: ArgvView + ?Sized>(
    store: &mut Store,
    args: &A,
    out: &mut Vec<u8>,
) -> Effect {
    run(store, args, out, None)
}

pub(super) fn cmd_xackdel<A: ArgvView + ?Sized>(
    store: &mut Store,
    args: &A,
    out: &mut Vec<u8>,
) -> Effect {
    if args.len() < 6 {
        wrong_args(out, "xackdel");
        return Effect::Unchanged;
    }
    run(store, args, out, Some(&args[2]))
}

fn run<A: ArgvView + ?Sized>(
    store: &mut Store,
    args: &A,
    out: &mut Vec<u8>,
    group: Option<&[u8]>,
) -> Effect {
    if args.len() < 5 {
        wrong_args(out, "xdelex");
        return Effect::Unchanged;
    }
    let Some((refs, ids)) = prepare(store, args, out, group) else { return Effect::Unchanged };
    let key = &args[1];
    encode_array_len(out, ids.len() as i64);
    let (mut deleted, mut at) = (Vec::new(), 0);
    let mut emit = |c: i64| {
        if c == 1 {
            deleted.push(ids[at]);
        }
        at += 1;
        encode_integer(out, c);
    };
    let dropped = match group {
        None => store.xdelex(key, &ids, refs, &mut emit),
        Some(g) => store.xackdel(key, g, &ids, refs, &mut emit),
    };
    match dropped {
        Ok(dropped) => record(key, &dropped, &deleted),
        Err(e) => refuse(out, e),
    }
}

/// The condition and the IDs, or `None` with the reply written: a
/// refusal, or `-1` for each ID when the key (or the group) is not there.
fn prepare<A: ArgvView + ?Sized>(
    store: &mut Store,
    args: &A,
    out: &mut Vec<u8>,
    group: Option<&[u8]>,
) -> Option<(TrimRefs, Vec<StreamId>)> {
    let key = &args[1];
    let (refs, idx) = match parse(args, if group.is_some() { 3 } else { 2 }) {
        Ok(p) => p,
        Err(e) => {
            encode_error(out, e);
            return None;
        }
    };
    let there = match store.type_of(key) {
        "none" => false,
        "stream" => group.is_none_or(|g| {
            store.stream_view(key).ok().flatten().is_some_and(|s| s.group(g).is_some())
        }),
        _ => {
            refuse(out, StoreError::WrongType);
            return None;
        }
    };
    if !there {
        encode_array_len(out, idx.len() as i64);
        idx.for_each(|_| encode_integer(out, -1));
        return None;
    }
    match idx.map(|i| parse_explicit_id(&args[i])).collect::<Result<Vec<_>, _>>() {
        Ok(ids) => Some((refs, ids)),
        Err(_) => {
            encode_error(out, BAD_ID);
            None
        }
    }
}

fn refuse(out: &mut Vec<u8>, e: StoreError) -> Effect {
    store_err(out, e);
    Effect::Unchanged
}

/// `[KEEPREF | DELREF | ACKED]` and `IDS n id…`, in either order, from
/// argument `from`: the condition and where the IDs are.
fn parse<A: ArgvView + ?Sized>(
    args: &A,
    from: usize,
) -> Result<(TrimRefs, Range<usize>), &'static str> {
    let (mut refs, mut ids) = (None, None);
    let mut i = from;
    while i < args.len() {
        if let Some(r) = refs_word(&args[i]) {
            if refs.replace(r).is_some() {
                return Err(ERR_SYNTAX);
            }
            i += 1;
        } else if args[i].eq_ignore_ascii_case(b"IDS") && ids.is_none() {
            let n = args
                .get(i + 1)
                .and_then(arg_i64)
                .filter(|&n| n > 0)
                .ok_or("ERR Number of IDs must be a positive integer")?;
            let end = (i + 2).checked_add(n as usize).filter(|&e| e <= args.len());
            let end = end.ok_or("ERR The `numids` parameter must match the number of arguments")?;
            ids = Some(i + 2..end);
            i = end;
        } else {
            return Err(ERR_SYNTAX);
        }
    }
    Ok((refs.unwrap_or_default(), ids.ok_or(ERR_SYNTAX)?))
}

/// The `XACK`s of the dropped references, one per group in the order the
/// groups first appear, then the `XDEL` of the deleted entries.
fn record(key: &[u8], dropped: &[DroppedRef], deleted: &[StreamId]) -> Effect {
    let mut frames: Vec<Vec<Vec<u8>>> = Vec::new();
    let mut groups: Vec<&[u8]> = Vec::new();
    for (g, _) in dropped {
        if !groups.contains(&g.as_slice()) {
            groups.push(g);
        }
    }
    for g in groups {
        let mut f = vec![b"XACK".to_vec(), key.to_vec(), g.to_vec()];
        f.extend(dropped.iter().filter(|d| d.0 == g).map(|d| d.1.encode()));
        frames.push(f);
    }
    if !deleted.is_empty() {
        let mut f = vec![b"XDEL".to_vec(), key.to_vec()];
        f.extend(deleted.iter().map(|id| id.encode()));
        frames.push(f);
    }
    match frames.len() {
        0 => Effect::Unchanged,
        1 => Effect::Record(frames.remove(0)),
        _ => Effect::Records(frames),
    }
}
