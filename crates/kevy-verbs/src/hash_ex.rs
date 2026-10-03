//! The Redis 8 hash commands that read or write fields together with
//! their TTLs: `HGETDEL`, `HGETEX` and `HSETEX`. Each is recorded in the
//! forms an older reader of the log already takes — `HDEL`, `HSET`,
//! `HPEXPIREAT`, `HPERSIST`.
//!
//! `HGETDEL` and `HGETEX` judge the key's type before their options;
//! `HSETEX` reads its options first.

use core::ops::Range;

use kevy_resp::{
    ArgvView, encode_array_len, encode_bulk, encode_error, encode_integer, encode_null_bulk,
};
use kevy_store::{HExpireCond, Store, StoreError};

use crate::Effect;
use crate::args::{arg_i64, upper_verb};
use crate::hash_ttl::{Time, deadline, reader_tail};
use crate::reply::{ERR_NOT_INT, store_err, wrong_args};

/// What becomes of the named fields' TTLs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldTtl {
    Untouched,
    Keep,
    Persist,
    At { at: u64, now: u64 },
}

struct Opts {
    ttl: FieldTtl,
    /// `Some(true)` for `FNX`, `Some(false)` for `FXX`.
    absent: Option<bool>,
    /// The fields (`HGETEX`) or field-value pairs (`HSETEX`).
    fields: Range<usize>,
}

pub(crate) fn exec<A: ArgvView + ?Sized>(
    cmd: &[u8],
    store: &mut Store,
    args: &A,
    out: &mut Vec<u8>,
) -> Option<Effect> {
    Some(match cmd {
        b"HGETDEL" => hgetdel(store, args, out),
        b"HGETEX" => hgetex(store, args, out),
        b"HSETEX" => hsetex(store, args, out),
        _ => return None,
    })
}

/// The options from argument 2 on, read left to right; `set` is `HSETEX`,
/// which takes `FNX | FXX` and `KEEPTTL` where `HGETEX` takes `PERSIST`.
fn parse<A: ArgvView + ?Sized>(args: &A, set: bool, name: &str) -> Result<Opts, String> {
    let only_ttl = if set {
        "ERR Only one of EX, PX, EXAT, PXAT or KEEPTTL arguments can be specified"
    } else {
        "ERR Only one of EX, PX, EXAT, PXAT or PERSIST arguments can be specified"
    };
    let (mut ttl, mut absent, mut fields) = (None, None, None);
    let mut i = 2;
    while i < args.len() {
        let mut buf = [0u8; 32];
        let word = upper_verb(&args[i], &mut buf);
        i += 1;
        if let Some(time) = time_of(word) {
            if ttl.is_some() {
                return Err(only_ttl.into());
            }
            ttl = Some(timed(args.get(i), time, name)?);
            i += 1;
            continue;
        }
        match word {
            b"FNX" | b"FXX" if set => {
                if absent.replace(word == b"FNX").is_some() {
                    return Err("ERR Only one of FXX or FNX arguments can be specified".into());
                }
            }
            b"KEEPTTL" if set => take(&mut ttl, FieldTtl::Keep, only_ttl)?,
            b"PERSIST" if !set => take(&mut ttl, FieldTtl::Persist, only_ttl)?,
            b"FIELDS" if fields.is_some() => {
                return Err("ERR FIELDS keyword specified multiple times".into());
            }
            b"FIELDS" if i == args.len() => {
                return Err(format!("ERR wrong number of arguments for '{name}' command"));
            }
            b"FIELDS" => {
                let block = fields_block(args, i, set)?;
                i = block.end;
                fields = Some(block);
            }
            _ => {
                let a = String::from_utf8_lossy(&args[i - 1]);
                return Err(format!("ERR unknown argument: {a}"));
            }
        }
    }
    let fields =
        fields.ok_or("ERR Mandatory argument FIELDS is missing or not at the right position")?;
    Ok(Opts { ttl: ttl.unwrap_or(FieldTtl::Untouched), absent, fields })
}

/// The deadline the value after `EX` / `PX` / `EXAT` / `PXAT` names.
fn timed(raw: Option<&[u8]>, time: Time, name: &str) -> Result<FieldTtl, String> {
    let raw = raw.ok_or("ERR missing expire time")?;
    let (at, now) = deadline(arg_i64(raw).ok_or(ERR_NOT_INT)?, time, name)?;
    Ok(FieldTtl::At { at, now })
}

/// `t` into `slot`, refused when an option of its group came first.
fn take(slot: &mut Option<FieldTtl>, t: FieldTtl, refusal: &str) -> Result<(), String> {
    match slot.replace(t) {
        Some(_) => Err(refusal.into()),
        None => Ok(()),
    }
}

