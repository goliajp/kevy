//! Lua values as MessagePack, as lua-cmsgpack 0.4.0 writes them: a number
//! that is a 64-bit integer in the smallest integer form (unsigned forms
//! for 0 and up), any other as a float when a float holds it exactly and
//! as a double otherwise; a table whose keys are exactly 1..n as an array
//! (so `{}` too), any other as a map; a table nested 16 deep, and every
//! value with no msgpack form, as nil.

use luna_core::runtime::heap::Gc;
use luna_core::runtime::table::Table;
use luna_core::runtime::value::Value;

/// How deep tables nest before the next one is written as nil, so a table
/// that holds itself still encodes.
const MAX_NESTING: u32 = 16;

pub(crate) fn encode(v: Value, level: u32, out: &mut Vec<u8>) {
    match v {
        Value::Str(s) => bytes(s.as_bytes(), out),
        Value::Bool(b) => out.push(if b { 0xc3 } else { 0xc2 }),
        Value::Int(n) => int(n, out),
        Value::Float(f) => number(f, out),
        Value::Table(t) if level < MAX_NESTING => table(t, level, out),
        _ => out.push(0xc0),
    }
}

/// `(int64_t)x == x` as x86 computes it: out of range, or NaN, converts
/// to `INT64_MIN`.
fn as_int64(x: f64) -> Option<i64> {
    const TWO_63: f64 = 9_223_372_036_854_775_808.0;
    let i = if x.is_nan() || !(-TWO_63..TWO_63).contains(&x) { i64::MIN } else { x as i64 };
    (!x.is_infinite() && i as f64 == x).then_some(i)
}

fn number(f: f64, out: &mut Vec<u8>) {
    if let Some(n) = as_int64(f) {
        return int(n, out);
    }
    let single = f as f32;
    if f64::from(single) == f {
        out.push(0xca);
        out.extend_from_slice(&single.to_bits().to_be_bytes());
    } else {
        out.push(0xcb);
        out.extend_from_slice(&f.to_bits().to_be_bytes());
    }
}

fn int(n: i64, out: &mut Vec<u8>) {
    match n {
        0..=127 => out.push(n as u8),
        128..=0xff => out.extend([0xcc, n as u8]),
        0x100..=0xffff => tagged(0xcd, &(n as u16).to_be_bytes(), out),
        0x1_0000..=0xffff_ffff => tagged(0xce, &(n as u32).to_be_bytes(), out),
        0x1_0000_0000.. => tagged(0xcf, &(n as u64).to_be_bytes(), out),
        -32..=-1 => out.push(n as i8 as u8),
        -128..=-33 => out.extend([0xd0, n as i8 as u8]),
        -32768..=-129 => tagged(0xd1, &(n as i16).to_be_bytes(), out),
        -2_147_483_648..=-32769 => tagged(0xd2, &(n as i32).to_be_bytes(), out),
        _ => tagged(0xd3, &n.to_be_bytes(), out),
    }
}

fn tagged(tag: u8, be: &[u8], out: &mut Vec<u8>) {
    out.push(tag);
    out.extend_from_slice(be);
}

fn bytes(s: &[u8], out: &mut Vec<u8>) {
    let n = s.len();
    match n {
        0..=31 => out.push(0xa0 | n as u8),
        32..=0xff => out.extend([0xd9, n as u8]),
        0x100..=0xffff => tagged(0xda, &(n as u16).to_be_bytes(), out),
        _ => tagged(0xdb, &(n as u32).to_be_bytes(), out),
    }
    out.extend_from_slice(s);
}

/// An array or map header: the fix form for up to 15, then 16 and 32 bits.
fn header(n: usize, fix: u8, wide: u8, out: &mut Vec<u8>) {
    match n {
        0..=15 => out.push(fix | n as u8),
        16..=0xffff => tagged(wide, &(n as u16).to_be_bytes(), out),
        _ => tagged(wide + 1, &(n as u32).to_be_bytes(), out),
    }
}

/// Whether every key is a positive integer (one that a C `int` holds) and
/// they are exactly 1..n.
fn is_array(t: &Table) -> bool {
    let (mut count, mut max) = (0f64, 0f64);
    let mut k = Value::Nil;
    while let Ok(Some((key, _))) = t.next(k) {
        let n = match key {
            Value::Int(n) => n as f64,
            Value::Float(f) => f,
            _ => return false,
        };
        if n <= 0.0 || f64::from(n as i32) != n {
            return false;
        }
        max = max.max(n);
        count += 1.0;
        k = key;
    }
    max == count
}

fn table(t: Gc<Table>, level: u32, out: &mut Vec<u8>) {
    if is_array(&t) {
        let len = t.len().max(0);
        header(len as usize, 0x90, 0xdc, out);
        for i in 1..=len {
            encode(t.get_int(i), level + 1, out);
        }
        return;
    }
    let mut entries = Vec::new();
    let mut k = Value::Nil;
    while let Ok(Some((key, val))) = t.next(k) {
        entries.push((key, val));
        k = key;
    }
    header(entries.len(), 0x80, 0xde, out);
    for (key, val) in entries {
        encode(key, level + 1, out);
        encode(val, level + 1, out);
    }
}
