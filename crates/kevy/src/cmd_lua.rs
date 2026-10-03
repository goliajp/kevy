//! `EVAL` / `EVALSHA` / `EVAL_RO` / `EVALSHA_RO` / `SCRIPT` command
//! handlers — wires kevy-lua-host's `LuaHost<Store>` into
//! the kevy dispatch table.
//!
//! ## Per-shard `LuaHost`
//!
//! `LuaHost<Store>` is created lazily on the first EVAL hitting a
//! given shard and reused thereafter. It cannot live in the shard
//! zone (`ShardCtx`): a `LuaHost` is `!Send` (luna-core's `Vm` holds `Rc`s
//! and raw GC pointers) while `kevy_rt::Commands` requires `Send`, so
//! the host parks in [`kevy_lua_host::with_thread_host`]'s per-thread
//! slot — thread == shard under thread-per-core, same isolation. The
//! dispatch closure captures `Arc<RuntimeState>` + the owning shard's
//! id at build time.
//!
//! ## Re-entrancy: EVAL inside EVAL → `-ERR`
//!
//! Nested EVAL (a Lua script calls `redis.call('EVAL', ...)` which
//! routes back through `dispatch_lua`) finds the thread slot already
//! borrowed and surfaces as
//! an `-ERR EVAL inside EVAL is not supported…` error. Real Redis
//! doesn't permit nested EVAL either (the inner call gets a similar
//! error).

use crate::cmd::wrong_args;
use crate::state::{Ctx, RuntimeState};
use kevy_lua_host::LuaHost;
use kevy_resp::{ArgvView, encode_error};
use kevy_store::Store;
use std::sync::Arc;

/// Build a `LuaHost<Store>` whose dispatch closure routes redis.call
/// argv through `crate::dispatch::dispatch_into` against the host
/// `&mut Store`. `my_shard` is the owning shard's id, captured for
/// the cross-shard target check (the closure outlives any one `Ctx`).
fn make_lua_host(state: Arc<RuntimeState>, my_shard: usize) -> LuaHost<Store> {
    let cfg = state.config();
    let mut host = LuaHost::<Store>::new(move |store, argv, read_only| {
        crate::cmd_lua_call::lua_redis_call(&state, my_shard, store, argv, read_only)
    });
    apply_lua_config(&mut host, &cfg);
    // os.clock is the process's CPU time, as C's clock() in Redis
    host.set_os_clock(|| kevy_sys::process_cpu_ns().map_or(0.0, |ns| ns as f64 / 1e9));
    host
}

/// Read `[lua] time_limit_ms` + `[lua] allow_dialects`
/// from the live config at first-EVAL time. Operators who
/// hot-reload `[lua]` settings after the first EVAL need to also
/// SCRIPT FLUSH (drops the per-dialect Vm pool) or restart the
/// server.
fn apply_lua_config(host: &mut LuaHost<Store>, cfg: &kevy_config::Config) {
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

/// Run `f` with the per-shard `LuaHost` (parked in the kevy-lua-host
/// thread slot — see the module doc). Returns `None` if the host is
/// already borrowed (re-entrant EVAL).
fn with_host<R>(ctx: &Ctx<'_>, f: impl FnOnce(&mut LuaHost<Store>) -> R) -> Option<R> {
    kevy_lua_host::with_thread_host(
        || make_lua_host(Arc::clone(ctx.state), ctx.shard.shard_id()),
        |h| {
            sync_with_catalog(ctx, h);
            f(h)
        },
    )
}

thread_local! {
    /// The catalog's `(flushes, evictions)` this thread's host last saw.
    static SEEN: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
}

/// After a `SCRIPT FLUSH` anywhere, drop this shard's VMs; after an
/// eviction, the functions it compiled for scripts no longer cached.
fn sync_with_catalog(ctx: &Ctx<'_>, h: &mut LuaHost<Store>) {
    let scripts = &ctx.state.catalogs.scripts;
    let now = scripts.epoch();
    let seen = SEEN.get();
    if now == seen {
        return;
    }
    if now.0 != seen.0 {
        h.script_flush(kevy_lua::FlushMode::Sync);
    } else {
        h.retain(|sha| scripts.contains(sha));
    }
    SEEN.set(now);
}

fn emit_reentry_err(out: &mut Vec<u8>) {
    encode_error(out, "ERR EVAL inside EVAL is not supported in v1.27");
}

/// Dispatch entry for Lua-scripting commands. Returns `true` when
/// the command was recognised (handler ran, reply appended to
/// `out`).
pub(crate) fn dispatch_lua<A: ArgvView + ?Sized>(
    ctx: &Ctx<'_>,
    cmd: &[u8],
    store: &mut Store,
    args: &A,
    out: &mut Vec<u8>,
) -> bool {
    match cmd {
        b"EVAL" => {
            cmd_eval(ctx, store, args, out, /* read_only */ false);
            true
        }
        b"EVAL_RO" => {
            cmd_eval(ctx, store, args, out, /* read_only */ true);
            true
        }
        b"EVALSHA" => {
            cmd_evalsha(ctx, store, args, out, /* read_only */ false);
            true
        }
        b"EVALSHA_RO" => {
            cmd_evalsha(ctx, store, args, out, /* read_only */ true);
            true
        }
        b"SCRIPT" => {
            cmd_script(ctx, args, out);
            true
        }
        _ => false,
    }
}

// ─────────────────────────────────────────────────────────────────────
// EVAL / EVAL_RO
// ─────────────────────────────────────────────────────────────────────

fn cmd_eval<A: ArgvView + ?Sized>(
    ctx: &Ctx<'_>,
    store: &mut Store,
    args: &A,
    out: &mut Vec<u8>,
    read_only: bool,
) {
    if args.len() < 3 {
        wrong_args(out, if read_only { "eval_ro" } else { "eval" });
        return;
    }
    let script: &[u8] = args.get(1).unwrap_or(b"");
    let Some((keys, argv)) = parse_eval_keys_argv(ctx, args, out) else {
        return;
    };
    let sha = kevy_lua::sha1::sha1(script);
    let reply = with_host(ctx, |h| {
        // Redis caches a script once it compiles, before it runs
        if let Err(reply) = h.compile(sha, script) {
            return reply;
        }
        ctx.state.catalogs.scripts.note_eval(sha, script);
        run(ctx, h, store, &Call { sha, script, keys: &keys, argv: &argv, read_only })
    });
    match reply {
        Some(bytes) => out.extend_from_slice(&bytes),
        None => emit_reentry_err(out),
    }
}

/// One script run: which script, its keys and arguments, and whether the
/// command was the `_RO` form.
struct Call<'a> {
    sha: [u8; 20],
    script: &'a [u8],
    keys: &'a [&'a [u8]],
    argv: &'a [&'a [u8]],
    read_only: bool,
}

