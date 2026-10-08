//! Host-dispatch plumbing — the real `redis.call` / `redis.pcall`.
//!
//! The `redis.call` native fn calls a host-side closure that returns
//! RESP reply bytes. In the kevy-rt integration that closure
//! reaches the normal command dispatch path; in tests it's a stub
//! in-memory keyspace.
//!
//! ## Flow
//!
//! 1. `Bridge::new(dispatch)` stores `Rc<dyn Fn(&[&[u8]], bool) -> Vec<u8>>`
//!    (the flag is `read_only`, see [`DispatchFn`]).
//! 2. Each script runs inside [`with_run`], which puts the handle, the
//!    read-only flag and the `os.clock` source where the natives find
//!    them; nothing of the host's is visible to the script.
//! 3. `redis_call` / `redis_pcall` native fns:
//!    - read the dispatch handle from the running script's [`Run`],
//!    - collect Lua arg values into `Vec<Vec<u8>>` (binary-safe via
//!      `Value::Str(..).as_bytes()`),
//!    - call the host fn with `&[&[u8]]`,
//!    - parse the RESP reply bytes back into a `Value` and return it.
//!
//! ## RESP → Lua marshaling
//!
//! Symmetric inverse of `crate::marshal`:
//!
//! | RESP                      | Lua (`call`)                | Lua (`pcall`)            |
//! |---------------------------|-----------------------------|--------------------------|
//! | `+OK\r\n`                 | `{ok = "OK"}` table         | same                     |
//! | `-CODE msg\r\n`           | raise `{err = "CODE msg"}`  | `{err = "CODE msg"}`     |
//! | `:N\r\n`                  | integer                     | same                     |
//! | `$N\r\n…\r\n`             | string                      | same                     |
//! | `$-1\r\n`                 | boolean `false`             | same                     |
//! | `*N\r\n…`                 | 1-indexed table             | same                     |
//!
//! After `redis.setresp(3)` the RESP3 types (maps, sets, doubles, …) are
//! converted by `crate::resp3_parse`.

use crate::errfmt;
use luna_core::runtime::value::Value;
use luna_core::vm::error::LuaError;
use luna_core::vm::exec::Vm;
use std::cell::RefCell;
use std::rc::Rc;

/// Dispatch callable shape. The `read_only` flag is set by
/// [`crate::Bridge::eval_ro`] / [`crate::Bridge::evalsha_ro`]; the
/// dispatcher is responsible for rejecting write commands with
/// `-ERR Write commands are not allowed from read-only scripts.\r\n` (kevy-rt
/// owns the canonical command-flag table and does this check
/// natively). Tests provide a minimal in-memory dispatcher that
/// hard-codes a few write commands.
pub type DispatchFn = dyn Fn(&[&[u8]], bool) -> Vec<u8>;

/// The boxed handle a [`crate::Bridge`] owns and lends to each run.
pub type DispatchHandle = Rc<DispatchFn>;

/// What the running script's natives reach: the host's dispatch, whether
/// the run is read-only, and the clock behind `os.clock`.
pub(crate) struct Run {
    pub(crate) f: DispatchHandle,
    pub(crate) read_only: bool,
    pub(crate) hooks: Hooks,
    /// `redis.setresp(3)`: the script's calls are answered in RESP3.
    pub(crate) resp3: std::cell::Cell<bool>,
    /// The run started with an instruction budget.
    pub(crate) budgeted: bool,
}

/// What the host lends a run besides its dispatch (see the setters on
/// [`crate::Bridge`]).
#[derive(Clone, Copy)]
pub(crate) struct Hooks {
    pub(crate) clock: fn() -> f64,
    pub(crate) log: fn(u8, &[u8]),
    pub(crate) repl: fn(u8),
    pub(crate) check: fn(&[&[u8]]) -> Result<(), &'static str>,
}

/// The running script's hooks and protocol, or `None` outside a run.
pub(crate) fn with_current<R>(f: impl FnOnce(&Run) -> R) -> Option<R> {
    RUN.with(|r| r.borrow().as_ref().map(f))
}

thread_local! {
    static RUN: RefCell<Option<Run>> = const { RefCell::new(None) };
}

/// Run `f`, a script, with `run` in reach of its natives.
/// Run `f` with `run` lent to the script's natives; also whether the
/// script switched to RESP3 with `redis.setresp(3)`, which changes how its
/// booleans are answered.
pub(crate) fn with_run<R>(run: Run, f: impl FnOnce() -> R) -> (R, bool) {
    let prev = RUN.with(|r| r.replace(Some(run)));
    let out = f();
    let ran = RUN.with(|r| std::mem::replace(&mut *r.borrow_mut(), prev));
    (out, ran.is_some_and(|run| run.resp3.get()))
}

