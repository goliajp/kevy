//! [`Commands`] trait impl for [`KevyCommands`]: the wiring of kevy's
//! verbs into the runtime. `lib.rs` is the crate entry (re-exports +
//! `serve`/`drain_commands`/`handle_conn` helpers).

use kevy_rt::{
    ArgvView, BlockKind, Commands, ExtensionReduced, NotifyKind, ResolvedCmd, RespVersion, Route,
    TxnKind,
};
use kevy_store::Store;

use crate::cmd::{self, upper_verb};
use crate::{
    Argv, KevyCommands, cmd_block, cmd_block_serve, cmd_hello, cmd_resolve, dispatch, ops,
};

impl Commands for KevyCommands {
    fn route<A: ArgvView + ?Sized>(&self, args: &A) -> Route {
        // One routing table for the whole crate: `cmd_resolve` owns it
        // (the hot path reads it through `resolve()`); this standalone
        // accessor delegates so the two faces can never drift.
        cmd_resolve::route(&self.state().replication, args)
    }

    fn dispatch<A: ArgvView + ?Sized>(&self, store: &mut Store, args: &A) -> Vec<u8> {
        dispatch::dispatch(&self.ctx(), store, args)
    }

    fn dispatch_into<A: ArgvView + ?Sized>(&self, store: &mut Store, args: &A, out: &mut Vec<u8>) {
        dispatch::dispatch_into(&self.ctx(), store, args, out);
    }

    fn dispatch_into_resp3<A: ArgvView + ?Sized>(
        &self,
        store: &mut Store,
        args: &A,
        out: &mut Vec<u8>,
    ) {
        dispatch::dispatch_into_resp3(&self.ctx(), store, args, out);
    }

    fn dispatch_verb_into<A: ArgvView + ?Sized>(
        &self,
        store: &mut Store,
        args: &A,
        verb: kevy_rt::VerbId,
        proto: kevy_rt::RespVersion,
        out: &mut Vec<u8>,
    ) {
        let v3 = proto == kevy_rt::RespVersion::V3;
        dispatch::dispatch_verb_into(&self.ctx(), store, args, verb, v3, out);
    }

    fn is_quit<A: ArgvView + ?Sized>(&self, args: &A) -> bool {
        args.first().is_some_and(|c| c.eq_ignore_ascii_case(b"QUIT"))
    }

    fn on_shard_init(&self, store: &mut Store) {
        // Snapshot the shared config and apply its `[memory]` section to
        // this shard. Outside `serve` (tests / embedded) the state holds
        // `Config::default()` (maxmemory=0), so the call is harmlessly a
        // no-op there.
        let cfg = self.state().config();
        // maxmemory is an instance bound; each shard enforces its
        // share, exactly as the tier budget divides in `tier_tick`
        let n = self.state().nshards().max(1) as u64;
        store.set_max_memory(cfg.memory.maxmemory / n, cfg.memory.maxmemory_policy);
        crate::defrag_tick::install(store);
    }

    fn on_shard_start(&self, shard: usize) {
        // Thread-per-core: the reactor thread *is* the shard. The shard id
        // and this shard's INFO-stats slot (lock-free publish + counter
        // bumps, see `ops::stats`) land in this clone's ShardCtx.
        self.shard_ctx().set_shard_id(shard);
        self.shard_ctx().set_stats_slot(self.state().obs.slot(shard));
    }

    fn on_restored(&self, record: &mut dyn FnMut(&kevy_rt::Argv) -> bool) {
        crate::catalog_record::shard_restored(self.state(), record);
    }

    fn snapshot_aux(&self) -> Option<kevy_rt::Argv> {
        Some(crate::catalog_record::snapshot_aux(self.state()))
    }

    fn load_snapshot_aux(&self, frame: Option<&kevy_rt::Argv>, full_sync: bool) {
        crate::catalog_record::load_snapshot_aux(self.state(), frame, full_sync);
        crate::table_runtime::on_snapshot_loaded(&self.ctx());
    }

    fn on_data_dir(&self, dir: &std::path::Path) {
        // So `CONFIG GET dir` answers with the directory this server
        // writes to, rather than with whatever its configuration was
        // built with. For `kevy::serve` the two are the same value and
        // this is a no-op; for a programmatic build they were not.
        self.state().set_data_dir(dir.to_path_buf());
    }