fn run(ctx: &Ctx<'_>, h: &mut LuaHost<Store>, store: &mut Store, c: &Call<'_>) -> Vec<u8> {
    let flags = match kevy_lua::script_flags(c.script) {
        Ok(f) => f,
        Err(reply) => return reply,
    };
    let mut gates = match before_run(ctx, store, flags, c.read_only) {
        Ok(g) => g,
        Err(reply) => return reply,
    };
    let bits = ctx.shard.gate_bits(ctx.state);
    use crate::state::{IDX_NONEMPTY, TABLE_NONEMPTY, VIEW_NONEMPTY};
    gates.upkeep = bits & (IDX_NONEMPTY | TABLE_NONEMPTY | VIEW_NONEMPTY) != 0;
    let upkeep = gates.upkeep;
    let read_only = c.read_only || flags.is_some_and(|f| f.no_writes());
    // the script is recorded by what its writes did, not by its text
    kevy_rt::propagation::script_begin();
    let reply = crate::cmd_lua_call::with_gates(gates, || {
        if read_only {
            h.eval_known_ro(store, c.sha, c.script, c.keys, c.argv)
        } else {
            h.eval_known(store, c.sha, c.script, c.keys, c.argv)
        }
    });
    kevy_rt::propagation::script_end();
    if upkeep {
        written_upkeep(ctx, store, bits);
    }
    reply
}

/// What a write does to the indexes, tables and views kept beside the
/// data, done for every key the script wrote.
fn written_upkeep(ctx: &Ctx<'_>, store: &mut Store, bits: u32) {
    use crate::state::{IDX_NONEMPTY, TABLE_NONEMPTY, VIEW_NONEMPTY};
    let keys = crate::cmd_lua_call::take_written();
    for key in &keys {
        if bits & IDX_NONEMPTY != 0 {
            crate::index_runtime::on_write(ctx, store, key);
        }
        if bits & TABLE_NONEMPTY != 0 {
            crate::table_runtime::on_write(ctx, store, key);
        }
    }
    if bits & VIEW_NONEMPTY != 0 && !keys.is_empty() {
        crate::view_runtime::on_write(ctx);
    }
}

/// The replies a write and a read would get from the role gates now:
/// each `None` when its gate is down, which is one atomic load.
fn role_gates(ctx: &Ctx<'_>) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    let bits = ctx.shard.gate_bits(ctx.state);
    let repl = &ctx.state.replication;
    let write = if bits & crate::state::WRITE_GATED == 0 {
        None
    } else {
        let lag = ctx.state.config().replication.min_replicas_max_lag_ms;
        repl.write_denied_reply(|| ctx.shard.healthy_replica_count(lag))
    };
    let read = if bits & crate::state::READ_GATED == 0 { None } else { repl.read_denied_reply() };
    (write, read)
}