/// Whether the run's instruction budget has run out. luna-core clears a spent
/// budget, so a script that caught the error with `pcall` would run on
/// unbounded; this re-arms a budget of one instruction, so the next one
/// raises the error again. Called by the `pcall` and `xpcall` wrappers
/// when the call they wrap failed.
pub(crate) fn budget_spent(vm: &mut Vm, fs: u32, _nargs: u32) -> Result<u32, LuaError> {
    let spent =
        with_current(|run| run.budgeted).unwrap_or(false) && vm.instr_budget_remaining().is_none();
    if spent {
        vm.set_instr_budget(Some(1));
    }
    Ok(vm.nat_return(fs, &[Value::Bool(spent)]))
}

/// `os.clock()`: seconds of CPU time, from the host's clock.
pub(crate) fn os_clock(vm: &mut Vm, fs: u32, _nargs: u32) -> Result<u32, LuaError> {
    let secs = with_current(|run| (run.hooks.clock)()).unwrap_or(0.0);
    Ok(vm.nat_return(fs, &[Value::Float(secs)]))
}

// ─────────────────────────────────────────────────────────────────────
// `redis.call` / `redis.pcall` — real implementations
// ─────────────────────────────────────────────────────────────────────

/// The `call` form: an error reply (one starting with `-`) is raised as
/// Redis's error object `{err = "CODE msg"}`, which the script can catch.
pub(crate) fn redis_call(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    let reply = invoke_dispatch(vm, fs, nargs);
    if reply.starts_with(b"-") {
        return Err(LuaError(errfmt::error_object(vm, &reply)));
    }
    let v = parse_resp_value(vm, &reply, &mut 0)?;
    Ok(vm.nat_return(fs, &[v]))
}

/// The `pcall` form: an error reply is returned as the same error object
/// `redis.call` would raise; one the command answered with is also marked
/// `ignore_error_stats_update`, as Redis marks it, unlike a complaint
/// about the arguments.
pub(crate) fn redis_pcall(vm: &mut Vm, fs: u32, nargs: u32) -> Result<u32, LuaError> {
    let checked = command_args(vm, fs, nargs).is_ok();
    let reply = invoke_dispatch(vm, fs, nargs);
    if reply.starts_with(b"-") {
        let t = errfmt::error_object(vm, &reply);
        if checked && let Value::Table(t) = t {
            let marked = errfmt::marked(vm, t);
            return Ok(vm.nat_return(fs, &[marked]));
        }
        return Ok(vm.nat_return(fs, &[t]));
    }
    let v = parse_resp_value(vm, &reply, &mut 0)?;
    Ok(vm.nat_return(fs, &[v]))
}

// ─────────────────────────────────────────────────────────────────────
// helpers
// ─────────────────────────────────────────────────────────────────────

/// Check and collect the arguments, then dispatch. The argument checks
/// answer as error replies, the way Redis words them.
fn invoke_dispatch(vm: &Vm, fs: u32, nargs: u32) -> Vec<u8> {
    let Some((dispatch, read_only)) =
        RUN.with(|r| r.borrow().as_ref().map(|run| (Rc::clone(&run.f), run.read_only)))
    else {
        return b"-ERR redis.call: kevy host dispatch not installed\r\n".to_vec();
    };
    let argv = match command_args(vm, fs, nargs) {
        Ok(a) => a,
        Err(msg) => return [b"-ERR ".as_slice(), msg, b"\r\n"].concat(),
    };
    let arg_refs: Vec<&[u8]> = argv.iter().map(|v| v.as_slice()).collect();
    dispatch(&arg_refs, read_only)
}

/// The arguments of a `redis.call`-style line, or Redis's complaint about
/// them: none at all, or one that is neither a string nor a number.
pub(crate) fn command_args(vm: &Vm, fs: u32, nargs: u32) -> Result<Vec<Vec<u8>>, &'static [u8]> {
    if nargs == 0 {
        return Err(b"Please specify at least one argument for this redis lib call");
    }
    (0..nargs)
        .map(|i| match vm.nat_arg(fs, nargs, i) {
            Value::Str(s) => Ok(s.as_bytes().to_vec()),
            Value::Int(n) => Ok(n.to_string().into_bytes()),
            Value::Float(f) => Ok(number_arg(f)),
            _ => Err(b"Lua redis lib command arguments must be strings or integers".as_slice()),
        })
        .collect()
}

