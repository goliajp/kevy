//! A script's result as the reply Redis sends for it, in the client's
//! protocol:
//!
//! | Lua | RESP2 | RESP3 |
//! |---|---|---|
//! | nil | `$-1` | `_` |
//! | false | `$-1` (`:0` after `redis.setresp(3)`) | `_` (`#f` after it) |
//! | true | `:1` | `:1` (`#t` after `redis.setresp(3)`) |
//! | number | integer, truncated | integer, truncated |
//! | string | bulk string | bulk string |
//! | `{err = s}` / `{ok = s}` | `-s` / `+s` | `-s` / `+s` |
//! | `{double = n}` | bulk string | `,n` |
//! | `{big_number = s}` | bulk string | `(s` |
//! | `{verbatim_string = {format = f, string = s}}` | bulk `s` | `=f:s` |
//! | `{map = t}` | flat array of keys and values | `%` |
//! | `{set = t}` | array of the keys | `~` |
//! | any other table | array up to the first nil | the same |
//!
//! A special field of the wrong type is skipped and the next one tried.
//! Tables are walked on an explicit stack, and the Lua stack slots Redis
//! would use are counted, so a table that holds itself is written down to
//! Redis's limit and closed with Redis's error rather than recursing.

use luna_core::runtime::Table;
use luna_core::runtime::heap::Gc;
use luna_core::runtime::value::Value;
use luna_core::vm::exec::Vm;

/// The stack slots a C function may use in Lua 5.1 (`LUAI_MAXCSTACK`).
const MAX_SLOTS: usize = 8000;
/// Slots in use when the conversion starts: the error handler and the
/// result.
const FIRST_SLOTS: usize = 2;

/// The reply for `v`, to a client speaking RESP3 when `resp3`, from a
/// script that called `redis.setresp(3)` when `setresp3`.
pub(crate) fn value(vm: &mut Vm, v: Value, resp3: bool, setresp3: bool) -> Vec<u8> {
    let mut m = Marshal { resp3, setresp3, out: Vec::with_capacity(64), open: Vec::new() };
    m.run(vm, v);
    m.out
}

/// What is left to write of a table: array elements from an index, or a
/// map's or set's entries after a key; each with the slots its parts are
/// converted at.
enum Open {
    Array { t: Gc<Table>, next: i64, len: i64, slots: usize },
    Map { t: Gc<Table>, key: Value, value: Option<Value>, slots: usize },
    Set { t: Gc<Table>, key: Value, slots: usize },
}

struct Marshal {
    resp3: bool,
    setresp3: bool,
    out: Vec<u8>,
    open: Vec<Open>,
}

impl Marshal {
    fn run(&mut self, vm: &mut Vm, v: Value) {
        let mut pending = Some((v, FIRST_SLOTS));
        loop {
            if let Some((v, slots)) = pending.take() {
                self.one(vm, v, slots);
            }
            pending = match self.open.last_mut() {
                None => return,
                Some(Open::Array { t, next, len, slots }) if *next <= *len => {
                    let v = t.get_int(*next);
                    *next += 1;
                    Some((v, *slots + 1))
                }
                Some(Open::Map { value, slots, .. }) if value.is_some() => {
                    // the value, once its key is written
                    value.take().map(|v| (v, *slots + 3))
                }
                Some(Open::Map { t, key, value, slots }) => match t.next(*key) {
                    Ok(Some((k, v))) => {
                        *key = k;
                        *value = Some(v);
                        Some((k, *slots + 4))
                    }
                    _ => None,
                },
                Some(Open::Set { t, key, slots }) => match t.next(*key) {
                    Ok(Some((k, _))) => {
                        *key = k;
                        Some((k, *slots + 3))
                    }
                    _ => None,
                },
                Some(Open::Array { .. }) => None,
            };
            if pending.is_none() {
                self.open.pop();
            }
        }
    }

    /// One value; a table opens and its parts follow.
    fn one(&mut self, vm: &mut Vm, v: Value, slots: usize) {
        if slots + 4 > MAX_SLOTS {
            self.out.extend_from_slice(b"-ERR reached lua stack limit\r\n");
            return;
        }
        match v {
            Value::Bool(b) => self.boolean(b),
            Value::Int(n) => self.integer(n),
            Value::Float(f) => self.integer(truncate(f)),
            Value::Str(s) => self.bulk(s.as_bytes()),
            Value::Table(t) => self.table(vm, t, slots),
            _ => self.null(),
        }
    }