    fn on_persist_stats(&self, in_flight: bool, aof_rewrites_total: u64) {
        // `INFO persistence` answers with the answering shard's view
        // (the COUNTKEYSINSLOT precedent), refreshed by the reactor tick.
        self.shard_ctx().set_persist_stats(in_flight, aof_rewrites_total);
    }

    fn on_tick_gap(&self, excess_us: u64) {
        self.shard_ctx().note_tick_gap(excess_us);
    }

    fn on_query_buffer_exceeded(&self) {
        self.shard_ctx().note_query_buffer_exceeded();
    }

    fn on_aof_format(&self, format: u8) {
        self.shard_ctx().set_aof_format(format);
    }

    fn on_aof_fault(&self, fault: Option<&str>) {
        let state = self.state();
        state.aof_faults.set(self.shard_ctx().shard_id(), fault);
        state.bump_control_epoch();
    }

    fn on_replay_report(&self, dropped_bytes: u64, corrupt: bool) {
        // Boot-replay verdict for `INFO persistence` — non-zero drops are
        // the operator's alert signal (the store holds less than the AOF
        // did; the dropped region was quarantined on disk).
        self.shard_ctx().set_replay_report(dropped_bytes, corrupt);
    }

    fn on_replication_view(&self, master_repl_offset: u64, replicas: Vec<kevy_rt::ReplicaViewRow>) {
        // Publish to the shared per-shard slot FIRST — `ROLE` / `INFO
        // replication` answer on one shard but fold every shard's slot
        // into an instance-wide view (offset sum + per-replica union).
        self.state().obs.publish_repl_view(
            self.shard_ctx().shard_id(),
            crate::state::ReplShardView { offset: master_repl_offset, replicas: replicas.clone() },
        );
        // The shard zone keeps its own copy for per-shard consumers
        // (the min-replicas health gate reads the answering shard's
        // rows — write gating is per shard-stream by design).
        self.shard_ctx().set_replication_view(ops::replication::ReplicationView { replicas });
        // feed the offset into kevy-elect so
        // the next heartbeat carries the up-to-date `repl_offset`.
        // No-op when the elector isn't running.
        self.state().election.set_view_offset(
            &self.state().replication,
            self.shard_ctx().shard_id(),
            master_repl_offset,
        );
    }

    fn on_command(&self) {
        self.shard_ctx().add_command();
    }

    fn on_connection(&self) {
        self.shard_ctx().add_connection();
    }

    fn shard_tick_interval_ms(&self) -> u64 {
        // hz=0 disables the active reaper (lazy expiry still runs); else
        // every `1000/hz` ms — capped at 10 s so a misconfig can't park the
        // reactor's tick check loop forever.
        let cfg = self.state().config();
        let hz = cfg.expiry.hz;
        if hz == 0 { 0 } else { (1000 / u64::from(hz)).clamp(1, 10_000) }
    }

    fn on_write(&self, store: &mut Store, key: &[u8]) {
        // with no index/view declared, a write costs one cached-bit
        // branch here
        let bits = self.gate_bits();
        if bits & crate::state::IDX_NONEMPTY != 0 {
            crate::index_runtime::on_write(&self.ctx(), store, key);
        }
        if bits & crate::state::TABLE_NONEMPTY != 0 {
            crate::table_runtime::on_write(&self.ctx(), store, key);
        }
        if bits & crate::state::VIEW_NONEMPTY != 0 {
            // Views probe the segments the line above just refreshed.
            crate::view_runtime::on_write(&self.ctx());
        }
    }

    fn take_ext_out(&self) -> Vec<(usize, Vec<u8>)> {
        if self.gate_bits() & crate::state::IDX_NONEMPTY == 0 {
            return Vec::new();
        }
        crate::index_runtime::take_ext_out(&self.ctx())
    }

    fn apply_ext(&self, _store: &mut Store, payload: &[u8]) {
        crate::index_runtime::apply_ext(&self.ctx(), payload);
    }

    fn extension_targets(&self, argv: &[Vec<u8>]) -> Option<Vec<usize>> {
        let state = self.state();
        crate::cmd_index_query::global_targets(&state.catalogs, state.nshards(), argv)
    }