/// The role gates as this shard sees them now and, for a script whose
/// shebang declares its flags, Redis's checks before it runs, in Redis's
/// order. A script without a shebang meets the gates command by command.
fn before_run(
    ctx: &Ctx<'_>,
    store: &mut Store,
    flags: Option<kevy_lua::ScriptFlags>,
    read_only: bool,
) -> Result<crate::cmd_lua_call::ScriptGates, Vec<u8>> {
    // a script the primary sent is applied as it ran there
    if kevy_rt::ReplicatedApplyGuard::active() {
        return Ok(crate::cmd_lua_call::ScriptGates::default());
    }
    let (write, read) = role_gates(ctx);
    let Some(f) = flags else {
        return Ok(crate::cmd_lua_call::ScriptGates { write, read, ..Default::default() });
    };
    if f.no_cluster() && ctx.state.config().cluster.enabled {
        return Err(b"-ERR Can not run script on cluster, 'no-cluster' flag is set.\r\n".to_vec());
    }
    if let (false, Some(r)) = (f.allow_stale(), &read) {
        return Err(r.clone());
    }
    if !f.no_writes() {
        if let Some(w) = write.as_ref().filter(|w| w.starts_with(b"-READONLY")) {
            return Err(w.clone());
        }
        if read_only {
            return Err(
                b"-ERR Can not execute a script with write flag using *_ro command.\r\n".to_vec()
            );
        }
        if let Some(w) = &write {
            return Err(w.clone());
        }
        if !f.allow_oom() && store.precheck_needed() && store.precheck_for_write().is_err() {
            let text = if store.memory_refused() {
                crate::mem_guard::OVER_BUDGET_ERR
            } else {
                crate::cmd::OOM_ERR
            };
            return Err(format!("-{text}\r\n").into_bytes());
        }
    }
    Ok(crate::cmd_lua_call::ScriptGates {
        write,
        read,
        allow_oom: f.allow_oom(),
        ..Default::default()
    })
}

// ─────────────────────────────────────────────────────────────────────
// EVALSHA / EVALSHA_RO
// ─────────────────────────────────────────────────────────────────────

fn cmd_evalsha<A: ArgvView + ?Sized>(
    ctx: &Ctx<'_>,
    store: &mut Store,
    args: &A,
    out: &mut Vec<u8>,
    read_only: bool,
) {
    if args.len() < 3 {
        wrong_args(out, if read_only { "evalsha_ro" } else { "evalsha" });
        return;
    }
    let sha_hex: &[u8] = args.get(1).unwrap_or(b"");
    let Some(sha) = kevy_lua::sha1::parse_hex(sha_hex) else {
        encode_error(out, "NOSCRIPT No matching script. Please use EVAL.");
        return;
    };
    let Some((keys, argv)) = parse_eval_keys_argv(ctx, args, out) else {
        return;
    };
    let Some(source) = ctx.state.catalogs.scripts.get(&sha) else {
        encode_error(out, "NOSCRIPT No matching script. Please use EVAL.");
        return;
    };
    let call = Call { sha, script: &source, keys: &keys, argv: &argv, read_only };
    match with_host(ctx, |h| run(ctx, h, store, &call)) {
        Some(bytes) => out.extend_from_slice(&bytes),
        None => emit_reentry_err(out),
    }
}

// ─────────────────────────────────────────────────────────────────────
// SCRIPT subcommands
// ─────────────────────────────────────────────────────────────────────

fn cmd_script<A: ArgvView + ?Sized>(ctx: &Ctx<'_>, args: &A, out: &mut Vec<u8>) {
    if args.len() < 2 {
        wrong_args(out, "script");
        return;
    }
    let sub_upper: Vec<u8> =
        args.get(1).unwrap_or(b"").iter().map(|b| b.to_ascii_uppercase()).collect();
    match sub_upper.as_slice() {
        b"LOAD" => script_load(ctx, args, out),
        b"EXISTS" => script_exists(ctx, args, out),
        b"FLUSH" => script_flush(ctx, args, out),
        _ => encode_error(out, "ERR SCRIPT subcommand must be one of LOAD, EXISTS, FLUSH"),
    }
}

fn script_load<A: ArgvView + ?Sized>(ctx: &Ctx<'_>, args: &A, out: &mut Vec<u8>) {
    if args.len() != 3 {
        wrong_args(out, "script|load");
        return;
    }
    let source = args.get(2).unwrap_or(b"");
    let sha = kevy_lua::sha1::sha1(source);
    // compiled here so a syntax error answers now, as in Redis
    match with_host(ctx, |h| h.compile(sha, source)) {
        None => return emit_reentry_err(out),
        Some(Err(reply)) => return out.extend_from_slice(&reply),
        Some(Ok(())) => ctx.state.catalogs.scripts.note_load(sha, source),
    }
    let hex = kevy_lua::sha1::hex(&sha);
    out.push(b'$');
    out.extend_from_slice(b"40\r\n");
    out.extend_from_slice(&hex);
    out.extend_from_slice(b"\r\n");
}

