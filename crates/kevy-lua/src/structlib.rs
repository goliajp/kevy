//! The `struct` library Redis gives scripts: `pack`, `unpack` and `size`
//! over a format of byte order, alignment, integers, floats and strings.
//! Conversions and bit shifts follow x86-64 Redis's.

use crate::args;
use luna_core::runtime::value::Value;
use luna_core::vm::error::LuaError;
use luna_core::vm::exec::Vm;

const MAX_INT_SIZE: usize = 32;
const NATIVE_ALIGN: usize = 8;

/// One item of a format.
#[derive(Clone, Copy, PartialEq)]
enum Item {
    Int {
        size: usize,
        signed: bool,
    },
    Float,
    Double,
    /// `s`: a string ended by a zero byte.
    Zstr,
    /// `c<n>`; `n == 0` means "the whole string" or "the previous number".
    Chars(usize),
    Pad,
}

impl Item {
    fn size(self) -> usize {
        match self {
            Item::Int { size, .. } => size,
            Item::Float => 4,
            Item::Double => 8,
            Item::Chars(n) => n,
            Item::Zstr | Item::Pad => 1,
        }
    }
}

/// Reads a format, tracking byte order and alignment as it goes.
struct Format<'a> {
    fmt: &'a [u8],
    at: usize,
    little: bool,
    align: usize,
}

