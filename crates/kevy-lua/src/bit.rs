//! The `bit` library Redis gives scripts (LuaBitOp's functions): 32-bit
//! operations on Lua numbers, results as signed 32-bit integers.

use crate::args;
use luna_core::runtime::value::Value;
use luna_core::vm::error::LuaError;
use luna_core::vm::exec::Vm;

/// A number as LuaBitOp sees it: added to 2^52 + 2^51, which leaves the
/// value rounded to an integer (ties to even) in the low 32 bits of the
/// double, read back as signed.
fn tobit(f: f64) -> i32 {
    (f + 6_755_399_441_055_744.0).to_bits() as u32 as i32
}

fn arg(vm: &mut Vm, fs: u32, nargs: u32, i: u32, name: &str) -> Result<i32, LuaError> {
    args::number(vm, fs, nargs, i, name).map(tobit)
}

fn ret(vm: &mut Vm, fs: u32, b: i32) -> Result<u32, LuaError> {
    Ok(vm.nat_return(fs, &[Value::Float(f64::from(b))]))
}

fn b_tobit(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    let b = arg(vm, fs, nargs, 0, "tobit")?;
    ret(vm, fs, b)
}

fn b_bnot(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    let b = arg(vm, fs, nargs, 0, "bnot")?;
    ret(vm, fs, !b)
}

fn b_bswap(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    let b = arg(vm, fs, nargs, 0, "bswap")?;
    ret(vm, fs, b.swap_bytes())
}

fn fold(
    vm: &mut Vm,
    fs: u32,
    nargs: u32,
    name: &str,
    op: fn(i32, i32) -> i32,
) -> Result<u32, LuaError> {
    let mut acc = arg(vm, fs, nargs, 0, name)?;
    for i in 1..nargs {
        acc = op(acc, arg(vm, fs, nargs, i, name)?);
    }
    ret(vm, fs, acc)
}

fn b_band(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    fold(vm, fs, nargs, "band", |a, b| a & b)
}

fn b_bor(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    fold(vm, fs, nargs, "bor", |a, b| a | b)
}

fn b_bxor(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    fold(vm, fs, nargs, "bxor", |a, b| a ^ b)
}

/// A shift: the count is converted the same way and only its low 5 bits
/// count.
fn shift(
    vm: &mut Vm,
    fs: u32,
    nargs: u32,
    name: &str,
    op: fn(i32, u32) -> i32,
) -> Result<u32, LuaError> {
    let b = arg(vm, fs, nargs, 0, name)?;
    let n = arg(vm, fs, nargs, 1, name)? as u32 & 31;
    ret(vm, fs, op(b, n))
}

fn b_lshift(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    shift(vm, fs, nargs, "lshift", |b, n| ((b as u32) << n) as i32)
}

fn b_rshift(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    shift(vm, fs, nargs, "rshift", |b, n| ((b as u32) >> n) as i32)
}

fn b_arshift(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    shift(vm, fs, nargs, "arshift", |b, n| b >> n)
}

fn b_rol(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    shift(vm, fs, nargs, "rol", |b, n| (b as u32).rotate_left(n) as i32)
}

fn b_ror(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    shift(vm, fs, nargs, "ror", |b, n| (b as u32).rotate_right(n) as i32)
}

/// `bit.tohex(x [, n])`: the low `|n|` hex digits (8 by default, at most
/// 8), upper case when `n` is negative.
fn b_tohex(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    let b = arg(vm, fs, nargs, 0, "tohex")? as u32;
    let n = if nargs < 2 { 8 } else { arg(vm, fs, nargs, 1, "tohex")? };
    let digits: &[u8; 16] = if n < 0 { b"0123456789ABCDEF" } else { b"0123456789abcdef" };
    let width = n.unsigned_abs().min(8) as usize;
    let text: Vec<u8> = (0..width).rev().map(|k| digits[(b >> (4 * k) & 15) as usize]).collect();
    let s = Value::Str(vm.heap.intern(&text));
    Ok(vm.nat_return(fs, &[s]))
}

/// Install `bit` as a global.
pub(crate) fn install(vm: &mut Vm) {
    let fns: [(&str, luna_core::runtime::value::NativeFn); 12] = [
        ("tobit", b_tobit),
        ("tohex", b_tohex),
        ("bnot", b_bnot),
        ("band", b_band),
        ("bor", b_bor),
        ("bxor", b_bxor),
        ("lshift", b_lshift),
        ("rshift", b_rshift),
        ("arshift", b_arshift),
        ("rol", b_rol),
        ("ror", b_ror),
        ("bswap", b_bswap),
    ];
    let entries = fns.map(|(name, f)| (name, vm.native(f)));
    let t = vm.table_of(entries);
    let _ = vm.set_global("bit", Value::Table(t));
}

#[cfg(test)]
mod tests {
    use super::tobit;

    #[test]
    fn conversion_rounds_ties_to_even_and_wraps() {
        assert_eq!([tobit(2.5), tobit(1.5), tobit(-0.5), tobit(-1.5)], [2, 2, 0, -2]);
        assert_eq!(tobit(4_294_967_296.0 + 5.0), 5);
        assert_eq!(tobit(2_147_483_648.0), i32::MIN);
        assert_eq!(tobit(1e20), 2_025_163_840);
        assert_eq!(tobit(f64::NAN), 0);
    }
}