    fn on_flush(&self, _store: &mut Store) {
        let bits = self.gate_bits();
        if bits & crate::state::IDX_NONEMPTY != 0 {
            crate::index_runtime::on_flush(&self.ctx());
        }
        if bits & crate::state::VIEW_NONEMPTY != 0 {
            crate::view_runtime::on_flush(&self.ctx());
        }
    }

    fn geo_search(&self, store: &mut Store, argv: &[Vec<u8>]) -> kevy_rt::GeoHits {
        crate::geo_store::geo_search(store, argv)
    }

    fn xreadgroup_refusal(&self, store: &mut Store, argv: &kevy_resp::Argv) -> Option<Vec<u8>> {
        kevy_verbs::cmd::xreadgroup_refusal(store, argv)
    }

    fn extension_op(&self, store: &mut Store, argv: &[Vec<u8>]) -> Vec<u8> {
        crate::commands_ext::op(&self.ctx(), store, argv)
    }

    fn extension_reduce(
        &self,
        argv: &[Vec<u8>],
        chunks: Vec<Vec<u8>>,
        proto: kevy_resp::RespVersion,
    ) -> ExtensionReduced {
        crate::commands_ext::reduce(&self.ctx(), argv, chunks, proto)
    }

    #[inline]
    fn write_denied_for<A: ArgvView + ?Sized>(&self, args: &A) -> Option<Vec<u8>> {
        // the cached bit answers "certainly allowed" with one epoch load
        if self.gate_bits() & crate::state::WRITE_GATED == 0 {
            return None;
        }
        self.write_denied_gated_for(args)
    }

    #[inline]
    fn write_denied(&self) -> Option<Vec<u8>> {
        if self.gate_bits() & crate::state::WRITE_GATED == 0 {
            return None;
        }
        self.write_denied_gated()
    }

    #[inline]
    fn read_denied<A: ArgvView + ?Sized>(&self, args: &A) -> Option<Vec<u8>> {
        // READ_GATED = bounded-staleness replica or a replica inside a
        // full-resync snapshot load; nearly every read meets a clear gate
        if self.gate_bits() & crate::state::READ_GATED == 0 {
            return None;
        }
        self.read_denied_gated(args)
    }

    fn on_shard_tick(&self, store: &mut Store) {
        let replica = self.state().replication.is_replica();
        crate::table_runtime::sync_stamps(&self.ctx(), store, replica);
        let bits = self.gate_bits();
        if bits & crate::state::IDX_NONEMPTY != 0 {
            crate::index_runtime::on_tick(&self.ctx(), store);
        }
        if bits & crate::state::VIEW_NONEMPTY != 0 {
            crate::view_runtime::on_tick(&self.ctx());
        }
        if bits & crate::state::TABLE_NONEMPTY != 0 {
            crate::table_runtime::on_tick(&self.ctx(), store);
        }
        // Redis's `activeExpireCycle` per shard: `sample` sets the batch,
        // ≤16 rounds/tick is far under Redis's 25 % CPU budget at 10 Hz,
        // and it is cheap when no TTL'd keys exist.
        let cfg = self.state().config();
        // A replica does NOT actively expire — the primary
        // owns TTL truth and ships DEL/expiry effects through the
        // replication feed (Redis semantics; diverging reapers would
        // fork the keyspaces). Lazy-expiry reads stay local either way.
        // Push the representation switch every tick rather than at startup:
        // CONFIG SET moves it, and a replica has to store rows the same way
        // its primary does or a failover changes the memory profile.
        store.set_packed_rows(cfg.server.packed_rows);
        if !replica {
            store.tick_expire(cfg.expiry.sample as usize, 16);
            commands_tick::sweep_hash_field_ttls(self, store);
        }
        // Tiering upkeep: budget re-resolution + the index/view floor
        // feed (body in `tier_tick` below), then the
        // tick continuation of the budgeted spill (no-op when tiering
        // is off or under the watermark). Replicas tier too — applied
        // frames grow their keyspace like any write.
        tier_tick(self, store, bits, &cfg);
        store.demote_step();
        store.tier_compact_tick(); // vlog compaction + page return, off the query tail
        crate::defrag_tick::tick(store);
        alloc_reclaim_tick();

        maxmemory_tick(self, store, &cfg);
        // Publish this shard's gauges (used_memory, key/expire counts, …) so
        // `INFO`, answered on any one shard, can sum the process-wide view.
        ops::stats::publish_gauges(self.shard_ctx(), store);
        // The lead shard advances the process-wide ops-per-sec sampler.
        ops::stats::sample_ops_if_lead(self.shard_ctx(), &self.state().obs);
    }