impl<'a> Format<'a> {
    fn new(fmt: &'a [u8]) -> Format<'a> {
        Format { fmt, at: 0, little: true, align: 1 }
    }

    fn digits(&mut self) -> Option<usize> {
        let start = self.at;
        while self.fmt.get(self.at).is_some_and(u8::is_ascii_digit) {
            self.at += 1;
        }
        let text = std::str::from_utf8(&self.fmt[start..self.at]).ok()?;
        (start < self.at).then(|| text.parse().unwrap_or(usize::MAX))
    }

    /// The next item, `Ok(None)` at the end; `Err` is the message and
    /// whether it is an argument error on the format.
    fn next(&mut self) -> Result<Option<Item>, (String, bool)> {
        loop {
            let Some(&c) = self.fmt.get(self.at) else { return Ok(None) };
            self.at += 1;
            let int = |signed, d: usize| Item::Int { size: d, signed };
            let item = match c {
                b' ' => continue,
                b'<' => {
                    self.little = true;
                    continue;
                }
                b'>' => {
                    self.little = false;
                    continue;
                }
                b'!' => {
                    let a = self.digits().unwrap_or(NATIVE_ALIGN);
                    if !a.is_power_of_two() {
                        return Err((format!("alignment {a} is not a power of 2"), false));
                    }
                    self.align = a;
                    continue;
                }
                b'x' => Item::Pad,
                b'b' | b'B' => int(c == b'b', 1),
                b'h' | b'H' => int(c == b'h', 2),
                b'l' | b'L' | b'T' => int(c == b'l', 8),
                b'i' | b'I' => {
                    let size = self.digits().unwrap_or(4);
                    if size > MAX_INT_SIZE {
                        let msg =
                            format!("integral size {size} is larger than limit of {MAX_INT_SIZE}");
                        return Err((msg, false));
                    }
                    int(c == b'i', size)
                }
                b'f' => Item::Float,
                b'd' => Item::Double,
                b's' => Item::Zstr,
                b'c' => Item::Chars(self.digits().unwrap_or(1)),
                other => return Err((format!("invalid format option '{}'", other as char), true)),
            };
            return Ok(Some(item));
        }
    }

    /// Zero bytes before an item at offset `len`.
    fn padding(&self, item: Item, len: usize) -> usize {
        if matches!(item, Item::Chars(_) | Item::Zstr) {
            return 0;
        }
        let align = item.size().min(self.align);
        if align <= 1 {
            return 0;
        }
        (align - (len & (align - 1))) & (align - 1)
    }
}

fn format_error(vm: &mut Vm, name: &str, (msg, arg): (String, bool)) -> LuaError {
    if arg { args::bad(vm, 0, name, &msg) } else { args::raise(vm, &msg) }
}

/// A double as x86-64's conversion to an unsigned 64-bit integer makes it.
fn to_u64(n: f64) -> u64 {
    const TWO_63: f64 = 9_223_372_036_854_775_808.0;
    let cvt = |x: f64| {
        if x.is_nan() || !(-TWO_63..TWO_63).contains(&x) { 1u64 << 63 } else { x as i64 as u64 }
    };
    // NaN takes the first branch, as the compare x86 code makes fails on it
    if n >= TWO_63 { cvt(n - TWO_63) ^ (1 << 63) } else { cvt(n) }
}

fn put_int(out: &mut Vec<u8>, n: f64, size: usize, little: bool) {
    let v = to_u64(n);
    let bytes: Vec<u8> = (0..size).map(|i| if i < 8 { (v >> (8 * i)) as u8 } else { 0 }).collect();
    if little {
        out.extend_from_slice(&bytes);
    } else {
        out.extend(bytes.iter().rev());
    }
}

fn get_int(data: &[u8], size: usize, little: bool, signed: bool) -> f64 {
    let mut l: u64 = 0;
    for i in 0..size {
        l = l.wrapping_shl(8) | u64::from(data[if little { size - 1 - i } else { i }]);
    }
    if !signed {
        return l as f64;
    }
    // the sign bit's shift, taken modulo 64 as x86 takes it
    let mask = (!0u64).wrapping_shl(((size * 8).wrapping_sub(1) & 63) as u32);
    if l & mask != 0 {
        l |= mask;
    }
    l as i64 as f64
}

/// `struct.pack(fmt, ...)`.
fn s_pack(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    let fmt = args::string(vm, fs, nargs, 0, "pack")?;
    let mut f = Format::new(&fmt);
    let (mut out, mut arg) = (Vec::new(), 1u32);
    while let Some(item) = f.next().map_err(|e| format_error(vm, "pack", e))? {
        out.resize(out.len() + f.padding(item, out.len()), 0);
        match item {
            Item::Pad => out.push(0),
            Item::Int { size, .. } => {
                put_int(&mut out, value_number(vm, fs, nargs, arg)?, size, f.little)
            }
            Item::Float => {
                let n = value_number(vm, fs, nargs, arg)? as f32;
                put_bytes(&mut out, n.to_bits().to_le_bytes(), f.little);
            }
            Item::Double => {
                let n = value_number(vm, fs, nargs, arg)?;
                put_bytes(&mut out, n.to_bits().to_le_bytes(), f.little);
            }
            Item::Zstr | Item::Chars(_) => pack_string(vm, fs, nargs, arg, item, &mut out)?,
        }
        if item != Item::Pad {
            arg += 1;
        }
    }
    let v = Value::Str(vm.heap.intern(&out));
    Ok(vm.nat_return(fs, &[v]))
}

fn pack_string(
    vm: &mut Vm,
    fs: u32,
    nargs: u32,
    arg: u32,
    item: Item,
    out: &mut Vec<u8>,
) -> Result<(), LuaError> {
    let s = value_string(vm, fs, nargs, arg)?;
    match item {
        Item::Chars(0) => out.extend_from_slice(&s),
        Item::Chars(n) if s.len() < n => {
            return Err(args::bad(vm, arg + 1, "pack", "string too short"));
        }
        Item::Chars(n) => out.extend_from_slice(&s[..n]),
        _ => {
            out.extend_from_slice(&s);
            out.push(0);
        }
    }
    Ok(())
}

fn put_bytes<const N: usize>(out: &mut Vec<u8>, le: [u8; N], little: bool) {
    if little {
        out.extend_from_slice(&le);
    } else {
        out.extend(le.iter().rev());
    }
}

/// A value to pack: Redis's struct reports a missing one as `nil`.
fn value_number(vm: &mut Vm, fs: u32, nargs: u32, i: u32) -> Result<f64, LuaError> {
    if i >= nargs {
        return Err(args::bad(vm, i, "pack", "number expected, got nil"));
    }
    args::number(vm, fs, nargs, i, "pack")
}

fn value_string(vm: &mut Vm, fs: u32, nargs: u32, i: u32) -> Result<Vec<u8>, LuaError> {
    if i >= nargs {
        return Err(args::bad(vm, i, "pack", "string expected, got nil"));
    }
    args::string(vm, fs, nargs, i, "pack")
}

/// `struct.unpack(fmt, data [, init])`: the values, then the position
/// after the last one.
fn s_unpack(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    let fmt = args::string(vm, fs, nargs, 0, "unpack")?;
    let data = args::string(vm, fs, nargs, 1, "unpack")?;
    let init = if nargs > 2 { args::number(vm, fs, nargs, 2, "unpack")? as i64 } else { 1 };
    // the offset is read as an unsigned size: only 0 is refused here, and
    // a negative one lands far past the data
    if init == 0 {
        return Err(args::bad(vm, 2, "unpack", "offset must be 1 or greater"));
    }
    let mut pos = (init as usize).wrapping_sub(1);
    let mut f = Format::new(&fmt);
    let mut vals: Vec<Value> = Vec::new();
    while let Some(item) = f.next().map_err(|e| format_error(vm, "unpack", e))? {
        pos = pos.saturating_add(f.padding(item, pos));
        let size = unpack_size(vm, item, &data, pos, &vals)?;
        if item == Item::Chars(0) {
            // the length it read is used up, not returned
            vals.pop();
        }
        let Some(bytes) = pos.checked_add(size).and_then(|end| data.get(pos..end)) else {
            return Err(args::bad(vm, 1, "unpack", "data string too short"));
        };
        let v = match item {
            Item::Pad => None,
            Item::Int { size, signed } => {
                Some(Value::Float(get_int(bytes, size, f.little, signed)))
            }
            Item::Float => {
                let b = u32::from_le_bytes(ordered(bytes, f.little));
                Some(Value::Float(f64::from(f32::from_bits(b))))
            }
            Item::Double => {
                Some(Value::Float(f64::from_bits(u64::from_le_bytes(ordered(bytes, f.little)))))
            }
            Item::Zstr => Some(Value::Str(vm.heap.intern(&bytes[..size - 1]))),
            Item::Chars(_) => Some(Value::Str(vm.heap.intern(bytes))),
        };
        vals.extend(v);
        pos += size;
    }
    vals.push(Value::Float((pos + 1) as f64));
    Ok(vm.nat_return(fs, &vals))
}

/// Bytes the item takes at `pos`: `c0` the previous number's worth, `s`
/// up to and with its zero byte.
fn unpack_size(
    vm: &mut Vm,
    item: Item,
    data: &[u8],
    pos: usize,
    vals: &[Value],
) -> Result<usize, LuaError> {
    match item {
        Item::Chars(0) => match vals.last() {
            Some(Value::Float(n)) => Ok(*n as usize),
            Some(Value::Int(n)) => Ok(*n as usize),
            _ => Err(args::raise(vm, "format 'c0' needs a previous size")),
        },
        Item::Zstr => match data.get(pos..).and_then(|d| d.iter().position(|&b| b == 0)) {
            Some(n) => Ok(n + 1),
            None => Err(args::raise(vm, "unfinished string in data")),
        },
        other => Ok(other.size()),
    }
}

fn ordered<const N: usize>(bytes: &[u8], little: bool) -> [u8; N] {
    let mut a = [0u8; N];
    a.copy_from_slice(bytes);
    if !little {
        a.reverse();
    }
    a
}

/// `struct.size(fmt)`.
fn s_size(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    let fmt = args::string(vm, fs, nargs, 0, "size")?;
    let mut f = Format::new(&fmt);
    let mut len = 0usize;
    while let Some(item) = f.next().map_err(|e| format_error(vm, "size", e))? {
        match item {
            Item::Zstr => return Err(args::bad(vm, 0, "size", "option 's' has no fixed size")),
            Item::Chars(0) => {
                return Err(args::bad(vm, 0, "size", "option 'c0' has no fixed size"));
            }
            _ => len += f.padding(item, len) + item.size(),
        }
    }
    Ok(vm.nat_return(fs, &[Value::Float(len as f64)]))
}

/// Install `struct` as a global.
pub(crate) fn install(vm: &mut Vm) {
    let (pack, unpack, size) = (vm.native(s_pack), vm.native(s_unpack), vm.native(s_size));
    let t = vm.table_of([("pack", pack), ("unpack", unpack), ("size", size)]);
    let _ = vm.set_global("struct", Value::Table(t));
}
