//! `cjson.encode`: a Lua value as JSON, as lua-cjson writes it — numbers
//! in `%.<precision>g`, a table with only positive integer keys as an
//! array unless it is too sparse, every byte of a string kept as it is.

use crate::cjson::Config;
use luna_core::runtime::heap::Gc;
use luna_core::runtime::table::Table;
use luna_core::runtime::value::Value;

/// The stack slots a C function may use in Lua 5.1 (`LUAI_MAXCSTACK`).
const MAX_SLOTS: usize = 8000;

/// The JSON for `v`, or the message of the error lua-cjson raises.
pub(crate) fn encode(v: Value, cfg: &Config, array_mt: Gc<Table>) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(64);
    Encoder { cfg, array_mt, open: Vec::new(), slots: 1 }.run(v, &mut out)?;
    Ok(out)
}

fn exception(v: Value, reason: &str) -> String {
    format!("Cannot serialise {}: {reason}", v.type_name())
}

/// A table being written: an array's next index and length, or an
/// object's last key.
enum Open {
    Array { t: Gc<Table>, next: i64, len: i64 },
    Object { t: Gc<Table>, key: Value, first: bool },
}

struct Encoder<'a> {
    cfg: &'a Config,
    array_mt: Gc<Table>,
    open: Vec<Open>,
    /// Lua stack slots in use, as Redis's would be: one per array level
    /// (the element), two per object level (the key and its value).
    slots: usize,
}

impl Encoder<'_> {
    /// Write `v`; tables are walked on an explicit stack, so nesting costs
    /// no recursion.
    fn run(&mut self, v: Value, out: &mut Vec<u8>) -> Result<(), String> {
        let mut pending = Some(v);
        loop {
            if let Some(v) = pending.take() {
                self.value(v, out)?;
            }
            match self.open.last_mut() {
                None => return Ok(()),
                Some(Open::Array { t, next, len }) => {
                    if *next == *len {
                        out.push(b']');
                    } else {
                        if *next > 0 {
                            out.push(b',');
                        }
                        *next += 1;
                        pending = Some(t.get_int(*next));
                        continue;
                    }
                }
                Some(Open::Object { t, key, first }) => {
                    if let Some((k, val)) = t.next(*key).map_err(|e| format!("{e:?}"))? {
                        if !*first {
                            out.push(b',');
                        }
                        *first = false;
                        *key = k;
                        self.key(k, out)?;
                        out.push(b':');
                        pending = Some(val);
                        continue;
                    }
                    out.push(b'}');
                }
            }
            self.close();
        }
    }

    /// The innermost table is written out: its slots leave the stack.
    fn close(&mut self) {
        let slots = match self.open.pop() {
            Some(Open::Object { .. }) => 2,
            _ => 1,
        };
        self.slots -= slots;
    }

    fn value(&mut self, v: Value, out: &mut Vec<u8>) -> Result<(), String> {
        match v {
            Value::Str(s) => string(s.as_bytes(), out),
            Value::Int(n) => self.number(v, n as f64, out)?,
            Value::Float(f) => self.number(v, f, out)?,
            Value::Bool(b) => out.extend_from_slice(if b { b"true" } else { b"false" }),
            Value::Nil => out.extend_from_slice(b"null"),
            Value::LightUserdata(p) if p.is_null() => out.extend_from_slice(b"null"),
            Value::Table(t) => self.table(v, t, out)?,
            _ => return Err(exception(v, "type not supported")),
        }
        Ok(())
    }

    /// Open a table, checked as `json_check_encode_depth` checks it.
    fn table(&mut self, v: Value, t: Gc<Table>, out: &mut Vec<u8>) -> Result<(), String> {
        let depth = self.open.len() + 1;
        if depth as i64 > self.cfg.encode_max_depth.get() || self.slots + 3 > MAX_SLOTS {
            return Err(format!("Cannot serialise, excessive nesting ({depth})"));
        }
        let len = self.array_length(v, &t)?;
        let marked = len == 0 && t.metatable().is_some_and(|mt| mt.ptr_eq(self.array_mt));
        if len > 0 || marked {
            out.push(b'[');
            self.open.push(Open::Array { t, next: 0, len: len.max(0) });
            self.slots += 1;
        } else {
            out.push(b'{');
            self.open.push(Open::Object { t, key: Value::Nil, first: true });
            self.slots += 2;
        }
        Ok(())
    }

    fn key(&self, key: Value, out: &mut Vec<u8>) -> Result<(), String> {
        match key {
            Value::Str(s) => string(s.as_bytes(), out),
            Value::Int(n) => self.number_key(key, n as f64, out)?,
            Value::Float(f) => self.number_key(key, f, out)?,
            _ => return Err(exception(key, "table key must be a number or string")),
        }
        Ok(())
    }

    fn number_key(&self, key: Value, f: f64, out: &mut Vec<u8>) -> Result<(), String> {
        out.push(b'"');
        self.number(key, f, out)?;
        out.push(b'"');
        Ok(())
    }

    /// The array length of `t`, or -1 for a table that is an object: one
    /// with a key that is not a positive integer, or too sparse with the
    /// conversion on.
    fn array_length(&self, v: Value, t: &Table) -> Result<i64, String> {
        let (mut max, mut items) = (0.0f64, 0i64);
        let mut k = Value::Nil;
        while let Some((key, _)) = t.next(k).map_err(|e| format!("{e:?}"))? {
            let n = match key {
                Value::Int(n) => n as f64,
                Value::Float(f) => f,
                _ => return Ok(-1),
            };
            if n == 0.0 || n.floor() != n || n < 1.0 {
                return Ok(-1);
            }
            max = max.max(n);
            items += 1;
            k = key;
        }
        let ratio = self.cfg.sparse_ratio.get();
        if ratio > 0 && max > (items * ratio) as f64 && max > self.cfg.sparse_safe.get() as f64 {
            if self.cfg.sparse_convert.get() == 0 {
                return Err(exception(v, "excessively sparse array"));
            }
            return Ok(-1);
        }
        // the C int it is kept in: out of range on x86 it reads as INT_MIN
        Ok(if max <= f64::from(i32::MAX) { max as i64 } else { i64::from(i32::MIN) })
    }

    fn number(&self, v: Value, f: f64, out: &mut Vec<u8>) -> Result<(), String> {
        if !f.is_finite() {
            match self.cfg.encode_invalid_numbers.get() {
                0 => return Err(exception(v, "must not be NaN or Inf")),
                1 if f.is_nan() => out.extend_from_slice(b"nan"),
                1 if f < 0.0 => out.extend_from_slice(b"-inf"),
                1 => out.extend_from_slice(b"inf"),
                _ => out.extend_from_slice(b"null"),
            }
            return Ok(());
        }
        fmt_g(f, self.cfg.precision.get() as usize, out);
        Ok(())
    }
}

