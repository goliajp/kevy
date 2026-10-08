//! The array commands that only read: `ARGET`, `ARMGET`, `ARLEN`,
//! `ARCOUNT`, `ARNEXT`, `ARGETRANGE`, `ARSCAN`, `ARLASTITEMS`.
//!
//! `ARGET` and `ARMGET` check the key's type before their indices;
//! `ARGETRANGE` reads its indices, then the type, then the size of the
//! span; the rest check every argument first.

use kevy_resp::{ArgvView, encode_array_len, encode_bulk, encode_error, encode_null_bulk};
use kevy_store::{ArrayData, Store, StoreError};
use kevy_store::{ArrayValue, array_text};

use crate::Effect;
use crate::args::arg_i64;
use crate::array::{INVALID_INDEX, emit_u64, index};
use crate::reply::{store_err, wrong_args};

/// The most items one `ARGETRANGE` answers with.
const RANGE_MAX: u64 = 1_000_000;

/// One command of this group; `None` = not in the group.
pub(crate) fn exec<A: ArgvView + ?Sized>(
    cmd: &[u8],
    store: &mut Store,
    args: &A,
    out: &mut Vec<u8>,
) -> Option<Effect> {
    let (name, arity_ok) = match cmd {
        b"ARGET" => ("arget", args.len() == 3),
        b"ARMGET" => ("armget", args.len() >= 3),
        b"ARLEN" => ("arlen", args.len() == 2),
        b"ARCOUNT" => ("arcount", args.len() == 2),
        b"ARNEXT" => ("arnext", args.len() == 2),
        b"ARGETRANGE" => ("argetrange", args.len() == 4),
        b"ARSCAN" => ("arscan", matches!(args.len(), 4 | 6)),
        b"ARLASTITEMS" => ("arlastitems", matches!(args.len(), 3 | 4)),
        _ => return None,
    };
    if !arity_ok {
        wrong_args(out, name);
        return Some(Effect::Unchanged);
    }
    let done = match cmd {
        b"ARGET" | b"ARMGET" => armget(store, args, cmd == b"ARGET", out),
        b"ARLEN" => store.array(&args[1]).map(|a| emit_u64(out, a.map_or(0, ArrayData::len))),
        b"ARCOUNT" => store.array(&args[1]).map(|a| emit_u64(out, a.map_or(0, ArrayData::count))),
        b"ARNEXT" => store.array(&args[1]).map(|a| match a.map_or(0, ArrayData::cursor) {
            u64::MAX => encode_null_bulk(out),
            at => emit_u64(out, at),
        }),
        b"ARGETRANGE" => {
            argetrange(store, args, out);
            Ok(())
        }
        b"ARSCAN" => {
            arscan(store, args, out);
            Ok(())
        }
        _ => {
            arlastitems(store, args, out);
            Ok(())
        }
    };
    if let Err(e) = done {
        store_err(out, e);
    }
    Some(Effect::Read)
}

/// `ARGET` (one index, a bulk or nil) and `ARMGET` (an array of them).
fn armget<A: ArgvView + ?Sized>(
    store: &mut Store,
    args: &A,
    one: bool,
    out: &mut Vec<u8>,
) -> Result<(), StoreError> {
    let a = store.array(&args[1])?;
    let Some(at) = (2..args.len()).map(|i| index(&args[i])).collect::<Option<Vec<u64>>>() else {
        encode_error(out, INVALID_INDEX);
        return Ok(());
    };
    if !one {
        encode_array_len(out, at.len() as i64);
    }
    let mut text = Vec::new();
    for i in at {
        match a.and_then(|a| a.get(i)) {
            Some(v) => encode_bulk(out, array_text(v, &mut text)),
            None => encode_null_bulk(out),
        }
    }
    Ok(())
}

/// Two indices, or the error reply when either is bad.
fn bounds<A: ArgvView + ?Sized>(args: &A, out: &mut Vec<u8>) -> Option<(u64, u64)> {
    let got = index(&args[2]).zip(index(&args[3]));
    if got.is_none() {
        encode_error(out, INVALID_INDEX);
    }
    got
}