fn time_of(word: &[u8]) -> Option<Time> {
    let (secs, relative) = match word {
        b"EX" => (true, true),
        b"PX" => (false, true),
        b"EXAT" => (true, false),
        b"PXAT" => (false, false),
        _ => return None,
    };
    Some(Time { secs, relative })
}

/// `numfields` at `at`, then that many fields (or pairs): where they are.
fn fields_block<A: ArgvView + ?Sized>(
    args: &A,
    at: usize,
    pairs: bool,
) -> Result<Range<usize>, &'static str> {
    let n = args
        .get(at)
        .and_then(arg_i64)
        .filter(|n| (1..=i64::from(i32::MAX)).contains(n))
        .ok_or("ERR invalid number of fields")? as usize;
    let end = at + 1 + if pairs { 2 * n } else { n };
    if end > args.len() {
        return Err("ERR wrong number of arguments");
    }
    Ok(at + 1..end)
}

/// Each field's value in order, `then` run on each one present right
/// after it is read. A refusal replaces the whole reply.
fn read_each<A: ArgvView + ?Sized>(
    store: &mut Store,
    args: &A,
    idx: Range<usize>,
    out: &mut Vec<u8>,
    mut then: impl FnMut(&mut Store, &[u8]) -> Result<(), StoreError>,
) -> bool {
    let (start, key) = (out.len(), &args[1]);
    encode_array_len(out, idx.len() as i64);
    for i in idx {
        let f = &args[i];
        let done = match store.hget(key, f) {
            Ok(Some(v)) => {
                encode_bulk(out, v);
                then(store, f)
            }
            Ok(None) => {
                encode_null_bulk(out);
                Ok(())
            }
            Err(e) => Err(e),
        };
        if let Err(e) = done {
            out.truncate(start);
            store_err(out, e);
            return false;
        }
    }
    true
}

/// `HGETDEL key FIELDS n field…`: each value, each field removed as it is
/// read, so one named twice answers nil the second time.
fn hgetdel<A: ArgvView + ?Sized>(store: &mut Store, args: &A, out: &mut Vec<u8>) -> Effect {
    if args.len() < 5 {
        wrong_args(out, "hgetdel");
        return Effect::Unchanged;
    }
    let key = &args[1];
    if let Err(e) = store.hlen(key) {
        store_err(out, e);
        return Effect::Unchanged;
    }
    let idx = match reader_tail(args) {
        Ok(idx) => idx,
        Err(e) => {
            encode_error(out, e);
            return Effect::Unchanged;
        }
    };
    let mut gone = Vec::new();
    read_each(store, args, idx, out, |store, f| {
        gone.push(f.to_vec());
        store.hdel(key, &[f]).map(drop)
    });
    if gone.is_empty() { Effect::Unchanged } else { Effect::Record(hdel_frame(key, &gone)) }
}

/// `HGETEX key [EX s | PX ms | EXAT ts | PXAT ms-ts | PERSIST] FIELDS n
/// field…`: each value, its field's TTL set (or removed) right after.
fn hgetex<A: ArgvView + ?Sized>(store: &mut Store, args: &A, out: &mut Vec<u8>) -> Effect {
    if args.len() < 5 {
        wrong_args(out, "hgetex");
        return Effect::Unchanged;
    }
    let key = &args[1];
    if let Err(e) = store.hlen(key) {
        store_err(out, e);
        return Effect::Unchanged;
    }
    let o = match parse(args, false, "hgetex") {
        Ok(o) => o,
        Err(e) => {
            encode_error(out, &e);
            return Effect::Unchanged;
        }
    };
    let (mut hit, mut deleted) = (Vec::new(), false);
    read_each(store, args, o.fields.clone(), out, |store, f| {
        let mut code = 0;
        match o.ttl {
            FieldTtl::At { at, now } => {
                store.hexpire_as_of_each(key, &[f], at, now, HExpireCond::Always, |c| code = c)?
            }
            FieldTtl::Persist => store.hpersist_each(key, &[f], |c| code = c)?,
            FieldTtl::Untouched | FieldTtl::Keep => {}
        }
        deleted |= code == 2;
        if code == 1 || code == 2 {
            hit.push(f.to_vec());
        }
        Ok(())
    });
    match o.ttl {
        _ if hit.is_empty() => Effect::Unchanged,
        _ if deleted => Effect::Record(hdel_frame(key, &hit)),
        FieldTtl::At { at, .. } => Effect::Record(fields_frame(b"HPEXPIREAT", key, Some(at), &hit)),
        _ => Effect::Record(fields_frame(b"HPERSIST", key, None, &hit)),
    }
}