    fn table(&mut self, vm: &mut Vm, t: Gc<Table>, slots: usize) {
        let field = |vm: &mut Vm, name: &[u8]| t.get(Value::Str(vm.heap.intern(name)));
        if let Value::Str(s) = field(vm, b"err") {
            return self.line(b'-', s.as_bytes());
        }
        if let Value::Str(s) = field(vm, b"ok") {
            return self.line(b'+', s.as_bytes());
        }
        if let n @ (Value::Int(_) | Value::Float(_)) = field(vm, b"double") {
            return self.double(as_f64(n));
        }
        if let Value::Str(s) = field(vm, b"big_number") {
            let s = s.as_bytes();
            return if self.resp3 { self.line(b'(', s) } else { self.bulk(s) };
        }
        if let Value::Table(v) = field(vm, b"verbatim_string") {
            let format = v.get(Value::Str(vm.heap.intern(b"format")));
            let string = v.get(Value::Str(vm.heap.intern(b"string")));
            if let (Value::Str(f), Value::Str(s)) = (format, string) {
                return self.verbatim(f.as_bytes(), s.as_bytes());
            }
        }
        if let Value::Table(m) = field(vm, b"map") {
            let n = count(&m);
            self.header(if self.resp3 { b'%' } else { b'*' }, if self.resp3 { n } else { 2 * n });
            self.open.push(Open::Map { t: m, key: Value::Nil, value: None, slots });
            return;
        }
        if let Value::Table(s) = field(vm, b"set") {
            self.header(if self.resp3 { b'~' } else { b'*' }, count(&s));
            self.open.push(Open::Set { t: s, key: Value::Nil, slots });
            return;
        }
        let mut len = 0;
        while !matches!(t.get_int(len + 1), Value::Nil) {
            len += 1;
        }
        self.header(b'*', len as usize);
        self.open.push(Open::Array { t, next: 1, len, slots });
    }

    fn boolean(&mut self, b: bool) {
        let reply: &[u8] = match (b, self.setresp3, self.resp3) {
            (true, true, true) => b"#t\r\n",
            (false, true, true) => b"#f\r\n",
            (true, _, _) => b":1\r\n",
            (false, true, false) => b":0\r\n",
            (false, false, _) => return self.null(),
        };
        self.out.extend_from_slice(reply);
    }

    fn null(&mut self) {
        self.out.extend_from_slice(if self.resp3 { b"_\r\n" } else { b"$-1\r\n" });
    }

    fn integer(&mut self, n: i64) {
        self.line(b':', n.to_string().as_bytes());
    }

    fn header(&mut self, kind: u8, n: usize) {
        self.line(kind, n.to_string().as_bytes());
    }

    fn line(&mut self, kind: u8, text: &[u8]) {
        self.out.push(kind);
        crate::errfmt::push_line(&mut self.out, text);
        self.out.extend_from_slice(b"\r\n");
    }

    fn bulk(&mut self, s: &[u8]) {
        self.header(b'$', s.len());
        self.out.extend_from_slice(s);
        self.out.extend_from_slice(b"\r\n");
    }

    /// `d2string`'s text: `nan`, `inf` and `-inf`, `0` and `-0`, else the
    /// shortest digits that read back as `f`.
    fn double(&mut self, f: f64) {
        let mut text = Vec::with_capacity(24);
        if f.is_nan() {
            text.extend_from_slice(b"nan");
        } else if f.is_infinite() {
            text.extend_from_slice(if f < 0.0 { b"-inf" } else { b"inf" });
        } else if f == 0.0 {
            text.extend_from_slice(if f.is_sign_negative() { b"-0" } else { b"0" });
        } else {
            kevy_num::write_grisu2(&mut text, f);
        }
        if self.resp3 { self.line(b',', &text) } else { self.bulk(&text) }
    }

    /// RESP3 writes the first three bytes of the format, padded with
    /// spaces; RESP2 the string alone.
    fn verbatim(&mut self, format: &[u8], s: &[u8]) {
        if !self.resp3 {
            return self.bulk(s);
        }
        let mut body = [b' '; 4].to_vec();
        body[..format.len().min(3)].copy_from_slice(&format[..format.len().min(3)]);
        body[3] = b':';
        body.extend_from_slice(s);
        self.header(b'=', body.len());
        self.out.extend_from_slice(&body);
        self.out.extend_from_slice(b"\r\n");
    }
}

fn as_f64(v: Value) -> f64 {
    match v {
        Value::Int(i) => i as f64,
        Value::Float(f) => f,
        _ => 0.0,
    }
}

/// How many keys `t` holds.
fn count(t: &Table) -> usize {
    let (mut n, mut k) = (0, Value::Nil);
    while let Ok(Some((key, _))) = t.next(k) {
        n += 1;
        k = key;
    }
    n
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

#[cfg(test)]
mod tests {
    /// A host that embeds the bridge gets RESP3's null itself; no outer
    /// layer rewrites RESP2's.
    #[test]
    fn resp3_writes_its_own_null() {
        let mut b = crate::Bridge::with_no_dispatch();
        b.set_resp3_replies(true);
        assert_eq!(b.eval(b"return nil", &[], &[]), b"_\r\n");
        assert_eq!(b.eval(b"return {1, false}", &[], &[]), b"*2\r\n:1\r\n_\r\n");
        b.set_resp3_replies(false);
        assert_eq!(b.eval(b"return {1, false}", &[], &[]), b"*2\r\n:1\r\n$-1\r\n");
    }
}
