//! MessagePack values as Lua values, as lua-cmsgpack 0.4.0 reads them:
//! every number a Lua number (a `uint64` past `i64::MAX` negative), `nil`, booleans, strings (`str` types; the
//! `bin` and `ext` types are bad data), arrays and maps. The Lua stack
//! slots each value would take in Redis are counted, so nesting fails
//! where Redis's 8000-slot limit fails it, with the same words, and long
//! before the decoder's own recursion could run out of stack.

use luna_core::runtime::value::Value;
use luna_core::vm::exec::Vm;

/// The stack slots a C function may use in Lua 5.1 (`LUAI_MAXCSTACK`).
const MAX_SLOTS: usize = 8000;

/// Why a decode stopped.
#[derive(Debug)]
pub(crate) enum Fail {
    /// `Missing bytes in input.`
    Eof,
    /// `Bad data format in input.`
    BadFormat,
    /// `stack overflow (<what>)`.
    Overflow(&'static str),
    /// A map key Lua cannot index by: `table index is nil` / `is NaN`.
    Index(&'static str),
}

pub(crate) const TOO_MANY: &str =
    "too many return values at once; use unpack_one or unpack_limit instead.";

pub(crate) struct Decoder<'a> {
    pub(crate) bytes: &'a [u8],
    pub(crate) pos: usize,
    /// Lua stack slots in use, as Redis's would be.
    pub(crate) slots: usize,
}

impl Decoder<'_> {
    pub(crate) fn left(&self) -> usize {
        self.bytes.len() - self.pos
    }

    pub(crate) fn check_stack(&self, what: &'static str) -> Result<(), Fail> {
        if self.slots + 1 > MAX_SLOTS {
            return Err(Fail::Overflow(what));
        }
        Ok(())
    }

    fn need(&self, n: usize) -> Result<(), Fail> {
        if self.left() < n {
            return Err(Fail::Eof);
        }
        Ok(())
    }

    fn be(&self, from: usize, n: usize) -> u64 {
        self.bytes[self.pos + from..self.pos + from + n]
            .iter()
            .fold(0u64, |acc, &b| acc << 8 | u64::from(b))
    }

    /// `n` header bytes after the tag, read big-endian, then consumed.
    fn header(&mut self, n: usize) -> Result<u64, Fail> {
        self.need(1 + n)?;
        let v = self.be(1, n);
        self.pos += 1 + n;
        Ok(v)
    }

    fn number(&mut self, n: usize, read: impl Fn(u64) -> f64) -> Result<Value, Fail> {
        self.header(n).map(|v| Value::Float(read(v)))
    }

    fn string(&mut self, vm: &mut Vm, len: usize) -> Result<Value, Fail> {
        self.need(len)?;
        let s = vm.heap.intern(&self.bytes[self.pos..self.pos + len]);
        self.pos += len;
        Ok(Value::Str(s))
    }

    /// One value, pushed where Redis pushes it: one slot more. Arrays and
    /// maps are opened on an explicit stack, so nesting costs no recursion.
    pub(crate) fn value(&mut self, vm: &mut Vm) -> Result<Value, Fail> {
        let mut open: Vec<Open> = Vec::new();
        loop {
            self.need(1)?;
            self.check_stack(TOO_MANY)?;
            let done = match self.item(vm)? {
                Item::Value(v) => v,
                Item::Array(len) => {
                    self.slots += 1;
                    self.check_stack("in function mp_decode_to_lua_array")?;
                    if len > 0 {
                        let items = Vec::with_capacity(elements_fit(len, self.left(), 1));
                        open.push(Open::Array { items, left: len });
                        self.slots += 1;
                        continue;
                    }
                    self.slots -= 1;
                    Value::Table(vm.new_table().build())
                }
                Item::Map(len) => {
                    if len > 0 {
                        let entries = Vec::with_capacity(elements_fit(len, self.left(), 2));
                        open.push(Open::Map { entries, key: None, left: len });
                        self.slots += 1;
                        continue;
                    }
                    Value::Table(vm.new_table().build())
                }
            };
            if let Some(v) = self.attach(vm, &mut open, done)? {
                return Ok(v);
            }
        }
    }