/// `f` as C's `%.<p>g` writes a finite number.
pub(crate) fn fmt_g(f: f64, p: usize, out: &mut Vec<u8>) {
    if f == 0.0 {
        out.extend_from_slice(if f.is_sign_negative() { b"-0" } else { b"0" });
        return;
    }
    let sci = format!("{:.*e}", p - 1, f);
    let (mantissa, exp) = sci.split_once('e').expect("{:e} writes an exponent");
    let x: i32 = exp.parse().expect("{:e} writes an integer exponent");
    if x < -4 || x >= p as i32 {
        out.extend_from_slice(trim_zeros(mantissa).as_bytes());
        out.push(b'e');
        out.push(if x < 0 { b'-' } else { b'+' });
        out.extend_from_slice(format!("{:02}", x.unsigned_abs()).as_bytes());
    } else {
        let fixed = format!("{:.*}", (p as i32 - 1 - x) as usize, f);
        out.extend_from_slice(trim_zeros(&fixed).as_bytes());
    }
}

fn trim_zeros(s: &str) -> &str {
    if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.') } else { s }
}

/// A string's bytes, quoted, with `"`, `\`, `/` and the control bytes
/// escaped; every other byte as it is.
fn string(bytes: &[u8], out: &mut Vec<u8>) {
    out.push(b'"');
    for &b in bytes {
        match b {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'/' => out.extend_from_slice(b"\\/"),
            0x08 => out.extend_from_slice(b"\\b"),
            0x0c => out.extend_from_slice(b"\\f"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            0..=0x1f | 0x7f => out.extend_from_slice(format!("\\u{b:04x}").as_bytes()),
            _ => out.push(b),
        }
    }
    out.push(b'"');
}

#[cfg(test)]
mod tests {
    fn g(f: f64, p: usize) -> String {
        let mut out = Vec::new();
        super::fmt_g(f, p, &mut out);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn fmt_g_writes_as_c_does() {
        assert_eq!(g(1e300, 14), "1e+300");
        assert_eq!(g(1e-7, 14), "1e-07");
        assert_eq!(g(0.0001, 14), "0.0001");
        assert_eq!(g(123456789012345678.0, 14), "1.2345678901235e+17");
        assert_eq!(g(std::f64::consts::PI, 3), "3.14");
        assert_eq!(g(15.0, 1), "2e+01");
        assert_eq!(g(9.9999999999999995, 14), "10");
        assert_eq!(g(-0.0, 14), "-0");
        assert_eq!(g(100.0, 14), "100");
    }
}
