//! `redis.call` from a script: the checks Redis makes before a command
//! runs, then the command against the shard's own store.

use crate::state::{Ctx, RuntimeState, ShardCtx};
use kevy_resp::Argv;
use kevy_store::Store;
use std::sync::Arc;

/// What the running script's commands meet beyond their own checks: the
/// role gates as the shard saw them when the script started, and whether
/// the script may write past `maxmemory`.
#[derive(Default)]
pub(crate) struct ScriptGates {
    pub(crate) write: Option<Vec<u8>>,
    pub(crate) read: Option<Vec<u8>>,
    pub(crate) allow_oom: bool,
    /// Indexes, tables or views are declared: the keys the script writes
    /// are kept for their upkeep.
    pub(crate) upkeep: bool,
}

thread_local! {
    static GATES: std::cell::RefCell<ScriptGates> = std::cell::RefCell::default();
    static WRITTEN: std::cell::RefCell<Vec<Vec<u8>>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The keys the script wrote, for the upkeep after it.
pub(crate) fn take_written() -> Vec<Vec<u8>> {
    WRITTEN.with(|w| std::mem::take(&mut *w.borrow_mut()))
}

/// A write by the script took effect: what any write does to the keys it
/// names — a watch on one fails the transaction it guards — and, when
/// there is upkeep to do, the keys kept for it.
fn written(store: &mut Store, argv: &[&[u8]]) {
    let upkeep = GATES.with(|g| g.borrow().upkeep);
    if !store.watching() && !upkeep {
        return;
    }
    let Some(spec) = crate::cmd_command_info::resolve(argv) else { return };
    for (at, _) in crate::command_spec::keys_of(spec, argv) {
        store.bump_if_watched(argv[at]);
        if upkeep {
            WRITTEN.with(|w| w.borrow_mut().push(argv[at].to_vec()));
        }
    }
}

/// Run `f` with `gates` in force for its `redis.call`s.
pub(crate) fn with_gates<R>(gates: ScriptGates, f: impl FnOnce() -> R) -> R {
    GATES.with(|g| *g.borrow_mut() = gates);
    let r = f();
    GATES.with(|g| *g.borrow_mut() = ScriptGates::default());
    r
}

/// A script declared `allow-oom`: its writes skip the `maxmemory` refusal
/// (kevy's own memory guard still refuses).
pub(crate) fn script_allows_oom(store: &Store) -> bool {
    !store.memory_refused() && GATES.with(|g| g.borrow().allow_oom)
}

/// The refusals Redis makes after the command checks, in its order: a
/// write from a read-only script, a write the role refuses, a command not
/// flagged `stale` on a replica that refuses reads.
fn gate_refusal(cmd: crate::script_rules::ScriptCmd, read_only: bool) -> Option<Vec<u8>> {
    if (cmd.writes || cmd.may_replicate) && read_only {
        return Some(b"-ERR Write commands are not allowed from read-only scripts.\r\n".to_vec());
    }
    GATES.with(|g| {
        let g = g.borrow();
        match (&g.write, &g.read) {
            (Some(w), _) if cmd.writes => Some(w.clone()),
            (_, Some(r)) if !cmd.stale => Some(r.clone()),
            _ => None,
        }
    })
}

/// Cross-shard inner-call enforcement. Under `--threads > 1`, EVAL
/// routes to KEYS[1]'s shard; the inner `redis.call` hits this same
/// shard's Store. Calling on a key that lives on a different shard
/// silently mis-routes — matches Redis Cluster's intended-disallowed
/// behaviour, enforced loudly with CROSSSLOT instead of corrupting
/// state (the same rule Redis Cluster applies via slot validation).
fn cross_shard_violation(
    state: &Arc<RuntimeState>,
    my_shard: usize,
    argv: &[&[u8]],
) -> Option<Vec<u8>> {
    let cfg = state.config();
    let nshards = cfg.server.threads;
    if nshards <= 1 {
        return None;
    }
    let routing = if cfg.cluster.enabled {
        kevy_persist::Routing::Slots
    } else {
        kevy_persist::Routing::KevyHash
    };
    // every key the command names, found as COMMAND GETKEYS finds them
    let cmd = crate::cmd_command_info::resolve(argv)?;
    let elsewhere = crate::command_spec::keys_of(cmd, argv)
        .iter()
        .any(|&(at, _)| kevy_rt::shard_of_key(argv[at], nshards, routing) != my_shard);
    elsewhere.then(|| b"-CROSSSLOT Lua redis.call target key is on a different shard than the EVAL. Use {hashtag} to colocate keys, or run kevy --threads 1.\r\n".to_vec())
}

/// The `redis.call` dispatch closure body: Redis's checks, then the
/// inner argv through `crate::dispatch::dispatch_into`.
pub(crate) fn lua_redis_call(
    state: &Arc<RuntimeState>,
    my_shard: usize,
    store: &mut Store,
    argv: &[&[u8]],
    read_only: bool,
) -> Vec<u8> {
    let cmd = match crate::script_rules::check(argv) {
        Ok(c) => c,
        Err(refusal) => return refusal.reply().to_vec(),
    };
    if let Some(err) = gate_refusal(cmd, read_only) {
        return err;
    }
    if argv[0].eq_ignore_ascii_case(b"PUBLISH") {
        // its first argument is a channel, not a key: no shard check
        return format!(":{}\r\n", kevy_rt::lua_publish(argv[1], argv[2])).into_bytes();
    }
    if let Some(err) = cross_shard_violation(state, my_shard, argv) {
        return err;
    }
    let out = run_inner(state, my_shard, store, argv, cmd);
    bridge_lua_wake_keys(argv, &out);
    out
}

/// Run a command the checks let through against the shard's store, and
/// keep its record for the script's if it wrote.
fn run_inner(
    state: &Arc<RuntimeState>,
    my_shard: usize,
    store: &mut Store,
    argv: &[&[u8]],
    cmd: crate::script_rules::ScriptCmd,
) -> Vec<u8> {
    let mut a = Argv::default();
    for slice in argv {
        a.push(slice);
    }
    let mut out = Vec::new();
    // Inner calls dispatch with a fresh shard zone (the outer zone's
    // Lua host is borrowed for the eval duration): the only shard-
    // private state a redis.call-able verb can touch is the MOVE-
    // SCOPE-INGEST prefix, and ingest bulks never contain EVAL. The
    // shard id carries over so shard-identity readers (CLUSTER MYID)
    // answer as the real shard.
    let shard = ShardCtx::default();
    shard.set_shard_id(my_shard);
    let ctx = Ctx { state, shard: &shard };
    // the protocol the script asked its calls to be answered in
    let resp3 = kevy_lua::calls_want_resp3();
    if resp3 {
        crate::dispatch::dispatch_into_resp3(&ctx, store, &a, &mut out);
    } else {
        crate::dispatch::dispatch_into(&ctx, store, &a, &mut out);
    }
    // a blocking command in a script never blocks: with nothing to serve
    // it answers as if its timeout had passed
    if cmd.blocking && out.is_empty() {
        out.extend_from_slice(if resp3 { b"_\r\n" } else { b"*-1\r\n" });
    }
    // a write that took effect is kept for the script's record; any other
    // command's record is dropped
    if cmd.writes && !out.starts_with(b"-") {
        written(store, argv);
        kevy_rt::propagation::script_collect(store, &a);
    } else {
        kevy_rt::propagation::discard_override();
    }
    out
}

/// Bridge inner-EVAL writes to the runtime's BLOCK
/// wake hook. `dispatch_into` hits the Store directly and
/// bypasses `post_write_housekeeping` where wake_key normally
/// fires. Push the affected key to a thread-local buffer so
/// the runtime drains + wakes after the outer EVAL returns
/// (see kevy_rt::lua_wake_bridge). Cheap: one match + push.
fn bridge_lua_wake_keys(argv: &[&[u8]], out: &[u8]) {
    if !out.is_empty()
        && out[0] != b'-'
        && let Some(verb) = argv.first()
    {
        let mut buf = [0u8; 32];
        let upper = crate::cmd::upper_verb(verb, &mut buf);
        // Single source: the wake set lives in cmd_block (grounded
        // against the OP_TABLE); this used to be a hand-copied list.
        if let Some(idx) = crate::cmd_block::wake_idx_for_verb(upper)
            && let Some(at) = kevy_resp::ops_table::wake_key_index(argv.len(), |i| argv[i], idx)
        {
            kevy_rt::push_lua_wake_key(argv[at]);
        }
    }
}

#[cfg(test)]
#[path = "cmd_lua_call_tests.rs"]
mod tests;
