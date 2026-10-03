//! The shard tick's free helpers (child module via `#[path]`, the
//! house pattern) — split from `commands.rs` at the 500-LOC ceiling.
//! The seam is real: everything here runs on the 100 ms tick, not on
//! a request path.

use kevy_store::Store;

use crate::KevyCommands;
use kevy_rt::Commands as _;

/// Hand back free pages this shard's allocator holds. Returning pages
/// is the one thing kevy-alloc does that glibc's brk arena cannot, and
/// it does nothing until something asks: an allocator has no tick of its
/// own. Measured with it unwired, the resident ratio was 2.39x against
/// glibc's 2.40x — the design's whole point, absent.
#[inline]
pub(super) fn alloc_reclaim_tick() {
    #[cfg(feature = "kevy-alloc")]
    if crate::defrag_tick::active() {
        kevy_alloc::thread_reclaim();
    }
}

/// Re-apply maxmemory + eviction policy in case `CONFIG SET` has
/// swapped the global since the previous tick. `store.set_max_memory`
/// is idempotent and cheap (compares + assigns two scalars + may
/// recompute soft-limit accounting); paying it every 100 ms is well
/// below the noise floor of any benchmark. The instance bound is
/// divided across shards here exactly as at `on_shard_init` —
/// this re-apply used to hand every shard the WHOLE figure, so
/// the init-time division was overwritten within one tick.
pub(super) fn maxmemory_tick(c: &KevyCommands, store: &mut Store, cfg: &kevy_config::Config) {
    let n = c.state().nshards().max(1) as u64;
    store.set_max_memory(cfg.memory.maxmemory / n, cfg.memory.maxmemory_policy);
}

/// The shard tick's tiering upkeep: re-resolve the
/// budget spec — auto/percent re-probe the cgroup/meminfo bound so
/// live limit changes are honored (the maxmemory reapply precedent) —
/// and feed the index/view memory floor into the unified watermark.
/// Gated on tiering being on: an untiered tick pays one branch.
pub(super) fn tier_tick(c: &KevyCommands, store: &mut Store, bits: u32, cfg: &kevy_config::Config) {
    if !store.tier_enabled() {
        return;
    }
    let n = c.state().nshards().max(1) as u64;
    if let Ok(Some(total)) = crate::resolve_tier_budget(cfg) {
        store.set_tier_budget((total / n).max(1));
    }
    let mut reserved = 0u64;
    if bits & crate::state::IDX_NONEMPTY != 0 {
        reserved += crate::index_runtime::reserved_bytes(&c.ctx());
    }
    if bits & crate::state::VIEW_NONEMPTY != 0 {
        reserved += crate::view_runtime::reserved_bytes(&c.ctx());
    }
    store.set_tier_reserved(reserved);
    store.tier_reserve_growth();
    let mem = &c.state().mem;
    store.set_tier_overhead(mem.overhead_bytes.load(std::sync::atomic::Ordering::Relaxed) / n);
    let refusing = mem.refusing.load(std::sync::atomic::Ordering::Relaxed);
    if store.memory_refused() != refusing {
        store.set_memory_refusal(refusing);
    }
}

/// Sweep due hash-field TTLs, and announce what the sweep removed.
///
/// Deadlines live in the AOF (`HPEXPIREAT` frames), so replay purges
/// identically — no logging needed here, the same determinism argument as
/// key TTLs.
///
/// The reaper already returns the keys whose fields it dropped. Throwing
/// that away left every structure derived from those rows believing the
/// field was still there: a covering `VALUES` copy outlived the field it
/// copies, so `FILTER` went on selecting rows by a value `HGET` already
/// answered nil for. A field expiring is not a write and reaches no hook on
/// its own — announcing it here is what makes it one.
pub(super) fn sweep_hash_field_ttls(cmds: &KevyCommands, store: &mut Store) {
    for (key, _fields) in store.tick_hash_ttl(64) {
        cmds.on_write(store, &key);
    }
}

/// The runtime settings a shard re-applies every tick, from the shared config.
pub(crate) fn live_runtime_config(k: &KevyCommands) -> kevy_rt::LiveRuntimeConfig {
    // Per-tick (every 100 ms by default) re-read of the shared config.
    // When no explicit config was ever installed (tests, hand-rolled
    // `Runtime`s in examples), return all-None so the builder's
    // explicit `with_appendfsync` / `with_auto_aof_rewrite` choices
    // aren't silently clobbered by `Config::default()` values. Once an
    // explicit config exists, every field is wrapped in `Some` so the
    // shard re-applies CONFIG SET changes within one tick.
    if !k.state().config_is_explicit() {
        // The promotion counter still flows — it doesn't
        // clobber any builder choice, and an embedded promotion
        // must fence feed generations too.
        let mut live = kevy_rt::LiveRuntimeConfig::default();
        live.promotion_epoch = k.state().replication.promotion_epoch();
        return live;
    }
    let cfg = k.state().config();
    let hz = cfg.expiry.hz;
    let tick_ms = if hz == 0 { Some(0) } else { Some((1000u64 / u64::from(hz)).clamp(1, 10_000)) };
    let mut live = kevy_rt::LiveRuntimeConfig::default();
    live.appendfsync = Some(cfg.persistence.appendfsync);
    live.auto_aof_rewrite_pct = Some(cfg.persistence.auto_aof_rewrite_percentage);
    live.auto_aof_rewrite_min_size = Some(cfg.persistence.auto_aof_rewrite_min_size);
    live.auto_aof_rewrite_bytes = Some(cfg.persistence.auto_aof_rewrite_bytes);
    live.auto_aof_rewrite_interval_secs = Some(cfg.persistence.auto_aof_rewrite_interval_secs);
    live.tick_interval_ms = tick_ms;
    // A flag string with an unknown char can't be installed —
    // config admission validates it — so the fallback default
    // (notifications OFF) is unreachable in practice and safe
    // if a foreign path ever slips one through.
    live.notify_flags = Some(
        cfg.notification
            .notify_keyspace_events
            .parse::<kevy_config::NotificationFlags>()
            .unwrap_or_default(),
    );
    live.slowlog_slower_than_micros = Some(cfg.slowlog.slower_than_micros);
    live.slowlog_max_len = Some(cfg.slowlog.max_len);
    live.promotion_epoch = k.state().replication.promotion_epoch();
    live
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering::Relaxed;

    #[test]
    fn the_tier_tick_hands_the_guards_refusal_to_the_store_and_takes_it_back() {
        let d = kevy_tmpdir::TmpDir::new("tier-tick-refusal");
        let c = KevyCommands::new();
        let cfg = kevy_config::Config::default();
        let mut s = Store::new();
        s.enable_tiering(d.path(), 1 << 30).unwrap();
        c.state().mem.refusing.store(true, Relaxed);
        tier_tick(&c, &mut s, crate::state::VIEW_NONEMPTY, &cfg);
        assert!(s.memory_refused(), "the guard refuses, so the shard does");
        assert_eq!(s.tier_stats().reserved_bytes, 0, "no view holds a floor");
        c.state().mem.refusing.store(false, Relaxed);
        tier_tick(&c, &mut s, 0, &cfg);
        assert!(!s.memory_refused(), "and lifts it once the guard does");
    }
}