/// `HSETEX key [FNX | FXX] [EX s | PX ms | EXAT ts | PXAT ms-ts | KEEPTTL]
/// FIELDS n field value…`: `1` when the fields were written, `0` when
/// `FNX` / `FXX` stopped it. Without an option the fields lose their TTLs,
/// as with `HSET`.
fn hsetex<A: ArgvView + ?Sized>(store: &mut Store, args: &A, out: &mut Vec<u8>) -> Effect {
    if args.len() < 6 {
        wrong_args(out, "hsetex");
        return Effect::Unchanged;
    }
    let o = match parse(args, true, "hsetex") {
        Ok(o) => o,
        Err(e) => {
            encode_error(out, &e);
            return Effect::Unchanged;
        }
    };
    let key = &args[1];
    let pairs: Vec<(&[u8], &[u8])> =
        o.fields.clone().step_by(2).map(|i| (&args[i], &args[i + 1])).collect();
    let mut deleted = false;
    let done = allowed(store, key, &pairs, o.absent).and_then(|go| {
        if !go {
            return Ok(false);
        }
        let fields: Vec<&[u8]> = pairs.iter().map(|p| p.0).collect();
        match o.ttl {
            FieldTtl::Keep => store.hset_keep_ttl(key, &pairs).map(drop)?,
            _ => store.hset(key, &pairs).map(drop)?,
        }
        if let FieldTtl::At { at, now } = o.ttl {
            // each field was just written: 1, or 2 when the deadline had passed
            let cond = HExpireCond::Always;
            store.hexpire_as_of_each(key, &fields, at, now, cond, |c| deleted |= c == 2)?;
        }
        Ok(true)
    });
    match done {
        Ok(go) => encode_integer(out, i64::from(go)),
        Err(e) => store_err(out, e),
    }
    match done {
        Ok(true) => record_hsetex(store, key, &pairs, o.ttl, deleted),
        _ => Effect::Unchanged,
    }
}

/// Whether `FNX` / `FXX` let the write happen — every field absent, or
/// every one present — the key's type judged first.
fn allowed(
    store: &mut Store,
    key: &[u8],
    pairs: &[(&[u8], &[u8])],
    absent: Option<bool>,
) -> Result<bool, StoreError> {
    store.hlen(key)?;
    let Some(absent) = absent else { return Ok(true) };
    for (f, _) in pairs {
        if store.hexists(key, f)? == absent {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The `HSET`, then the deadlines it set or the fields kept; just the
/// `HDEL` when its deadline had passed and took the fields again.
fn record_hsetex(
    store: &Store,
    key: &[u8],
    pairs: &[(&[u8], &[u8])],
    ttl: FieldTtl,
    deleted: bool,
) -> Effect {
    let fields: Vec<Vec<u8>> = pairs.iter().map(|p| p.0.to_vec()).collect();
    if deleted {
        return Effect::Record(hdel_frame(key, &fields));
    }
    let mut hset = vec![b"HSET".to_vec(), key.to_vec()];
    for (f, v) in pairs {
        hset.extend([f.to_vec(), v.to_vec()]);
    }
    let mut frames = vec![hset];
    match ttl {
        FieldTtl::At { at, .. } => frames.push(fields_frame(b"HPEXPIREAT", key, Some(at), &fields)),
        FieldTtl::Keep => frames.extend(kept_deadlines(store, key, &fields)),
        FieldTtl::Untouched | FieldTtl::Persist => {}
    }
    match frames.len() {
        1 => Effect::Record(frames.remove(0)),
        _ => Effect::Records(frames),
    }
}

/// `HPEXPIREAT` frames putting back the deadlines kept fields have, one per
/// deadline: replayed, the `HSET` before them clears them.
fn kept_deadlines(store: &Store, key: &[u8], fields: &[Vec<u8>]) -> Vec<Vec<Vec<u8>>> {
    let names: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
    let mut kept: Vec<(u64, &[u8])> = names
        .iter()
        .zip(store.hash_field_deadlines(key, &names))
        .filter_map(|(f, d)| Some((d?, *f)))
        .collect();
    kept.sort_by_key(|k| k.0);
    kept.chunk_by(|a, b| a.0 == b.0)
        .map(|run| {
            let fs: Vec<Vec<u8>> = run.iter().map(|k| k.1.to_vec()).collect();
            fields_frame(b"HPEXPIREAT", key, Some(run[0].0), &fs)
        })
        .collect()
}

/// `verb key [at] FIELDS n field…`.
fn fields_frame(verb: &[u8], key: &[u8], at: Option<u64>, fields: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut f = vec![verb.to_vec(), key.to_vec()];
    f.extend(at.map(|at| at.to_string().into_bytes()));
    f.extend([b"FIELDS".to_vec(), fields.len().to_string().into_bytes()]);
    f.extend(fields.iter().cloned());
    f
}

fn hdel_frame(key: &[u8], fields: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut f = vec![b"HDEL".to_vec(), key.to_vec()];
    f.extend(fields.iter().cloned());
    f
}
