//! Lua → RESP value marshaling. Composes the pure `resp` encoders
//! with luna-core-specific knowledge of `Value` and `Table` shapes.

use crate::resp;
use luna_core::runtime::Table;
use luna_core::runtime::heap::Gc;
use luna_core::runtime::value::Value;
use luna_core::vm::exec::Vm;

/// Marshal a Lua `Value` into a RESP reply per the Redis EVAL rules:
///
/// | Lua                       | RESP                            |
/// |---------------------------|---------------------------------|
/// | nil                       | `$-1\r\n` (nil bulk)            |
/// | boolean true              | `:1\r\n`                        |
/// | boolean false             | `$-1\r\n` (nil bulk)            |
/// | integer                   | `:N\r\n`                        |
/// | float                     | `:N\r\n`, truncated toward zero |
/// | string                    | bulk string (binary-safe)       |
/// | `{err = "msg"}` table     | `-msg\r\n`, CR / LF as spaces   |
/// | `{ok = "msg"}` table      | `+msg\r\n`, CR / LF as spaces   |
/// | array table {v1, v2, …}   | `*N\r\n` + N marshaled elems    |
///
/// Array table iteration follows the Redis first-nil rule: the array
/// length is the number of consecutive non-nil values starting at
/// index 1. `{1, nil, 3}` produces `*1\r\n:1\r\n`, not `*3\r\n…`.
/// Closure / native fn / coroutine / userdata / lightuserdata cannot
/// be returned from a script to the wire and become nil-bulk replies.
///
/// Recursive on nested tables. luna-core's `Vm::with_instr_budget` caps
/// the recursion depth — no separate guard needed here.
pub(crate) fn value(vm: &mut Vm, v: Value) -> Vec<u8> {
    match v {
        Value::Nil => resp::nil_bulk(),
        Value::Bool(true) => resp::integer(1),
        Value::Bool(false) => resp::nil_bulk(),
        Value::Int(n) => resp::integer(n),
        Value::Float(f) => resp::integer(truncate(f)),
        Value::Str(s) => resp::bulk(s.as_bytes()),
        Value::Table(t) => table(vm, t),
        Value::Closure(_)
        | Value::Native(_)
        | Value::Coro(_)
        | Value::Userdata(_)
        | Value::LightUserdata(_) => resp::nil_bulk(),
    }
}

/// Implement the table-→RESP rules. Order matters per Redis
/// semantics: check `err` first (PUC scripting.c also short-circuits
/// on err), then `ok`, then array.
fn table(vm: &mut Vm, t: Gc<Table>) -> Vec<u8> {
    // 1. {err = "..."} — RESP error, written as is: no code is added.
    let err_key = Value::Str(vm.heap.intern(b"err"));
    if let Value::Str(s) = t.get(err_key) {
        return line_reply(b'-', s.as_bytes());
    }
    // 2. {ok = "..."} — RESP simple string.
    let ok_key = Value::Str(vm.heap.intern(b"ok"));
    if let Value::Str(s) = t.get(ok_key) {
        return line_reply(b'+', s.as_bytes());
    }
    // 3. Otherwise array — iterate from index 1, stop at first nil.
    let mut items: Vec<Vec<u8>> = Vec::new();
    let mut i: i64 = 1;
    loop {
        let v = t.get_int(i);
        if matches!(v, Value::Nil) {
            break;
        }
        items.push(value(vm, v));
        i += 1;
    }
    let mut out = resp::array_header(items.len() as i64);
    for item in items {
        out.extend_from_slice(&item);
    }
    out
}

fn line_reply(kind: u8, text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + 3);
    out.push(kind);
    crate::errfmt::push_line(&mut out, text);
    out.extend_from_slice(b"\r\n");
    out
}

/// A float reply as Redis's `(long long)` cast on x86-64 gives it:
/// truncated toward zero, and `i64::MIN` for NaN and anything outside
/// `i64`'s range.
fn truncate(f: f64) -> i64 {
    const TWO_63: f64 = 9_223_372_036_854_775_808.0;
    if f.is_nan() || !(-TWO_63..TWO_63).contains(&f) {
        return i64::MIN;
    }
    f as i64
}
