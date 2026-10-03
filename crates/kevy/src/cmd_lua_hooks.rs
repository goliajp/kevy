//! What the server gives the scripts' runtime: where `redis.log` writes,
//! how `redis.acl_check_cmd` checks a line, and the `[lua]` settings.

use kevy_lua_host::LuaHost;
use kevy_store::Store;

/// The least severe level the server log takes, as [`log_rank`] ranks it.
pub(crate) static LOG_FLOOR: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(2);

pub(crate) fn log_rank(level: kevy_config::LogLevel) -> u8 {
    use kevy_config::LogLevel::{Debug, Error, Info, Trace, Warn};
    match level {
        Trace => 0,
        Debug => 1,
        Info => 2,
        Warn => 3,
        Error => 4,
        _ => 2,
    }
}

/// `redis.log`: Redis's debug and verbose are the server's debug, notice
/// its info, warning its warn.
pub(crate) fn script_log(level: u8, msg: &[u8]) {
    let rank = match level {
        0 | 1 => 1,
        2 => 2,
        _ => 3,
    };
    if rank >= LOG_FLOOR.load(std::sync::atomic::Ordering::Relaxed) {
        eprintln!("kevy: script: {}", String::from_utf8_lossy(msg));
    }
}

/// `redis.acl_check_cmd`: kevy has no ACL, so a line passes when the
/// command exists and its argument count fits.
pub(crate) fn acl_check(argv: &[&[u8]]) -> Result<(), &'static str> {
    match crate::script_rules::check(argv) {
        Err(crate::script_rules::Refusal::Unknown) => {
            Err("Invalid command passed to redis.acl_check_cmd()")
        }
        Err(crate::script_rules::Refusal::Arity) => {
            Err("Wrong number of args for redis.acl_check_cmd()")
        }
        _ => Ok(()),
    }
}

/// Read `[lua] time_limit_ms` + `[lua] allow_dialects`
/// from the live config at first-EVAL time. Operators who
/// hot-reload `[lua]` settings after the first EVAL need to also
/// SCRIPT FLUSH (drops the per-dialect Vm pool) or restart the
/// server.
pub(crate) fn apply_lua_config(host: &mut LuaHost<Store>, cfg: &kevy_config::Config) {
    // Translate ms → instruction budget. Rough conservative
    // calibration: 40 000 instr/ms on M-series hardware (the same
    // ratio implied by the original 200 M / 5000 ms default).
    if cfg.lua.time_limit_ms > 0 {
        let budget = (cfg.lua.time_limit_ms as i64).saturating_mul(40_000);
        host.set_instr_budget(budget);
    } else {
        host.set_instr_budget(0); // unlimited
    }
    if !cfg.lua.allow_dialects.is_empty() {
        let versions: Vec<kevy_lua::LuaVersion> = cfg
            .lua
            .allow_dialects
            .iter()
            .filter_map(|s| match s.as_str() {
                "5.1" | "51" => Some(kevy_lua::LuaVersion::Lua51),
                "5.2" | "52" => Some(kevy_lua::LuaVersion::Lua52),
                "5.3" | "53" => Some(kevy_lua::LuaVersion::Lua53),
                "5.4" | "54" => Some(kevy_lua::LuaVersion::Lua54),
                "5.5" | "55" => Some(kevy_lua::LuaVersion::Lua55),
                _ => None,
            })
            .collect();
        if !versions.is_empty() {
            host.set_allowed_dialects(&versions);
        }
    }
}
