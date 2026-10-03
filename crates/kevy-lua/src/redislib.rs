//! The `redis` table a script sees: the calls into the host, the reply
//! helpers, and the members Redis adds (log levels, replication targets,
//! the version, `set_repl`, `acl_check_cmd`, `setresp`).

use crate::dispatch;
use crate::errfmt;
use crate::host;
use luna_core::numeric::{FloatFmt, Num, num_to_string_for};
use luna_core::runtime::value::Value;
use luna_core::vm::error::LuaError;
use luna_core::vm::exec::Vm;

/// Raise Redis's error object for `msg` (`ERR msg`).
fn raise(vm: &mut Vm, msg: &[u8]) -> LuaError {
    LuaError(errfmt::error_object(vm, msg))
}

/// `lua_tointeger`: a number or a numeric string, truncated; anything else
/// is 0.
fn to_integer(v: Value) -> i64 {
    match v {
        Value::Int(n) => n,
        Value::Float(f) => f as i64,
        Value::Str(s) => luna_core::numeric::strtod_str(s.as_bytes()).map_or(0, |f| f as i64),
        _ => 0,
    }
}

/// `redis.log(level, ...)`: the remaining arguments that are strings or
/// numbers, joined by spaces, at the level.
fn r_log(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    if nargs < 2 {
        return Err(raise(vm, b"redis.log() requires two arguments or more."));
    }
    let level = match vm.nat_arg(fs, nargs, 0) {
        Value::Int(n) => n,
        Value::Float(f) => f as i64,
        Value::Str(s) => match luna_core::numeric::strtod_str(s.as_bytes()) {
            Some(f) => f as i64,
            None => return Err(raise(vm, b"First argument must be a number (log level).")),
        },
        _ => return Err(raise(vm, b"First argument must be a number (log level).")),
    };
    if !(0..=3).contains(&level) {
        return Err(raise(vm, b"Invalid log level."));
    }
    let mut msg = Vec::new();
    for i in 1..nargs {
        let piece = match vm.nat_arg(fs, nargs, i) {
            Value::Str(s) => s.as_bytes().to_vec(),
            Value::Int(n) => n.to_string().into_bytes(),
            Value::Float(f) => num_to_string_for(Num::Float(f), FloatFmt::Legacy14).into_bytes(),
            _ => continue,
        };
        if i != 1 {
            msg.push(b' ');
        }
        msg.extend_from_slice(&piece);
    }
    dispatch::with_current(|run| (run.hooks.log)(level as u8, &msg));
    Ok(0)
}

/// `redis.set_repl(flags)`: where the script's next writes are recorded.
fn r_set_repl(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    if nargs != 1 {
        return Err(raise(vm, b"redis.set_repl() requires one argument."));
    }
    let flags = to_integer(vm.nat_arg(fs, nargs, 0));
    if !(0..=3).contains(&flags) {
        let msg = b"Invalid replication flags. Use REPL_AOF, REPL_REPLICA, REPL_ALL or REPL_NONE.";
        return Err(raise(vm, msg));
    }
    dispatch::with_current(|run| (run.hooks.repl)(flags as u8));
    Ok(0)
}

/// `redis.acl_check_cmd(cmd, ...)`: whether the line may run; kevy has no
/// ACL, so a command that exists with a fitting argument count may.
fn r_acl_check_cmd(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    let argv = dispatch::command_args(vm, fs, nargs).map_err(|msg| raise(vm, msg))?;
    let refs: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
    let verdict = dispatch::with_current(|run| (run.hooks.check)(&refs)).unwrap_or(Ok(()));
    match verdict {
        Ok(()) => Ok(vm.nat_return(fs, &[Value::Bool(true)])),
        Err(msg) => Err(raise(vm, msg.as_bytes())),
    }
}

/// `redis.setresp(2 | 3)`: the protocol the script's calls reply in, for
/// the rest of this run.
fn r_setresp(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    if nargs != 1 {
        return Err(raise(vm, b"redis.setresp() requires one argument."));
    }
    let v = to_integer(vm.nat_arg(fs, nargs, 0));
    if v != 2 && v != 3 {
        return Err(raise(vm, b"RESP version must be 2 or 3."));
    }
    dispatch::with_current(|run| run.resp3.set(v == 3));
    Ok(0)
}

/// `redis.breakpoint()`: false, as when no debugging session is attached.
fn r_breakpoint(vm: &mut Vm, fs: u32, _nargs: u32) -> Result<u32, LuaError> {
    Ok(vm.nat_return(fs, &[Value::Bool(false)]))
}

/// `redis.debug(...)`: nothing, as when no debugging session is attached.
fn r_debug(_vm: &mut Vm, _fs: u32, _nargs: u32) -> Result<u32, LuaError> {
    Ok(0)
}

/// `major.minor.patch` as Redis's `REDIS_VERSION_NUM`, `0xMMmmpp`.
fn version_num(version: &str) -> i64 {
    let mut parts = version.split('.').map(|p| p.parse::<i64>().unwrap_or(0));
    let mut next = || parts.next().unwrap_or(0);
    (next() << 16) | (next() << 8) | next()
}

/// Install the `redis` table.
pub(crate) fn install(vm: &mut Vm, version: &str) {
    let fns: [(&str, luna_core::runtime::value::NativeFn); 12] = [
        ("call", dispatch::redis_call),
        ("pcall", dispatch::redis_pcall),
        ("status_reply", host::redis_status_reply),
        ("error_reply", host::redis_error_reply),
        ("sha1hex", host::redis_sha1hex),
        ("replicate_commands", host::redis_replicate_commands),
        ("log", r_log),
        ("set_repl", r_set_repl),
        ("acl_check_cmd", r_acl_check_cmd),
        ("setresp", r_setresp),
        ("breakpoint", r_breakpoint),
        ("debug", r_debug),
    ];
    let mut members: Vec<(&str, Value)> =
        fns.iter().map(|&(name, f)| (name, vm.native(f))).collect();
    let levels = [("LOG_DEBUG", 0), ("LOG_VERBOSE", 1), ("LOG_NOTICE", 2), ("LOG_WARNING", 3)];
    let repl = [
        ("REPL_NONE", 0),
        ("REPL_AOF", 1),
        ("REPL_SLAVE", 2),
        ("REPL_REPLICA", 2),
        ("REPL_ALL", 3),
    ];
    for (name, v) in levels.into_iter().chain(repl) {
        members.push((name, Value::Float(v as f64)));
    }
    members.push(("REDIS_VERSION", Value::Str(vm.heap.intern(version.as_bytes()))));
    members.push(("REDIS_VERSION_NUM", Value::Float(version_num(version) as f64)));
    let mut b = vm.new_table();
    for (name, v) in members {
        b = b.with(name, v);
    }
    let t = b.build();
    let _ = vm.set_global("redis", Value::Table(t));
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_num_packs_three_bytes() {
        assert_eq!(super::version_num("7.4.0"), 0x070400);
        assert_eq!(super::version_num("8.10.2"), 526_850);
    }
}
