//! Argument checks for the libraries kevy writes itself, worded as Lua's
//! own: `user_script:<line>: bad argument #<n> to '<name>' (<what>)`.

use luna_core::runtime::value::Value;
use luna_core::vm::error::LuaError;
use luna_core::vm::exec::Vm;

/// An error raised by a library function, prefixed with the position of
/// the script line that called it, as `luaL_error` does. A caller in
/// kevy's own `=kevy` chunks stands where Redis has a C function (its
/// `pcall`), which gives no position.
pub(crate) fn raise(vm: &mut Vm, msg: &str) -> LuaError {
    let mut text = String::new();
    let frames = luna_core::vm::inspect::frames_for_profile(vm);
    if let Some(f) = frames.last().filter(|f| f.source != "=kevy") {
        let src = f.source.strip_prefix(['@', '=']).unwrap_or(&f.source);
        text.push_str(&format!("{src}:{}: ", f.line));
    }
    text.push_str(msg);
    LuaError(Value::Str(vm.heap.intern(text.as_bytes())))
}

/// `bad argument #<i + 1> to '<name>' (<what>)`.
pub(crate) fn bad(vm: &mut Vm, i: u32, name: &str, what: &str) -> LuaError {
    raise(vm, &format!("bad argument #{} to '{name}' ({what})", i + 1))
}

fn type_error(vm: &mut Vm, fs: u32, nargs: u32, i: u32, name: &str, want: &str) -> LuaError {
    let got = if i < nargs { vm.nat_arg(fs, nargs, i).type_name() } else { "no value" };
    bad(vm, i, name, &format!("{want} expected, got {got}"))
}

/// Argument `i` as a number: a number, or a string that reads as one.
pub(crate) fn number(
    vm: &mut Vm,
    fs: u32,
    nargs: u32,
    i: u32,
    name: &str,
) -> Result<f64, LuaError> {
    let v = if i < nargs { vm.nat_arg(fs, nargs, i) } else { Value::Nil };
    match v {
        Value::Int(n) => Ok(n as f64),
        Value::Float(f) => Ok(f),
        Value::Str(s) => match luna_core::numeric::strtod_str(s.as_bytes()) {
            Some(f) => Ok(f),
            None => Err(type_error(vm, fs, nargs, i, name, "number")),
        },
        _ => Err(type_error(vm, fs, nargs, i, name, "number")),
    }
}

/// Argument `i` as bytes: a string, or a number in Lua's text for it.
pub(crate) fn string(
    vm: &mut Vm,
    fs: u32,
    nargs: u32,
    i: u32,
    name: &str,
) -> Result<Vec<u8>, LuaError> {
    let v = if i < nargs { vm.nat_arg(fs, nargs, i) } else { Value::Nil };
    match v {
        Value::Str(s) => Ok(s.as_bytes().to_vec()),
        Value::Int(n) => Ok(n.to_string().into_bytes()),
        Value::Float(f) => {
            let n = luna_core::numeric::Num::Float(f);
            Ok(luna_core::numeric::num_to_string_for(n, luna_core::numeric::FloatFmt::Legacy14)
                .into_bytes())
        }
        _ => Err(type_error(vm, fs, nargs, i, name, "string")),
    }
}

/// Argument `i` as `luaL_checkinteger` reads it: a number, truncated.
pub(crate) fn integer(
    vm: &mut Vm,
    fs: u32,
    nargs: u32,
    i: u32,
    name: &str,
) -> Result<i64, LuaError> {
    number(vm, fs, nargs, i, name).map(|f| f as i64)
}

/// Argument `i` as `luaL_checkoption` reads it: the index of the word in
/// `options` it names.
pub(crate) fn option(
    vm: &mut Vm,
    fs: u32,
    nargs: u32,
    i: u32,
    name: &str,
    options: &[&str],
) -> Result<usize, LuaError> {
    let word = string(vm, fs, nargs, i, name)?;
    match options.iter().position(|o| o.as_bytes() == word.as_slice()) {
        Some(at) => Ok(at),
        None => {
            let what = format!("invalid option '{}'", String::from_utf8_lossy(&word));
            Err(bad(vm, i, name, &what))
        }
    }
}