    fn shutdown_save_requested(&self) -> bool {
        self.state().shutdown_save_requested()
    }

    fn on_conn_gauge(&self, live: u64) {
        self.shard_ctx().with_stats_slot(|s| {
            s.clients_connected.store(live, std::sync::atomic::Ordering::Relaxed);
        });
    }

    fn on_blocked_gauge(&self, blocked: u64) {
        self.shard_ctx().with_stats_slot(|s| {
            s.blocked_clients.store(blocked, std::sync::atomic::Ordering::Relaxed);
        });
    }

    fn live_runtime_config(&self) -> kevy_rt::LiveRuntimeConfig {
        commands_tick::live_runtime_config(self)
    }

    fn hello_reply<A: ArgvView + ?Sized>(
        &self,
        args: &A,
        current_proto: RespVersion,
    ) -> (RespVersion, Vec<u8>) {
        self.hello_reply_for(args, current_proto, 0)
    }

    fn hello_reply_for<A: ArgvView + ?Sized>(
        &self,
        args: &A,
        current_proto: RespVersion,
        conn_id: u64,
    ) -> (RespVersion, Vec<u8>) {
        let facts = cmd_hello::HelloFacts {
            conn_id,
            cluster: self.state().config().cluster.enabled,
            replica: self.state().replication.is_replica(),
        };
        cmd_hello::kevy_hello_reply(args, current_proto, &facts)
    }

    fn is_write<A: ArgvView + ?Sized>(&self, args: &A) -> bool {
        let Some(name) = args.first() else {
            return false;
        };
        let mut buf = [0u8; 32];
        cmd::is_write_verb(upper_verb(name, &mut buf))
    }

    fn notify_class<A: ArgvView + ?Sized>(&self, args: &A) -> Option<NotifyKind> {
        let name = args.first()?;
        let mut buf = [0u8; 32];
        cmd::notify_class_for_verb(upper_verb(name, &mut buf))
    }

    fn placed_event<A: ArgvView + ?Sized>(&self, args: &A) -> Vec<u8> {
        cmd::placed_event(args.first().unwrap_or_default())
    }

    fn placed_keeps_ttl<A: ArgvView + ?Sized>(&self, args: &A) -> bool {
        args.first().is_some_and(|n| n.eq_ignore_ascii_case(b"PFMERGE"))
    }

    fn txn_kind<A: ArgvView + ?Sized>(&self, args: &A) -> TxnKind {
        let Some(name) = args.first() else {
            return TxnKind::Other;
        };
        let mut buf = [0u8; 32];
        match upper_verb(name, &mut buf) {
            b"MULTI" => TxnKind::Multi,
            b"EXEC" => TxnKind::Exec,
            b"DISCARD" => TxnKind::Discard,
            b"WATCH" => TxnKind::Watch,
            _ => TxnKind::Other,
        }
    }

    /// Queue-time validation for `MULTI`: reject a command that can
    /// never queue so `EXEC` aborts with `-EXECABORT` (Redis
    /// `CLIENT_DIRTY_EXEC`). Two unambiguous cases:
    ///   * unknown verb — no [`crate::verb_meta`] row;
    ///   * too few args — below the verb's minimum arity (Redis
    ///     convention: positive `n` needs exactly `n` argv elements
    ///     verb-included, negative `n` needs at least `|n|`; either way
    ///     the minimum is `|n|`, and no handler accepts fewer).
    ///
    /// The "too many args for an exact-arity verb" case is deliberately
    /// NOT rejected here: `VERB_META.arity` is parity-checked for
    /// coverage, not verified exact against every handler's real argv
    /// acceptance, so an over-strict exact check could abort a
    /// variadic command that would in fact execute. Those still surface
    /// their own arity error at `EXEC` time — an error inside the
    /// transaction, not a false abort of it.
    fn queue_refusal<A: ArgvView + ?Sized>(&self, store: &mut Store, args: &A) -> Option<Vec<u8>> {
        // Redis refuses a growing write over maxmemory before it queues it
        let mut buf = [0u8; 32];
        let upper = upper_verb(args.first()?, &mut buf);
        (store.precheck_needed()
            && crate::cmd::is_growing_write_verb(upper)
            && store.precheck_for_write().is_err())
        .then(|| format!("-{}\r\n", crate::dispatch::oom_reply(store)).into_bytes())
    }