/// `ARGETRANGE key a b`: every index from `a` to `b` (descending when
/// `a > b`), nil where nothing is set.
fn argetrange<A: ArgvView + ?Sized>(store: &mut Store, args: &A, out: &mut Vec<u8>) {
    let Some((a, b)) = bounds(args, out) else { return };
    let arr = match store.array(&args[1]) {
        Ok(arr) => arr,
        Err(e) => return store_err(out, e),
    };
    let (lo, hi) = (a.min(b), a.max(b));
    if hi - lo >= RANGE_MAX {
        return encode_error(out, "ERR range exceeds maximum of 1000000 items");
    }
    encode_array_len(out, (hi - lo + 1) as i64);
    let Some(arr) = arr else {
        (lo..=hi).for_each(|_| encode_null_bulk(out));
        return;
    };
    let mut text = Vec::new();
    let mut emit = |next: &mut u64, i: u64, v: ArrayValue<'_>, forward: bool| {
        while *next != i {
            encode_null_bulk(out);
            *next = if forward { *next + 1 } else { *next - 1 };
        }
        encode_bulk(out, array_text(v, &mut text));
    };
    // walk the set values, filling the gaps between them with nils
    if a <= b {
        let mut next = lo;
        for (i, v) in arr.range(lo, hi) {
            emit(&mut next, i, v, true);
            next = i.wrapping_add(1);
        }
        (next..=hi).for_each(|_| encode_null_bulk(out));
    } else {
        let mut next = hi;
        let mut rest = true;
        for (i, v) in arr.range(lo, hi).rev() {
            emit(&mut next, i, v, false);
            rest = i > lo;
            next = i.wrapping_sub(1);
        }
        if rest {
            (lo..=next).for_each(|_| encode_null_bulk(out));
        }
    }
}

/// `ARSCAN key a b [LIMIT n]`: the set indices from `a` to `b` with their
/// values, descending when `a > b`.
fn arscan<A: ArgvView + ?Sized>(store: &mut Store, args: &A, out: &mut Vec<u8>) {
    let Some((a, b)) = bounds(args, out) else { return };
    let mut limit = usize::MAX;
    if args.len() == 6 {
        if !args[4].eq_ignore_ascii_case(b"LIMIT") {
            return encode_error(out, "ERR syntax error");
        }
        match arg_i64(&args[5]) {
            None => return encode_error(out, "ERR value is not an integer or out of range"),
            Some(n) if n <= 0 => return encode_error(out, "ERR LIMIT must be positive"),
            Some(n) => limit = usize::try_from(n).unwrap_or(usize::MAX),
        }
    }
    let arr = match store.array(&args[1]) {
        Ok(arr) => arr,
        Err(e) => return store_err(out, e),
    };
    let found: Vec<(u64, ArrayValue<'_>)> = match arr {
        None => Vec::new(),
        Some(arr) if a <= b => arr.range(a, b).take(limit).collect(),
        Some(arr) => arr.range(b, a).rev().take(limit).collect(),
    };
    encode_array_len(out, found.len() as i64);
    let mut text = Vec::new();
    for (i, v) in found {
        encode_array_len(out, 2);
        emit_u64(out, i);
        encode_bulk(out, array_text(v, &mut text));
    }
}

/// `ARLASTITEMS key n [REV]`: the last `min(n, count)` positions before
/// the cursor, wrapping to the end of the array only below index 0,
/// oldest first (newest first with `REV`); nil where a position is empty.
fn arlastitems<A: ArgvView + ?Sized>(store: &mut Store, args: &A, out: &mut Vec<u8>) {
    let Some(n) = arg_i64(&args[2]) else { return encode_error(out, "ERR invalid COUNT") };
    if n <= 0 {
        return encode_array_len(out, 0);
    }
    let rev = args.len() == 4;
    if rev && !args[3].eq_ignore_ascii_case(b"REV") {
        return encode_error(out, "ERR syntax error");
    }
    let arr = match store.array(&args[1]) {
        Ok(Some(arr)) => arr,
        Ok(None) => return encode_array_len(out, 0),
        Err(e) => return store_err(out, e),
    };
    let take = (n as u64).min(arr.count());
    let (len, cursor) = (i128::from(arr.len()), i128::from(arr.cursor()));
    // newest first: cursor - 1 - k, wrapped by the length only below zero
    // (a cursor past the end reads past the end)
    let at = |k: u64| {
        let i = cursor - 1 - i128::from(k);
        (if i < 0 { i + len } else { i }) as u64
    };
    encode_array_len(out, take as i64);
    let mut text = Vec::new();
    let mut put = |k: u64| match arr.get(at(k)) {
        Some(v) => encode_bulk(out, array_text(v, &mut text)),
        None => encode_null_bulk(out),
    };
    if rev {
        (0..take).for_each(&mut put);
    } else {
        (0..take).rev().for_each(&mut put);
    }
}
