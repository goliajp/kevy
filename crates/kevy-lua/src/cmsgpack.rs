//! The `cmsgpack` library Redis gives scripts (lua-cmsgpack 0.4.0):
//! `pack(...)`, `unpack(s)`, `unpack_one(s [, offset])` and
//! `unpack_limit(s, limit [, offset])`, with the library's own name,
//! version and notices.

// Seeding a sandbox global. A VM that refuses one fails the script
// anyway, with its own message — "attempt to index a nil value" says
// more than "set_global returned Err".
#![expect(
    clippy::let_underscore_must_use,
    reason = "a VM that refuses a global fails the script with a better message"
)]

use crate::args;
use crate::cmsgpack_decode::{Decoder, Fail};
use crate::cmsgpack_encode::encode;
use luna_core::runtime::value::{NativeFn, Value};
use luna_core::vm::error::LuaError;
use luna_core::vm::exec::Vm;

/// `pack(v1, v2, ...)`: each value's encoding, one after another.
fn pack(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    if nargs == 0 {
        return Err(args::raise(vm, "bad argument #0 to 'pack' (MessagePack pack needs input.)"));
    }
    let mut out = Vec::with_capacity(64);
    for i in 0..nargs {
        encode(vm.nat_arg(fs, nargs, i), 0, &mut out);
    }
    let s = Value::Str(vm.heap.intern(&out));
    Ok(vm.nat_return(fs, &[s]))
}

/// `unpack(s)`: every value in `s`.
fn unpack(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    let s = args::string(vm, fs, nargs, 0, "unpack")?;
    unpack_full(vm, fs, &s, (0, 0), nargs.max(1) as usize)
}

/// A C `int` from a Lua integer argument: the low 32 bits.
fn c_int(n: i64) -> i64 {
    i64::from(n as i32)
}

fn opt_integer(vm: &mut Vm, fs: u32, nargs: u32, i: u32, name: &str) -> Result<i64, LuaError> {
    if i >= nargs || matches!(vm.nat_arg(fs, nargs, i), Value::Nil) {
        return Ok(0);
    }
    args::integer(vm, fs, nargs, i, name).map(c_int)
}

/// `unpack_one(s [, offset])`: the offset of the next value (-1 after the
/// last) and the value at `offset`.
fn unpack_one(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    let offset = opt_integer(vm, fs, nargs, 1, "unpack_one")?;
    let s = args::string(vm, fs, nargs, 0, "unpack_one")?;
    unpack_full(vm, fs, &s, (1, offset), 1)
}

/// `unpack_limit(s, limit [, offset])`: the offset of the next value and
/// up to `limit` values from `offset`; a limit and offset of 0 read
/// everything, as `unpack` does.
fn unpack_limit(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    let limit = args::integer(vm, fs, nargs, 1, "unpack_limit").map(c_int)?;
    let offset = opt_integer(vm, fs, nargs, 2, "unpack_limit")?;
    let s = args::string(vm, fs, nargs, 0, "unpack_limit")?;
    unpack_full(vm, fs, &s, (limit, offset), 1)
}

/// `mp_unpack_full`: `slots` is how much of the Lua stack the call
/// already holds in Redis.
fn unpack_full(
    vm: &mut Vm,
    fs: u32,
    s: &[u8],
    (limit, offset): (i64, i64),
    slots: usize,
) -> Result<u32, LuaError> {
    let len = s.len();
    if offset < 0 || limit < 0 {
        let msg = format!("Invalid request to unpack with offset of {offset} and limit of {len}.");
        return Err(args::raise(vm, &msg));
    }
    if offset as usize > len {
        let msg = format!("Start offset {offset} greater than input length {len}.");
        return Err(args::raise(vm, &msg));
    }
    let all = limit == 0 && offset == 0;
    let limit = if all { i64::from(i32::MAX) } else { limit };
    let mut d = Decoder { bytes: s, pos: offset as usize, slots };
    let mut values = Vec::new();
    while d.left() > 0 && (values.len() as i64) < limit {
        match d.value(vm) {
            Ok(v) => values.push(v),
            Err(fail) => return Err(failure(vm, fail)),
        }
        d.slots += 1;
    }
    if !all {
        if let Err(fail) = d.check_stack("in function mp_unpack_full") {
            return Err(failure(vm, fail));
        }
        let next = if d.left() == 0 { -1.0 } else { d.pos as f64 };
        values.insert(0, Value::Float(next));
    }
    Ok(vm.nat_return(fs, &values))
}

fn failure(vm: &mut Vm, fail: Fail) -> LuaError {
    match fail {
        Fail::Eof => args::raise(vm, "Missing bytes in input."),
        Fail::BadFormat => args::raise(vm, "Bad data format in input."),
        Fail::Overflow(what) => args::raise(vm, &format!("stack overflow ({what})")),
        Fail::Index(msg) => LuaError(Value::Str(vm.heap.intern(msg.as_bytes()))),
    }
}

/// Install `cmsgpack` as a global.
pub(crate) fn install_cmsgpack(vm: &mut Vm) {
    let fns: [(&str, NativeFn); 4] = [
        ("pack", pack),
        ("unpack", unpack),
        ("unpack_one", unpack_one),
        ("unpack_limit", unpack_limit),
    ];
    let natives: Vec<(&str, Value)> = fns.iter().map(|&(n, f)| (n, vm.native(f))).collect();
    let mut b = vm.new_table();
    for (name, f) in natives {
        b = b.with(name, f);
    }
    let t = b
        .with("_NAME", "cmsgpack")
        .with("_VERSION", "lua-cmsgpack 0.4.0")
        .with("_COPYRIGHT", "Copyright (C) 2012, Salvatore Sanfilippo")
        .with("_DESCRIPTION", "MessagePack C implementation for Lua")
        .build();
    let _ = vm.set_global("cmsgpack", Value::Table(t));
}

#[cfg(test)]
#[path = "cmsgpack_tests.rs"]
mod tests;