    fn queue_error<A: ArgvView + ?Sized>(&self, args: &A) -> Option<Vec<u8>> {
        let name = args.first()?;
        let mut buf = [0u8; 32];
        let upper = upper_verb(name, &mut buf);
        let shown = String::from_utf8_lossy(name);
        let known = std::str::from_utf8(upper).ok().and_then(crate::verb_meta::verb_meta);
        let Some(meta) = known else {
            return Some(format!("-ERR unknown command '{shown}'\r\n").into_bytes());
        };
        let min_args = i64::from(meta.arity.unsigned_abs());
        if (args.len() as i64) < min_args {
            return Some(
                format!(
                    "-ERR wrong number of arguments for '{}' command\r\n",
                    meta.name.to_lowercase()
                )
                .into_bytes(),
            );
        }
        // Redis weighs the role and disk gates before it queues a command
        if upper == b"PING" {
            return self.state().aof_faults.refusal();
        }
        if self.is_write(args) { self.write_denied_for(args) } else { self.read_denied(args) }
    }

    /// Freeze `$` IDs in an `XREAD BLOCK` argv at park time. Default
    /// would leave `$` literal in the parked argv; the wake retry would
    /// then re-resolve `$` to the *post-XADD* `last_id`, miss the new
    /// entry, and time out instead of returning it. Other block kinds
    /// (BLPOP / BRPOP / XREADGROUP `>`) have no state-dependent argv —
    /// they fall through to the trait default.
    fn resolve_block_argv<A: ArgvView + ?Sized>(
        &self,
        store: &mut Store,
        args: &A,
        kind: BlockKind,
    ) -> Argv {
        match kind {
            BlockKind::XReadBlock => cmd_block::xread_resolve_argv(store, args),
            _ => args.to_argv(),
        }
    }

    fn block_serve_argv<A: ArgvView + ?Sized>(
        &self,
        args: &A,
        kind: BlockKind,
        key: &[u8],
    ) -> Argv {
        cmd_block_serve::block_serve_argv(args, kind, key)
    }

    fn block_restore_argv(&self, store: &mut Store, kind: BlockKind, key: &[u8]) -> Option<Argv> {
        cmd_block_serve::block_restore_argv(store, kind, key)
    }

    fn block_restore_for<A: ArgvView + ?Sized>(
        &self,
        store: &mut Store,
        kind: BlockKind,
        serve_argv: &A,
        key: &[u8],
    ) -> Option<Argv> {
        crate::cmd_block_mpop::restore(store, kind, serve_argv, key)
            .or_else(|| cmd_block_serve::block_restore_argv(store, kind, key))
    }

    fn block_ready<A: ArgvView + ?Sized>(
        &self,
        store: &mut Store,
        serve_argv: &A,
        kind: BlockKind,
    ) -> bool {
        cmd_block_serve::block_ready(&self.ctx(), store, serve_argv, kind)
    }

    /// One-pass verb resolution — the reactor calls this once per cmd and
    /// reads back txn_kind / route / is_quit / is_write without re-scanning
    /// the verb. This is `kevy-rt`'s primary hot-path optimization: every
    /// match arm uses the same `upper` buffer. Body in `cmd_resolve`.
    fn resolve<A: ArgvView + ?Sized>(&self, args: &A) -> ResolvedCmd {
        cmd_resolve::kevy_resolve(&self.state().replication, args)
    }
}

#[path = "commands_tick.rs"]
mod commands_tick;
use commands_tick::{alloc_reclaim_tick, maxmemory_tick, tier_tick};
