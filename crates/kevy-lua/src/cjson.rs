//! The `cjson` library Redis gives scripts (lua-cjson 2.1.0): `encode`,
//! `decode`, the settings that shape both, `new` for an instance with
//! settings of its own, and `null`. Each instance's settings live in a
//! userdata every one of its functions holds as its first upvalue; the
//! settings last as long as the VM, as in Redis, where only `SCRIPT
//! FLUSH` resets them.

// Seeding a sandbox global. A VM that refuses one fails the script
// anyway, with its own message — "attempt to index a nil value" says
// more than "set_global returned Err".
#![expect(
    clippy::let_underscore_must_use,
    reason = "a VM that refuses a global fails the script with a better message"
)]

use std::cell::Cell;

use crate::args;
use crate::cjson_decode;
use crate::cjson_encode;
use luna_core::runtime::heap::Gc;
use luna_core::runtime::table::Table;
use luna_core::runtime::value::{NativeFn, Value};
use luna_core::vm::error::LuaError;
use luna_core::vm::exec::Vm;

/// One instance's settings, as lua-cjson keeps them.
pub(crate) struct Config {
    pub(crate) sparse_convert: Cell<i64>,
    pub(crate) sparse_ratio: Cell<i64>,
    pub(crate) sparse_safe: Cell<i64>,
    pub(crate) encode_max_depth: Cell<i64>,
    pub(crate) decode_max_depth: Cell<i64>,
    /// 0 refuses NaN and infinities, 1 writes them as `nan`, `inf` and
    /// `-inf`, 2 writes `null`.
    pub(crate) encode_invalid_numbers: Cell<i64>,
    pub(crate) decode_invalid_numbers: Cell<i64>,
    pub(crate) keep_buffer: Cell<i64>,
    pub(crate) precision: Cell<i64>,
    pub(crate) array_mt: Cell<i64>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            sparse_convert: Cell::new(0),
            sparse_ratio: Cell::new(2),
            sparse_safe: Cell::new(10),
            encode_max_depth: Cell::new(1000),
            decode_max_depth: Cell::new(1000),
            encode_invalid_numbers: Cell::new(0),
            decode_invalid_numbers: Cell::new(1),
            keep_buffer: Cell::new(1),
            precision: Cell::new(14),
            array_mt: Cell::new(0),
        }
    }
}

impl luna_core::vm::LuaUserdata for Config {}

/// What every function of an instance holds: its settings, the metatable
/// that marks a decoded array, and `setmetatable` to give it one.
#[derive(Clone, Copy)]
pub(crate) struct Upvals {
    pub(crate) config: Value,
    pub(crate) array_mt: Gc<Table>,
    pub(crate) set_metatable: Value,
}

impl Upvals {
    fn running(vm: &Vm) -> Option<Self> {
        let Value::Table(array_mt) = vm.running_native_upvalue(1) else { return None };
        Some(Self {
            config: vm.running_native_upvalue(0),
            array_mt,
            set_metatable: vm.running_native_upvalue(2),
        })
    }

    pub(crate) fn config(&self) -> Option<&Config> {
        match &self.config {
            Value::Userdata(u) => u.downcast::<Config>(),
            _ => None,
        }
    }
}

/// The running function's instance, or lua-cjson's own complaint.
fn instance(vm: &mut Vm) -> Result<Upvals, LuaError> {
    match Upvals::running(vm).filter(|u| u.config().is_some()) {
        Some(u) => Ok(u),
        None => Err(args::raise(vm, "BUG: Unable to fetch CJSON configuration")),
    }
}

/// `json_arg_init`: at most `n` arguments.
fn at_most(vm: &mut Vm, nargs: u32, n: u32, name: &str) -> Result<(), LuaError> {
    if nargs > n {
        return Err(args::bad(vm, n, name, "found too many arguments"));
    }
    Ok(())
}

fn given(vm: &Vm, fs: u32, nargs: u32, i: u32) -> bool {
    i < nargs && !matches!(vm.nat_arg(fs, nargs, i), Value::Nil)
}

/// `json_integer_option`: argument `i`, when given, an integer in
/// `min..=max` stored in `cell`; the setting as it now stands.
fn integer_option(
    vm: &mut Vm,
    (fs, nargs, i): (u32, u32, u32),
    cell: &Cell<i64>,
    (min, max): (i64, i64),
    name: &str,
) -> Result<Value, LuaError> {
    if given(vm, fs, nargs, i) {
        let n = args::integer(vm, fs, nargs, i, name)?;
        if !(min..=max).contains(&n) {
            let what = format!("expected integer between {min} and {max}");
            return Err(args::bad(vm, 0, name, &what));
        }
        cell.set(n);
    }
    Ok(Value::Float(cell.get() as f64))
}

/// `json_enum_option`: argument `i`, when given, a boolean or one of
/// `options` stored in `cell`; the setting as it now stands, a boolean
/// for the first two options.
fn enum_option(
    vm: &mut Vm,
    (fs, nargs, i): (u32, u32, u32),
    cell: &Cell<i64>,
    options: &[&str],
    name: &str,
) -> Result<Value, LuaError> {
    if given(vm, fs, nargs, i) {
        let set = match vm.nat_arg(fs, nargs, i) {
            Value::Bool(b) => i64::from(b),
            _ => args::option(vm, fs, nargs, i, name, options)? as i64,
        };
        cell.set(set);
    }
    Ok(match cell.get() {
        n @ (0 | 1) => Value::Bool(n == 1),
        n => Value::Str(vm.heap.intern(options[n as usize].as_bytes())),
    })
}

const ON_OFF: [&str; 2] = ["off", "on"];
const INT_MAX: i64 = i32::MAX as i64;

