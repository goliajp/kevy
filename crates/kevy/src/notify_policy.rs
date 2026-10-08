//! The keyspace events a shared-layer write publishes when they are not
//! its verb on argument 1: none for a write that changed nothing, and for
//! the pops and moves the events of what they did — the end popped, the
//! key it came from, the push before the pop of a move — as Redis names
//! them.

use kevy_resp::ArgvView;
use kevy_rt::NotifyKind;
use kevy_rt::propagation::{Notify, set_notify};
use kevy_store::Store;
use kevy_verbs::Effect;

/// Ask the runtime for this write's events, when not its default. `store`
/// is read after the write, never changed.
#[cold]
pub(crate) fn note<A: ArgvView + ?Sized>(
    cmd: &[u8],
    args: &A,
    effect: &Effect,
    reply: &[u8],
    store: &Store,
    deadline_before: Option<u64>,
) {
    if let Some(n) = events(cmd, args, effect, reply, store, deadline_before) {
        set_notify(n);
    }
}

fn events<A: ArgvView + ?Sized>(
    cmd: &[u8],
    args: &A,
    effect: &Effect,
    reply: &[u8],
    store: &Store,
    deadline_before: Option<u64>,
) -> Option<Notify> {
    // a read is never announced, and no post-write step would take its ask
    if matches!(effect, Effect::Read) {
        return None;
    }
    if reply.first() == Some(&b'-') || matches!(effect, Effect::Unchanged | Effect::Skip) {
        return Some(Notify::Suppress);
    }
    popped(cmd, args, effect)
        .or_else(|| increx(cmd, args, effect, deadline_before))
        .or_else(|| hash_fields(cmd, args, effect))
        .or_else(|| stream_deletes(cmd, args, effect))
        .or_else(|| stream_groups(cmd, args, effect, reply))
        .or_else(|| msetex(cmd, args, effect, store))
        .or_else(|| deadlines(cmd, args, store))
        .or_else(|| written(cmd, args, reply))
}

fn one(class: NotifyKind, event: &'static str, key: &[u8]) -> Option<Notify> {
    Some(Notify::Events(vec![(class, event, key.to_vec())]))
}

/// `INCREX`: the increment, then `expire` for a deadline it set or
/// `persist` for one it removed; only `del` when its deadline had passed.
/// `deadline_before` is the key's deadline before the call, which tells a
/// deadline `ENX` kept from one it set.
fn increx<A: ArgvView + ?Sized>(
    cmd: &[u8],
    args: &A,
    effect: &Effect,
    deadline_before: Option<u64>,
) -> Option<Notify> {
    if cmd != b"INCREX" {
        return None;
    }
    let first = match effect {
        Effect::Record(r) => r,
        Effect::Records(f) => f.first()?,
        _ => return None,
    };
    let key = &args[1];
    if first[0] == b"DEL" {
        return one(NotifyKind::Generic, "del", key);
    }
    // an option value equal to one of these words would have failed to parse
    let has = |w: &[u8]| (2..args.len()).any(|i| args[i].eq_ignore_ascii_case(w));
    let float = has(b"BYFLOAT");
    let mut ev =
        vec![(NotifyKind::String, if float { "incrbyfloat" } else { "incrby" }, key.to_vec())];
    let dated = has(b"EX") || has(b"PX") || has(b"EXAT") || has(b"PXAT");
    if dated && !(has(b"ENX") && deadline_before.is_some()) {
        ev.push((NotifyKind::Generic, "expire", key.to_vec()));
    } else if has(b"PERSIST") && deadline_before.is_some() {
        ev.push((NotifyKind::Generic, "persist", key.to_vec()));
    }
    Some(Notify::Events(ev))
}

/// `HGETDEL`, `HGETEX` and `HSETEX`, read off their records: `HSETEX` is
/// an `hset` first; then each frame is `hdel` for fields removed,
/// `hpersist` for deadlines removed, `hexpire` for deadlines set — except
/// the ones `KEEPTTL` puts back, which announce nothing.
fn hash_fields<A: ArgvView + ?Sized>(cmd: &[u8], args: &A, effect: &Effect) -> Option<Notify> {
    if !matches!(cmd, b"HGETDEL" | b"HGETEX" | b"HSETEX") {
        return None;
    }
    let frames = match effect {
        Effect::Record(f) => core::slice::from_ref(f),
        Effect::Records(f) => f.as_slice(),
        _ => return None,
    };
    let key = &args[1];
    let set = cmd == b"HSETEX";
    let mut ev = Vec::new();
    if set {
        ev.push((NotifyKind::Hash, "hset", key.to_vec()));
    }
    for f in frames {
        let event = match f[0].as_slice() {
            b"HDEL" => "hdel",
            b"HPERSIST" => "hpersist",
            b"HPEXPIREAT" if !(set && keeps_ttl(args)) => "hexpire",
            _ => continue,
        };
        ev.push((NotifyKind::Hash, event, key.to_vec()));
    }
    Some(Notify::Events(ev))
}