    /// Put a finished value into the container it belongs to, closing
    /// every container that is now complete; the value itself once no
    /// container is open.
    fn attach(
        &mut self,
        vm: &mut Vm,
        open: &mut Vec<Open>,
        mut done: Value,
    ) -> Result<Option<Value>, Fail> {
        loop {
            match open.last_mut() {
                None => return Ok(Some(done)),
                Some(Open::Array { items, left }) => {
                    items.push(done);
                    *left -= 1;
                    if *left > 0 {
                        return Ok(None);
                    }
                }
                Some(Open::Map { key, .. }) if key.is_none() => {
                    *key = Some(done);
                    self.slots += 1;
                    return Ok(None);
                }
                Some(Open::Map { entries, key, left }) => {
                    match key.take() {
                        Some(Value::Nil) => return Err(Fail::Index("table index is nil")),
                        Some(Value::Float(f)) if f.is_nan() => {
                            return Err(Fail::Index("table index is NaN"));
                        }
                        Some(k) => entries.push((k, done)),
                        None => unreachable!("the arm above takes a missing key"),
                    }
                    *left -= 1;
                    if *left > 0 {
                        // the key leaves the stack with its value
                        self.slots -= 1;
                        return Ok(None);
                    }
                }
            }
            // the container's table, and the index or key it was filling
            self.slots -= 2;
            done = close(vm, open.pop().expect("matched above"));
        }
    }

    /// One scalar, or the length of the array or map that starts here.
    fn item(&mut self, vm: &mut Vm) -> Result<Item, Fail> {
        let tag = self.bytes[self.pos];
        let v = match tag {
            0xc0 | 0xc2 | 0xc3 => {
                self.pos += 1;
                [Value::Nil, Value::Nil, Value::Bool(false), Value::Bool(true)]
                    [usize::from(tag & 3)]
            }
            0xcc => self.number(1, |v| v as f64)?,
            0xcd => self.number(2, |v| v as f64)?,
            0xce => self.number(4, |v| v as f64)?,
            // pushed as a signed integer, so the top half reads negative
            0xcf => self.number(8, |v| v as i64 as f64)?,
            0xd0 => self.number(1, |v| f64::from(v as u8 as i8))?,
            0xd1 => self.number(2, |v| f64::from(v as u16 as i16))?,
            0xd2 => self.number(4, |v| f64::from(v as u32 as i32))?,
            0xd3 => self.number(8, |v| v as i64 as f64)?,
            0xca => self.number(4, |v| f64::from(f32::from_bits(v as u32)))?,
            0xcb => self.number(8, f64::from_bits)?,
            0xd9..=0xdf => return self.sized(vm, tag),
            _ => return self.fixed(vm, tag),
        };
        Ok(Item::Value(v))
    }

    /// A string (`0xd9`-`0xdb`), array (`0xdc`, `0xdd`) or map (`0xde`,
    /// `0xdf`) whose length follows its tag.
    fn sized(&mut self, vm: &mut Vm, tag: u8) -> Result<Item, Fail> {
        let width = [1, 2, 4, 2, 4, 2, 4][usize::from(tag - 0xd9)];
        let len = self.header(width)? as usize;
        Ok(match tag {
            0xd9..=0xdb => Item::Value(self.string(vm, len)?),
            0xdc | 0xdd => Item::Array(len),
            _ => Item::Map(len),
        })
    }

    /// The tags that carry their value or length in their own bits.
    fn fixed(&mut self, vm: &mut Vm, tag: u8) -> Result<Item, Fail> {
        if tag & 0x80 == 0 || tag & 0xe0 == 0xe0 {
            self.pos += 1;
            return Ok(Item::Value(Value::Float(f64::from(tag as i8))));
        }
        let small = usize::from(tag & 0x0f);
        match tag & 0xf0 {
            0xa0 | 0xb0 => {
                self.pos += 1;
                Ok(Item::Value(self.string(vm, usize::from(tag & 0x1f))?))
            }
            0x90 => {
                self.pos += 1;
                Ok(Item::Array(small))
            }
            0x80 => {
                self.pos += 1;
                Ok(Item::Map(small))
            }
            _ => Err(Fail::BadFormat),
        }
    }
}

enum Item {
    Value(Value),
    Array(usize),
    Map(usize),
}

/// An array or map still being filled.
enum Open {
    Array { items: Vec<Value>, left: usize },
    Map { entries: Vec<(Value, Value)>, key: Option<Value>, left: usize },
}

/// A finished container as a table; a nil element leaves its index unset.
fn close(vm: &mut Vm, open: Open) -> Value {
    let mut b = vm.new_table();
    match open {
        Open::Array { items, .. } => {
            for (i, v) in items.into_iter().enumerate() {
                if !matches!(v, Value::Nil) {
                    b = b.with(i as i64 + 1, v);
                }
            }
        }
        Open::Map { entries, .. } => {
            for (k, v) in entries {
                b = b.with(k, v);
            }
        }
    }
    Value::Table(b.build())
}

/// How many elements to reserve room for: the header's count, but no
/// more than the bytes left could hold at `per_element` bytes each. The
/// count comes off the wire, so it cannot size an allocation by itself.
pub(crate) fn elements_fit(n: usize, remaining: usize, per_element: usize) -> usize {
    n.min(remaining / per_element + 1)
}
