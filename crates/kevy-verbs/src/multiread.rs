//! Reads over several keys that answer from one computation: `ZINTER` /
//! `ZUNION` / `ZDIFF`, `SINTERCARD`, `LCS`. Every key named must live in
//! the store passed in — a server whose keys span shards gathers copies of
//! them into one first.

use kevy_resp::{
    ArgvView, RespVersion, encode_array_len, encode_bulk, encode_error, encode_integer,
};
use kevy_store::{Store, StoreError};

use crate::Effect;
use crate::args::with_args;
use crate::lcs::lcs_reply;
use crate::multikey::{parse_zcombine, parse_zdiff, parse_zintercard};
use crate::reply::{store_err, wrong_args};
use crate::zset_pick::score;

/// One command of this group over RESP2; `None` = not in the group.
pub(crate) fn exec<A: ArgvView + ?Sized>(
    cmd: &[u8],
    store: &mut Store,
    args: &A,
    out: &mut Vec<u8>,
) -> Option<Effect> {
    let v2 = RespVersion::V2;
    match cmd {
        b"ZINTER" | b"ZUNION" | b"ZDIFF" => zcombine(store, args, out, v2),
        b"SINTERCARD" => card(store, args, out, "sintercard", Store::sintercard),
        b"SUNIONCARD" => card(store, args, out, "sunioncard", Store::sunioncard),
        b"SDIFFCARD" => card(store, args, out, "sdiffcard", Store::sdiffcard),
        b"LCS" => lcs(store, args, out, v2),
        _ => return None,
    }
    Some(Effect::Read)
}

/// `ZINTER` / `ZUNION` / `ZDIFF numkeys key… […] [WITHSCORES]`: the
/// combination, ordered as a sorted set orders its members.
///
/// ```
/// use kevy_resp::{Argv, RespVersion};
/// let argv = |s: &str| Argv::from(s.split(' ').map(|p| p.as_bytes().to_vec()).collect::<Vec<_>>());
/// let mut store = kevy_store::Store::new();
/// store.zadd(b"x", &[(1.0, &b"a"[..]), (2.0, &b"b"[..])]).unwrap();
/// store.zadd(b"y", &[(5.0, &b"b"[..])]).unwrap();
/// let mut out = Vec::new();
/// kevy_verbs::cmd::zcombine(&mut store, &argv("ZINTER 2 x y WITHSCORES"), &mut out, RespVersion::V2);
/// assert_eq!(out, b"*2\r\n$1\r\nb\r\n$1\r\n7\r\n");
/// ```
pub fn zcombine<A: ArgvView + ?Sized>(
    store: &mut Store,
    args: &A,
    out: &mut Vec<u8>,
    proto: RespVersion,
) {
    if args.len() < 3 {
        return wrong_args(out, &String::from_utf8_lossy(&args[0]).to_ascii_lowercase());
    }
    let diff = args[0].eq_ignore_ascii_case(b"ZDIFF");
    let parsed = if diff { parse_zdiff(args) } else { parse_zcombine(args) };
    let p = match parsed {
        Ok(p) => p,
        Err(e) => return encode_error(out, e.as_wire()),
    };
    let mut inputs = Vec::with_capacity(p.numkeys);
    for i in 2..2 + p.numkeys {
        match store.zset_or_set_members(&args[i]) {
            Ok(m) => inputs.push(m),
            Err(e) => return store_err(out, e),
        }
    }
    let mut result = if diff {
        kevy_store::zdiff(&inputs)
    } else if args[0].eq_ignore_ascii_case(b"ZINTER") {
        kevy_store::zinter(&inputs, p.weights.as_deref(), p.aggregate)
    } else {
        kevy_store::zunion(&inputs, p.weights.as_deref(), p.aggregate)
    };
    for (_, s) in &mut result {
        // an inf minus an inf has no order to sort by; Redis calls it 0
        if s.is_nan() {
            *s = 0.0;
        }
    }
    result.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    emit_scored(out, &result, p.withscores, proto);
}

fn emit_scored(out: &mut Vec<u8>, items: &[(Vec<u8>, f64)], withscores: bool, proto: RespVersion) {
    let nested = withscores && proto == RespVersion::V3;
    let per = if withscores && !nested { 2 } else { 1 };
    encode_array_len(out, (items.len() * per) as i64);
    for (m, s) in items {
        if nested {
            encode_array_len(out, 2);
        }
        encode_bulk(out, m);
        if withscores {
            score(out, *s, proto);
        }
    }
}

type Card = fn(&mut Store, &[&[u8]], usize) -> Result<usize, kevy_store::StoreError>;

/// `SINTERCARD` / `SUNIONCARD` / `SDIFFCARD numkeys key… [LIMIT n]`: the
/// size of the intersection, union or difference, counting no further
/// than `n` (0 = all).
fn card<A: ArgvView + ?Sized>(store: &mut Store, args: &A, out: &mut Vec<u8>, name: &str, f: Card) {
    if args.len() < 3 {
        return wrong_args(out, name);
    }
    let (numkeys, limit) = match parse_zintercard(args) {
        Ok(p) => p,
        Err(e) => return encode_error(out, e.as_wire()),
    };
    match with_args(args, 2..2 + numkeys, |keys| f(store, keys, limit)) {
        Ok(n) => encode_integer(out, n as i64),
        Err(e) => store_err(out, e),
    }
}

/// `LCS key1 key2 [LEN] [IDX] [MINMATCHLEN n] [WITHMATCHLEN]`.
///
/// ```
/// use kevy_resp::{Argv, RespVersion};
/// let argv = |s: &str| Argv::from(s.split(' ').map(|p| p.as_bytes().to_vec()).collect::<Vec<_>>());
/// let mut store = kevy_store::Store::new();
/// store.set(b"a", b"ohmytext".to_vec(), None, kevy_store::SetCondition::Always);
/// store.set(b"b", b"mynewtext".to_vec(), None, kevy_store::SetCondition::Always);
/// let mut out = Vec::new();
/// kevy_verbs::cmd::lcs(&mut store, &argv("LCS a b"), &mut out, RespVersion::V2);
/// assert_eq!(out, b"$6\r\nmytext\r\n");
/// ```
pub fn lcs<A: ArgvView + ?Sized>(
    store: &mut Store,
    args: &A,
    out: &mut Vec<u8>,
    proto: RespVersion,
) {
    if args.len() < 3 {
        return wrong_args(out, "lcs");
    }
    // both strings borrowed at once, read as the store holds them
    let (k1, k2) = (&args[1], &args[2]);
    let read = store.get_shared_with(k1, |a| {
        store.get_shared_with(k2, |b| {
            lcs_reply(args, a.unwrap_or_default(), b.unwrap_or_default(), out, proto);
        })
    });
    match read.and_then(|inner| inner) {
        Ok(()) => {}
        Err(StoreError::WrongType) => {
            encode_error(out, "ERR The specified keys must contain string values");
        }
        Err(e) => store_err(out, e),
    }
}