/// `XDELEX` / `XACKDEL`: an `xdel` when they deleted entries, nothing
/// when they only dropped references.
fn stream_deletes<A: ArgvView + ?Sized>(cmd: &[u8], args: &A, effect: &Effect) -> Option<Notify> {
    if !matches!(cmd, b"XDELEX" | b"XACKDEL") {
        return None;
    }
    let deleted = match effect {
        Effect::Record(f) => f[0] == b"XDEL",
        Effect::Records(f) => f.iter().any(|f| f[0] == b"XDEL"),
        _ => false,
    };
    if deleted { one(NotifyKind::Stream, "xdel", &args[1]) } else { Some(Notify::Suppress) }
}

/// The stream commands whose events Redis names apart from their verb:
/// `XGROUP`'s by subcommand, a consumer a read or claim made as
/// `xgroup-createconsumer` (and nothing else from them), nothing from
/// `XACK` or an `XDEL` that deleted nothing, and an `xtrim` after the
/// `xadd` of an `XADD` that trimmed.
fn stream_groups<A: ArgvView + ?Sized>(
    cmd: &[u8],
    args: &A,
    effect: &Effect,
    reply: &[u8],
) -> Option<Notify> {
    let made = |key: &[u8]| (NotifyKind::Stream, "xgroup-createconsumer", key.to_vec());
    let events = match cmd {
        b"XGROUP" => {
            let event = match args[1].to_ascii_uppercase().as_slice() {
                b"CREATE" => "xgroup-create",
                b"SETID" => "xgroup-setid",
                b"DESTROY" => "xgroup-destroy",
                b"CREATECONSUMER" => "xgroup-createconsumer",
                b"DELCONSUMER" => "xgroup-delconsumer",
                _ => return Some(Notify::Suppress),
            };
            vec![(NotifyKind::Stream, event, args[2].to_vec())]
        }
        b"XCLAIM" | b"XAUTOCLAIM" => {
            let made_one = kevy_verbs::aof::consumers_made(effect).contains(&true);
            if made_one { vec![made(&args[1])] } else { Vec::new() }
        }
        b"XREADGROUP" => {
            let at = (4..args.len()).find(|&i| args[i].eq_ignore_ascii_case(b"STREAMS"))?;
            let keys = (at + 1..args.len()).take((args.len() - at - 1) / 2);
            let flags = kevy_verbs::aof::consumers_made(effect);
            keys.zip(flags).filter(|k| k.1).map(|k| made(&args[k.0])).collect()
        }
        b"XACK" | b"XNACK" => Vec::new(),
        b"XDEL" if reply == b":0\r\n" => Vec::new(),
        b"XADD" if kevy_verbs::aof::xadd_trimmed(effect) => vec![
            (NotifyKind::Stream, "xadd", args[1].to_vec()),
            (NotifyKind::Stream, "xtrim", args[1].to_vec()),
        ],
        _ => return None,
    };
    Some(if events.is_empty() { Notify::Suppress } else { Notify::Events(events) })
}

/// `MSETEX`, read off the `MSET`, or the `SET` (or `DEL`, for a key a
/// past deadline took) each key is recorded as: per key an `expire` then a
/// `set` when the call gave a deadline, else a `set`; then an `expired`
/// for each key a deadline already past took.
fn msetex<A: ArgvView + ?Sized>(
    cmd: &[u8],
    args: &A,
    effect: &Effect,
    store: &Store,
) -> Option<Notify> {
    if cmd != b"MSETEX" {
        return None;
    }
    // the call's own deadline, not one a key kept
    let dated = kevy_verbs::msetex::parse_msetex(args)
        .is_ok_and(|m| matches!(m.ttl, kevy_verbs::msetex::MsetTtl::At(_)));
    let frames = match effect {
        Effect::Record(f) => core::slice::from_ref(f),
        Effect::Records(f) => f.as_slice(),
        _ => return None,
    };
    let mut ev: Vec<(NotifyKind, &str, Vec<u8>)> = Vec::new();
    let mut gone: Vec<(NotifyKind, &str, Vec<u8>)> = Vec::new();
    for f in frames {
        if f[0] == b"MSET" {
            ev.extend(f[1..].iter().step_by(2).map(|k| (NotifyKind::String, "set", k.clone())));
            continue;
        }
        if f[0] == b"PEXPIREAT" {
            continue; // the deadline of the SET before it
        }
        let key = f[1].clone();
        if dated {
            ev.push((NotifyKind::Generic, "expire", key.clone()));
            // a key named twice expires once
            if !store.is_live(&key) && !gone.iter().any(|g| g.2 == key) {
                gone.push((NotifyKind::Generic, "expired", key.clone()));
            }
        }
        ev.push((NotifyKind::String, "set", key));
    }
    ev.extend(gone);
    Some(Notify::Events(ev))
}