fn script_exists<A: ArgvView + ?Sized>(ctx: &Ctx<'_>, args: &A, out: &mut Vec<u8>) {
    if args.len() < 3 {
        wrong_args(out, "script|exists");
        return;
    }
    let count = args.len() - 2;
    out.extend_from_slice(format!("*{count}\r\n").as_bytes());
    for i in 2..args.len() {
        let hit = kevy_lua::sha1::parse_hex(args.get(i).unwrap_or(b""))
            .is_some_and(|sha| ctx.state.catalogs.scripts.contains(&sha));
        out.extend_from_slice(if hit { b":1\r\n" } else { b":0\r\n" });
    }
}

fn script_flush<A: ArgvView + ?Sized>(ctx: &Ctx<'_>, args: &A, out: &mut Vec<u8>) {
    // `SYNC` and `ASYNC` both clear at once: there is nothing to defer
    if args.len() == 3 {
        let mode = args.get(2).unwrap_or(b"");
        if !mode.eq_ignore_ascii_case(b"SYNC") && !mode.eq_ignore_ascii_case(b"ASYNC") {
            encode_error(out, "ERR SCRIPT FLUSH mode must be SYNC or ASYNC");
            return;
        }
    } else if args.len() != 2 {
        wrong_args(out, "script|flush");
        return;
    }
    // every shard drops its VMs before its next script (see `with_host`)
    ctx.state.catalogs.scripts.flush();
    out.extend_from_slice(b"+OK\r\n");
}

// ─────────────────────────────────────────────────────────────────────
// helpers
// ─────────────────────────────────────────────────────────────────────

/// Shared EVAL / EVALSHA prelude: parse `numkeys`, collect the
/// `KEYS` / `ARGV` slices, and run the cluster cross-slot check.
/// KEYS / ARGV borrowed slices for one EVAL invocation.
type KeysArgv<'a> = (Vec<&'a [u8]>, Vec<&'a [u8]>);

/// `None` = an error reply was already appended to `out`.
fn parse_eval_keys_argv<'a, A: ArgvView + ?Sized>(
    ctx: &Ctx<'_>,
    args: &'a A,
    out: &mut Vec<u8>,
) -> Option<KeysArgv<'a>> {
    let numkeys = match kevy_verbs::args::arg_i64(args.get(2).unwrap_or(b"")) {
        Some(n) if n < 0 => {
            encode_error(out, "ERR Number of keys can't be negative");
            return None;
        }
        Some(n) => n as usize,
        None => {
            encode_error(out, "ERR value is not an integer or out of range");
            return None;
        }
    };
    let total_after_numkeys = args.len().saturating_sub(3);
    if numkeys > total_after_numkeys {
        encode_error(out, "ERR Number of keys can't be greater than number of args");
        return None;
    }
    let keys: Vec<&[u8]> = (0..numkeys).map(|i| args.get(3 + i).unwrap_or(b"")).collect();
    let argv: Vec<&[u8]> =
        ((3 + numkeys)..args.len()).map(|i| args.get(i).unwrap_or(b"")).collect();
    if let Some(crossslot) = cross_slot_check(ctx, &keys) {
        out.extend_from_slice(&crossslot);
        return None;
    }
    Some((keys, argv))
}

/// Cluster-mode cross-slot check.
///
/// When `[cluster] enabled = true`, every key in a single EVAL /
/// EVALSHA must hash to the same CRC16 slot — same constraint kevy
/// already enforces for built-in multi-key commands at the cluster
/// port. Returns `Some(-CROSSSLOT ...)` reply if the keys disagree;
/// `None` when the check passes (single-key, empty-keys, or cluster
/// mode off).
///
/// Single-shard mode (the default) skips the check entirely so
/// non-cluster operators keep their existing behaviour.
fn cross_slot_check(ctx: &Ctx<'_>, keys: &[&[u8]]) -> Option<Vec<u8>> {
    if keys.len() < 2 {
        return None;
    }
    let cfg = ctx.state.config();
    if !cfg.cluster.enabled {
        return None;
    }
    let first = kevy_hash::key_hash_slot(keys[0]);
    for k in &keys[1..] {
        if kevy_hash::key_hash_slot(k) != first {
            let mut out = Vec::new();
            encode_error(&mut out, "CROSSSLOT Keys in request don't hash to the same slot");
            return Some(out);
        }
    }
    None
}

#[cfg(test)]
#[path = "cmd_lua_tests.rs"]
mod tests;