/// A setting function: its name and how it reads its arguments.
macro_rules! setting {
    ($fn_name:ident, $name:literal, |$vm:ident, $at:ident, $c:ident| $body:expr) => {
        fn $fn_name($vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
            let u = instance($vm)?;
            at_most($vm, nargs, 1, $name)?;
            let $at = (fs, nargs, 0);
            let $c = u.config().expect("checked by instance");
            let v = $body?;
            Ok($vm.nat_return(fs, &[v]))
        }
    };
}

setting!(encode_max_depth, "encode_max_depth", |vm, at, c| {
    integer_option(vm, at, &c.encode_max_depth, (1, INT_MAX), "encode_max_depth")
});
setting!(decode_max_depth, "decode_max_depth", |vm, at, c| {
    integer_option(vm, at, &c.decode_max_depth, (1, INT_MAX), "decode_max_depth")
});
setting!(encode_number_precision, "encode_number_precision", |vm, at, c| {
    integer_option(vm, at, &c.precision, (1, 14), "encode_number_precision")
});
setting!(encode_keep_buffer, "encode_keep_buffer", |vm, at, c| {
    enum_option(vm, at, &c.keep_buffer, &ON_OFF, "encode_keep_buffer")
});
setting!(encode_invalid_numbers, "encode_invalid_numbers", |vm, at, c| {
    let options = ["off", "on", "null"];
    enum_option(vm, at, &c.encode_invalid_numbers, &options, "encode_invalid_numbers")
});
setting!(decode_invalid_numbers, "decode_invalid_numbers", |vm, at, c| {
    enum_option(vm, at, &c.decode_invalid_numbers, &ON_OFF, "decode_invalid_numbers")
});
setting!(decode_array_with_array_mt, "decode_array_with_array_mt", |vm, at, c| {
    enum_option(vm, at, &c.array_mt, &ON_OFF, "decode_array_with_array_mt")
});

/// `encode_sparse_array([convert [, ratio [, safe]]])`.
fn encode_sparse_array(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    let u = instance(vm)?;
    let name = "encode_sparse_array";
    at_most(vm, nargs, 3, name)?;
    let c = u.config().expect("checked by instance");
    let convert = enum_option(vm, (fs, nargs, 0), &c.sparse_convert, &ON_OFF, name)?;
    let ratio = integer_option(vm, (fs, nargs, 1), &c.sparse_ratio, (0, INT_MAX), name)?;
    let safe = integer_option(vm, (fs, nargs, 2), &c.sparse_safe, (0, INT_MAX), name)?;
    Ok(vm.nat_return(fs, &[convert, ratio, safe]))
}

/// `encode(value)`.
fn encode(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    let u = instance(vm)?;
    if nargs != 1 {
        return Err(args::bad(vm, 0, "encode", "expected 1 argument"));
    }
    let v = vm.nat_arg(fs, nargs, 0);
    let c = u.config().expect("checked by instance");
    match cjson_encode::encode(v, c, u.array_mt) {
        Ok(json) => {
            let s = Value::Str(vm.heap.intern(&json));
            Ok(vm.nat_return(fs, &[s]))
        }
        Err(msg) => Err(args::raise(vm, &msg)),
    }
}

/// `decode(json)`.
fn decode(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    let u = instance(vm)?;
    if nargs != 1 {
        return Err(args::bad(vm, 0, "decode", "expected 1 argument"));
    }
    let json = args::string(vm, fs, nargs, 0, "decode")?;
    match cjson_decode::decode(vm, &json, &u) {
        Ok(v) => Ok(vm.nat_return(fs, &[v])),
        Err(msg) => Err(args::raise(vm, &msg)),
    }
}

/// `new()`: an instance with settings of its own.
fn new(vm: &mut Vm, fs: u32, _nargs: u32) -> Result<u32, LuaError> {
    let u = instance(vm)?;
    let t = module(vm, u.array_mt, u.set_metatable);
    Ok(vm.nat_return(fs, &[Value::Table(t)]))
}

/// A module table: the functions, bound to fresh settings, and the
/// constants.
fn module(vm: &mut Vm, array_mt: Gc<Table>, set_metatable: Value) -> Gc<Table> {
    let config = vm.create_userdata(Config::default());
    let fns: [(&str, NativeFn); 11] = [
        ("encode", encode),
        ("decode", decode),
        ("encode_sparse_array", encode_sparse_array),
        ("encode_max_depth", encode_max_depth),
        ("decode_max_depth", decode_max_depth),
        ("encode_number_precision", encode_number_precision),
        ("encode_keep_buffer", encode_keep_buffer),
        ("encode_invalid_numbers", encode_invalid_numbers),
        ("decode_invalid_numbers", decode_invalid_numbers),
        ("decode_array_with_array_mt", decode_array_with_array_mt),
        ("new", new),
    ];
    let natives: Vec<(&str, Value)> = fns
        .iter()
        .map(|&(name, f)| {
            let upvals: Box<[Value]> = Box::new([config, Value::Table(array_mt), set_metatable]);
            (name, vm.native_with(f, upvals))
        })
        .collect();
    let mut b = vm.new_table();
    for (name, native) in natives {
        b = b.with(name, native);
    }
    b.with("_NAME", "cjson").with("_VERSION", "2.1.0").with("null", null()).build()
}

/// `cjson.null`: a light userdata holding no address, as in Redis.
pub(crate) fn null() -> Value {
    Value::LightUserdata(std::ptr::null())
}

/// Install `cjson` as a global.
pub(crate) fn install_cjson(vm: &mut Vm) {
    let array_mt = vm.new_table().build();
    let key = Value::Str(vm.heap.intern(b"setmetatable"));
    let set_metatable = vm.globals().get(key);
    let t = module(vm, array_mt, set_metatable);
    let _ = vm.set_global("cjson", Value::Table(t));
}