/// Whether an `HSETEX` that ran said `KEEPTTL`: its options, with the
/// field-value block stepped over.
fn keeps_ttl<A: ArgvView + ?Sized>(args: &A) -> bool {
    let mut i = 2;
    while i < args.len() {
        if args[i].eq_ignore_ascii_case(b"FIELDS") {
            let n = kevy_verbs::args::arg_u64(&args[i + 1]).unwrap_or(0) as usize;
            i += 2 + 2 * n;
            continue;
        }
        if args[i].eq_ignore_ascii_case(b"KEEPTTL") {
            return true;
        }
        i += 1;
    }
    false
}

/// The writes that may set a deadline: `expire` after what they wrote, or
/// `del` when the deadline had already passed and the key went.
fn deadlines<A: ArgvView + ?Sized>(cmd: &[u8], args: &A, store: &Store) -> Option<Notify> {
    let key = &args[1];
    let gone = || one(NotifyKind::Generic, "del", key);
    let set_and = |expire: bool| {
        let mut ev = vec![(NotifyKind::String, "set", key.to_vec())];
        if expire {
            ev.push((NotifyKind::Generic, "expire", key.to_vec()));
        }
        Some(Notify::Events(ev))
    };
    match cmd {
        _ if matches!(
            cmd,
            b"SET" | b"GETEX" | b"EXPIRE" | b"PEXPIRE" | b"EXPIREAT" | b"PEXPIREAT"
        ) && !store.is_live(key) =>
        {
            gone()
        }
        b"SET" => set_and(sets_deadline(args, 3)),
        b"SETEX" | b"PSETEX" => set_and(true),
        b"GETEX" if sets_deadline(args, 2) => one(NotifyKind::Generic, "expire", key),
        b"GETEX" => one(NotifyKind::Generic, "persist", key),
        b"EXPIRE" | b"PEXPIRE" | b"EXPIREAT" | b"PEXPIREAT" => {
            one(NotifyKind::Generic, "expire", key)
        }
        _ => None,
    }
}

/// Whether the `SET` / `GETEX` options from `args[from..]` name a deadline;
/// the options that take a value are stepped over whole, so a compared
/// value that reads `EX` is not taken for one.
fn sets_deadline<A: ArgvView + ?Sized>(args: &A, from: usize) -> bool {
    let mut i = from;
    while i < args.len() {
        let w = &args[i];
        let is = |name: &[u8]| w.eq_ignore_ascii_case(name);
        if is(b"EX") || is(b"PX") || is(b"EXAT") || is(b"PXAT") {
            return true;
        }
        i += if is(b"IFEQ") || is(b"IFNE") || is(b"IFDEQ") || is(b"IFDNE") { 2 } else { 1 };
    }
    false
}

/// The pops: the end they took from, on the key they took from.
fn popped<A: ArgvView + ?Sized>(cmd: &[u8], args: &A, effect: &Effect) -> Option<Notify> {
    match (cmd, effect) {
        (b"BLPOP", _) => one(NotifyKind::List, "lpop", &args[1]),
        (b"BRPOP", _) => one(NotifyKind::List, "rpop", &args[1]),
        (b"BZPOPMIN", _) => one(NotifyKind::Zset, "zpopmin", &args[1]),
        (b"BZPOPMAX", _) => one(NotifyKind::Zset, "zpopmax", &args[1]),
        // the key a multi-key pop took from is the one its record names
        (b"LMPOP" | b"BLMPOP", Effect::Record(frame)) => {
            let event = if frame[0] == b"LPOP" { "lpop" } else { "rpop" };
            one(NotifyKind::List, event, &frame[1])
        }
        (b"ZMPOP" | b"BZMPOP", Effect::Record(frame)) => {
            let at = if cmd == b"ZMPOP" { 1 } else { 2 };
            let min =
                kevy_verbs::mpop::parse_zmpop(args, at).ok()?.end == kevy_store::ListEnd::Left;
            one(NotifyKind::Zset, if min { "zpopmin" } else { "zpopmax" }, &frame[1])
        }
        _ => None,
    }
}

