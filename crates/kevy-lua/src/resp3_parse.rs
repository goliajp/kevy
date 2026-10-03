//! The RESP3 reply types a `redis.call` gets after `redis.setresp(3)`, as
//! the Lua values Redis gives the script: null as nil, a boolean as a
//! boolean, `{double = n}`, `{big_number = s}`,
//! `{verbatim_string = {format = f, string = s}}`, `{map = {k = v}}` and
//! `{set = {member = true}}`. An attribute is read and dropped; the value
//! after it is the reply.

use crate::dispatch::{parse_int_line, parse_resp_value, read_line};
use luna_core::runtime::value::Value;
use luna_core::vm::error::LuaError;
use luna_core::vm::exec::Vm;

fn error(vm: &mut Vm, msg: &[u8]) -> LuaError {
    LuaError(Value::Str(vm.heap.intern(msg)))
}

/// `{name = v}`.
fn wrap(vm: &mut Vm, name: &str, v: Value) -> Value {
    Value::Table(vm.new_table().with(name, v).build())
}

/// The value after the RESP3 type byte `tag`.
pub(crate) fn value(
    vm: &mut Vm,
    tag: u8,
    bytes: &[u8],
    pos: &mut usize,
) -> Result<Value, LuaError> {
    match tag {
        b'_' => read_line(bytes, pos).map(|_| Value::Nil),
        b'#' => Ok(Value::Bool(read_line(bytes, pos)? == b"t")),
        b',' => {
            let line = read_line(bytes, pos)?;
            let n = std::str::from_utf8(&line).ok().and_then(|s| s.parse::<f64>().ok());
            let n = n.ok_or_else(|| error(vm, b"redis.call: invalid double reply"))?;
            Ok(wrap(vm, "double", Value::Float(n)))
        }
        b'(' => {
            let line = read_line(bytes, pos)?;
            let s = Value::Str(vm.heap.intern(&line));
            Ok(wrap(vm, "big_number", s))
        }
        b'=' => verbatim(vm, bytes, pos),
        b'%' | b'|' => map(vm, tag, bytes, pos),
        b'~' => set(vm, bytes, pos),
        _ => Err(error(vm, b"redis.call: unknown RESP type tag")),
    }
}

/// A map, or an attribute: read and dropped, the value after it taken.
fn map(vm: &mut Vm, tag: u8, bytes: &[u8], pos: &mut usize) -> Result<Value, LuaError> {
    let n = parse_int_line(vm, bytes, pos, b"redis.call: invalid map length")?;
    let mut entries = Vec::new();
    for _ in 0..n.max(0) {
        let k = parse_resp_value(vm, bytes, pos)?;
        entries.push((k, parse_resp_value(vm, bytes, pos)?));
    }
    if tag == b'|' {
        return parse_resp_value(vm, bytes, pos);
    }
    let mut b = vm.new_table();
    for (k, v) in entries {
        b = b.with(k, v);
    }
    let map = Value::Table(b.build());
    Ok(wrap(vm, "map", map))
}

fn set(vm: &mut Vm, bytes: &[u8], pos: &mut usize) -> Result<Value, LuaError> {
    let n = parse_int_line(vm, bytes, pos, b"redis.call: invalid set length")?;
    let mut members = Vec::new();
    for _ in 0..n.max(0) {
        members.push(parse_resp_value(vm, bytes, pos)?);
    }
    let mut b = vm.new_table();
    for m in members {
        b = b.with(m, true);
    }
    let set = Value::Table(b.build());
    Ok(wrap(vm, "set", set))
}

/// `=<len>\r\n<fmt>:<text>\r\n`.
fn verbatim(vm: &mut Vm, bytes: &[u8], pos: &mut usize) -> Result<Value, LuaError> {
    let n = parse_int_line(vm, bytes, pos, b"redis.call: invalid verbatim length")?;
    let len = usize::try_from(n).ok().filter(|&len| len >= 4 && *pos + len + 2 <= bytes.len());
    let len = len.ok_or_else(|| error(vm, b"redis.call: invalid verbatim reply"))?;
    let body = &bytes[*pos..*pos + len];
    let format = Value::Str(vm.heap.intern(&body[..3]));
    let string = Value::Str(vm.heap.intern(&body[4..]));
    *pos += len + 2;
    let v = Value::Table(vm.new_table().with("format", format).with("string", string).build());
    Ok(wrap(vm, "verbatim_string", v))
}