/// A number argument as Redis writes it: as an integer when the double is
/// one and lies within half of `i64`'s range, otherwise fpconv's digits.
fn number_arg(f: f64) -> Vec<u8> {
    const HALF: f64 = (i64::MAX / 2) as f64;
    if (-HALF..=HALF).contains(&f) && (f as i64) as f64 == f {
        return (f as i64).to_string().into_bytes();
    }
    let mut out = Vec::with_capacity(24);
    kevy_num::write_grisu2(&mut out, f);
    out
}

/// Parse a single RESP value starting at `bytes[*pos]`, advancing
/// `*pos`. Recursive on arrays. Returns Lua-side Value per the
/// marshaling table.
pub(crate) fn parse_resp_value(
    vm: &mut Vm,
    bytes: &[u8],
    pos: &mut usize,
) -> Result<Value, LuaError> {
    if *pos >= bytes.len() {
        return Err(LuaError(Value::Str(vm.heap.intern(b"redis.call: empty RESP reply"))));
    }
    let tag = bytes[*pos];
    *pos += 1;
    match tag {
        b'+' => {
            // Simple string `+OK\r\n` → {ok="OK"} table.
            let line = read_line(bytes, pos)?;
            let s = Value::Str(vm.heap.intern(&line));
            let t = vm.new_table().with("ok", s).build();
            Ok(Value::Table(t))
        }
        b'-' => {
            // An error inside an array (EXEC's) → {err="..."} table.
            let line = read_line(bytes, pos)?;
            let s = Value::Str(vm.heap.intern(&line));
            Ok(Value::Table(vm.new_table().with("err", s).build()))
        }
        b':' => {
            // Integer.
            parse_int_line(vm, bytes, pos, b"redis.call: invalid integer reply").map(Value::Int)
        }
        b'$' => parse_bulk(vm, bytes, pos),
        b'*' => parse_array(vm, bytes, pos),
        _ => crate::resp3_parse::value(vm, tag, bytes, pos),
    }
}

/// Read one CRLF line and parse it as a decimal integer; `msg` is the
/// error payload for a malformed line.
pub(crate) fn parse_int_line(
    vm: &mut Vm,
    bytes: &[u8],
    pos: &mut usize,
    msg: &'static [u8],
) -> Result<i64, LuaError> {
    let line = read_line(bytes, pos)?;
    std::str::from_utf8(&line)
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .ok_or_else(|| LuaError(Value::Str(vm.heap.intern(msg))))
}

/// Bulk string `$N\r\nbytes\r\n` or nil bulk `$-1\r\n` (→ `false`).
fn parse_bulk(vm: &mut Vm, bytes: &[u8], pos: &mut usize) -> Result<Value, LuaError> {
    let n = parse_int_line(vm, bytes, pos, b"redis.call: invalid bulk length")?;
    if n < 0 {
        return Ok(Value::Bool(false));
    }
    let len = n as usize;
    if *pos + len + 2 > bytes.len() {
        return Err(LuaError(Value::Str(vm.heap.intern(b"redis.call: truncated bulk reply"))));
    }
    let payload = &bytes[*pos..*pos + len];
    let v = Value::Str(vm.heap.intern(payload));
    *pos += len + 2; // skip payload + \r\n
    Ok(v)
}

/// Array `*N\r\n…` → 1-based Lua table; nil array (→ `false`).
fn parse_array(vm: &mut Vm, bytes: &[u8], pos: &mut usize) -> Result<Value, LuaError> {
    let n = parse_int_line(vm, bytes, pos, b"redis.call: invalid array length")?;
    if n < 0 {
        return Ok(Value::Bool(false));
    }
    let count = n as usize;
    let mut entries: Vec<(i64, Value)> = Vec::with_capacity(count);
    for i in 0..count {
        let v = parse_resp_value(vm, bytes, pos)?;
        entries.push(((i + 1) as i64, v));
    }
    let mut b = vm.new_table();
    for (k, v) in entries {
        b = b.with(k, v);
    }
    Ok(Value::Table(b.build()))
}

/// Read until `\r\n`, advancing `pos` past the CRLF. Returns the
/// bytes before the CRLF.
pub(crate) fn read_line(bytes: &[u8], pos: &mut usize) -> Result<Vec<u8>, LuaError> {
    let start = *pos;
    while *pos + 1 < bytes.len() {
        if bytes[*pos] == b'\r' && bytes[*pos + 1] == b'\n' {
            let line = bytes[start..*pos].to_vec();
            *pos += 2;
            return Ok(line);
        }
        *pos += 1;
    }
    Err(LuaError(Value::Nil))
}