/// The other writes whose events are not their verb on argument 1.
fn written<A: ArgvView + ?Sized>(cmd: &[u8], args: &A, reply: &[u8]) -> Option<Notify> {
    match cmd {
        b"SETNX" | b"GETSET" => one(NotifyKind::String, "set", &args[1]),
        b"GETDEL" | b"UNLINK" if args.len() == 2 => one(NotifyKind::Generic, "del", &args[1]),
        b"DELEX" if reply == b":1\r\n" => one(NotifyKind::Generic, "del", &args[1]),
        b"INCR" | b"DECR" | b"DECRBY" => one(NotifyKind::String, "incrby", &args[1]),
        b"COPY" => one(NotifyKind::Generic, "copy_to", &args[2]),
        // an empty range removes the destination, which is a `del`
        b"ZRANGESTORE" if reply == b":0\r\n" => one(NotifyKind::Generic, "del", &args[1]),
        // a stored SORT announces its destination; an empty result removes it
        b"SORT" => {
            let dst = &args[kevy_verbs::sort::store_destination(args)?];
            if reply == b":0\r\n" {
                one(NotifyKind::Generic, "del", dst)
            } else {
                one(NotifyKind::List, "sortstore", dst)
            }
        }
        b"SMOVE" => Some(Notify::Events(vec![
            (NotifyKind::Set, "srem", args[1].to_vec()),
            (NotifyKind::Set, "sadd", args[2].to_vec()),
        ])),
        b"MSETNX" => Some(Notify::Events(
            (1..args.len())
                .step_by(2)
                .map(|i| (NotifyKind::String, "set", args[i].to_vec()))
                .collect(),
        )),
        b"BITFIELD" => one(NotifyKind::String, "setbit", &args[1]),
        // PFMERGE announces itself as an add; PFCOUNT's cache write, nothing
        b"PFMERGE" => one(NotifyKind::String, "pfadd", &args[1]),
        b"PFCOUNT" => Some(Notify::Suppress),
        b"LPUSHX" => one(NotifyKind::List, "lpush", &args[1]),
        b"RPUSHX" => one(NotifyKind::List, "rpush", &args[1]),
        // every field-TTL setter is an `hexpire`, unless its deadline had
        // passed and the fields went, which is an `hdel` (code 2)
        b"HEXPIRE" | b"HPEXPIRE" | b"HEXPIREAT" | b"HPEXPIREAT" => {
            let deleted = reply.windows(4).any(|w| w == b":2\r\n");
            one(NotifyKind::Hash, if deleted { "hdel" } else { "hexpire" }, &args[1])
        }
        b"LMOVE" | b"BLMOVE" => moved(args, &args[3], &args[4]),
        b"LMOVEM" | b"BLMOVEM" => moved_many(args),
        b"RPOPLPUSH" | b"BRPOPLPUSH" => moved(args, b"RIGHT", b"LEFT"),
        _ => None,
    }
}

/// Several moved: as a move announces them, except that within one list
/// the pop comes before the push.
fn moved_many<A: ArgvView + ?Sized>(args: &A) -> Option<Notify> {
    let n = moved(args, &args[3], &args[4]);
    if args[1] != args[2] {
        return n;
    }
    n.map(|n| match n {
        Notify::Events(mut ev) => {
            ev.reverse();
            Notify::Events(ev)
        }
        other => other,
    })
}

/// A move announces the push onto the destination, then the pop off the
/// source.
fn moved<A: ArgvView + ?Sized>(args: &A, from: &[u8], to: &[u8]) -> Option<Notify> {
    let left = |end: &[u8]| end.eq_ignore_ascii_case(b"LEFT");
    let push = if left(to) { "lpush" } else { "rpush" };
    let pop = if left(from) { "lpop" } else { "rpop" };
    Some(Notify::Events(vec![
        (NotifyKind::List, push, args[2].to_vec()),
        (NotifyKind::List, pop, args[1].to_vec()),
    ]))
}
