//! The origin-shard aggregation half of [`crate::message`]: how a
//! command's (possibly multi-shard) result is accumulated ([`Agg`]) and
//! held awaiting sub-results ([`PendingSlot`]). Split out of `message.rs`
//! (500-LOC house rule); `message` re-exports everything, so paths are
//! unchanged. All crate-private.

use crate::message::{Gathered, MultiOp, Op, SmallReply, ZCombine};
use kevy_resp::{Argv, RespVersion};
use std::collections::HashMap;

/// Accumulator for a command's (possibly multi-shard) result.
pub(crate) enum Agg {
    First(Option<SmallReply>),
    /// A [`crate::Route::FirstHit`] pop across shards: the per-key
    /// commands still to try, from `next` on, and the reply of the try in
    /// flight once it lands.
    FirstHit {
        tries: Vec<(usize, Argv)>,
        next: usize,
        got: Option<SmallReply>,
    },
    /// A cross-shard `MSETNX` asking whether any key exists: the pairs to
    /// set, by shard, once none does, and how many existed so far.
    MSetNx {
        pairs: Vec<(usize, crate::message::KvPairs)>,
        existing: i64,
    },
    /// A cross-shard `MSETEX` asking whether its keys exist: the pairs to
    /// write, by shard, the deadline, the condition, how many keys there
    /// are and how many existed so far.
    MSetEx {
        pairs: Vec<(usize, crate::message::KvPairs)>,
        ttl: kevy_verbs::msetex::MsetTtl,
        cond: kevy_verbs::msetex::MsetCond,
        keys: i64,
        existing: i64,
    },
    /// A cross-shard `SMOVE`: which step it is in, the keys and member,
    /// and the last step's answer.
    SetMove {
        step: u8,
        src: Vec<u8>,
        dst: Vec<u8>,
        member: Vec<u8>,
        answer: i64,
    },
    /// A [`crate::Route::ReadAcross`] read: the command, and the copies of
    /// its keys as they come in from their shards.
    ReadAcross {
        argv: Argv,
        got: HashMap<Vec<u8>, Gathered>,
        /// The key a [`crate::Route::StoreFromCopies`] writes.
        dst: Option<Vec<u8>>,
    },
    SumInt(i64),
    /// `WAIT` accumulator: MIN over the per-shard acked-replica
    /// counts (starts at `i64::MAX`; every shard folds one `Part::Int`).
    MinInt(i64),
    /// `REPL.WAIT` accumulator: every shard folds `Part::Int`
    /// (1 = applied barrier met, 0 = deadline passed). All 1 → `+OK`;
    /// any 0 → the pre-built `miss` reply bytes.
    ReplBarrier {
        ok: bool,
        miss: Vec<u8>,
    },
    /// `REPL.TOKEN` accumulator: per-shard `(generation,
    /// next_offset)` pairs dropped in by shard id, materialized as one
    /// flat `[gen0, off0, gen1, off1, …]` integer array.
    ReplTokens {
        slots: Vec<Option<(u64, u64)>>,
    },
    /// Every shard answers `+OK`; the first error any shard answers
    /// instead is the reply.
    AllOk(Option<SmallReply>),
    /// BGSAVE / BGREWRITEAOF: an error from any shard wins, then
    /// "scheduled" over "started".
    Persist(Option<SmallReply>),
    /// Gathered per-key payloads, reduced by `op` over `keys` (request order).
    Gather {
        op: MultiOp,
        /// `ZINTERCARD`'s `LIMIT` cap (0 = unlimited); unused by the
        /// other reduce shapes.
        limit: usize,
        keys: Vec<Vec<u8>>,
        got: HashMap<Vec<u8>, Gathered>,
    },
    /// PREFIX.STATS accumulator (summed across shards).
    PrefixStats {
        keys: u64,
        expires: u64,
    },
    /// CLIENT LIST accumulator: per-shard row chunks concatenated into
    /// one bulk (RESP2) / verbatim `txt` (RESP3) reply.
    ClientList {
        text: Vec<u8>,
    },
    /// CLIENT KILL accumulator: killed-count sum. `oldform` selects the
    /// legacy positional form's `+OK` / `-ERR no such client` reply
    /// over the filtered form's `:n`.
    ClientKill {
        killed: i64,
        oldform: bool,
    },
    /// Extension fan-out accumulator; reduced by
    /// `Commands::extension_reduce` when the last chunk lands.
    ExtensionGather {
        argv: std::sync::Arc<[Vec<u8>]>,
        chunks: Vec<Vec<u8>>,
    },
    /// zset-algebra `*STORE` orchestrator, step 1: gather scored
    /// (or set) members per source key; on completion the origin
    /// computes the combination and ships `Op::ZStoreResult` /
    /// `Op::SetStoreResult` to `dst`'s shard (step 2 folds through a
    /// re-armed `Agg::SumInt`).
    ZStoreGather {
        combine: ZCombine,
        weights: Option<Vec<f64>>,
        aggregate: kevy_store::ZAggregate,
        dst: Vec<u8>,
        keys: Vec<Vec<u8>>,
        got: HashMap<Vec<u8>, Gathered>,
    },
    /// Geo `*STORE` orchestrator, step 1: the source key's shard runs the
    /// search (`Op::GeoSearch`) and folds its [`crate::GeoHits`] here; the
    /// origin then ships `Op::ZStoreResult` to `dst`'s shard (step 2 folds
    /// through a re-armed `Agg::SumInt`). See [`crate::exec_geostore`].
    GeoStore {
        dst: Vec<u8>,
        hits: Option<crate::GeoHits>,
    },
    /// KEYS: every shard's matching keys, flattened at the origin.
    Keys {
        acc: Vec<Vec<u8>>,
    },
    /// RANDOMKEY's weighted reservoir. Each shard's candidate replaces the held
    /// one with probability `live / seen`, so a key's overall chance is exactly
    /// `1 / total_keys` regardless of which shard holds it.
    RandomKey {
        key: Option<Vec<u8>>,
        seen: u64,
    },
    /// `SCAN` paging orchestrator: one [`crate::message::Op::ScanStep`]
    /// is in flight against `shard`; fold records the page, then
    /// `finalize_scan_agg` either replies `[next-cursor, keys]` or —
    /// when the shard is exhausted with budget left — re-arms the slot
    /// and chains into `shard + 1` (so an empty server answers cursor 0
    /// in ONE call instead of one call per shard).
    ScanPage {
        /// Shard the in-flight `ScanStep` targets.
        shard: usize,
        /// Remaining buckets-visited budget (the request's COUNT).
        budget: usize,
        /// MATCH glob to carry into chained shards.
        pattern: Option<Vec<u8>>,
        /// TYPE filter to carry into chained shards.
        type_filter: Option<Vec<u8>>,
        /// Keys accumulated across this call's page(s).
        keys: Vec<Vec<u8>>,
        /// The shard's next in-shard cursor (0 = shard exhausted).
        next: u64,
    },
    /// `WATCH` fan-out accumulator: each owning shard returns its
    /// `(key, version)` pairs via [`Part::WatchVersions`]; the origin
    /// shard appends them all and, when the last fan-out reply arrives,
    /// moves the pairs into the connection's `watched` set + emits +OK.
    WatchCollect {
        pairs: Vec<(Vec<u8>, u64)>,
    },
    /// Cross-shard non-blocking `XREAD` gather: each watched stream's
    /// owning shard returns its [`Part::XReadElement`], dropped into
    /// `slots` by request index. Materialized in request order, empty
    /// streams skipped (`*-1` if all empty), matching single-shard XREAD.
    XReadGather {
        slots: Vec<Option<Vec<u8>>>,
    },
    /// The first round of a cross-shard `XREADGROUP`: every stream's
    /// [`Op::XReadCheck`] refusal lands in `refusals` by request index.
    /// With none, `reads` (the [`Op::XReadOne`] legs) ship as an
    /// [`Agg::XReadGather`]; otherwise the first refusal is the reply
    /// and nothing is read.
    XReadGroupCheck {
        refusals: Vec<Option<Vec<u8>>>,
        reads: Vec<(usize, Op)>,
    },
    /// `EXEC` pre-execution accumulator: a non-empty WATCH set fans
    /// `CheckWatch` out to every shard that owns a watched key. Each
    /// reply ORs into `dirty`. When the last reply arrives, the origin
    /// shard either aborts (dirty → header = `*-1\r\n`, every queued
    /// placeholder slot emits 0 bytes) or commits (clean → header =
    /// `*N\r\n`, then dispatches each `queued` cmd at its pre-allocated
    /// seq via `start_command_at_seq`).
    ExecPrep {
        dirty: bool,
        queued: Vec<Argv>,
        header_seq: u64,
    },
    /// `SLOWLOG GET` accumulator. Each shard pushes its `Vec<SlowlogEntry>`
    /// via [`Part::SlowlogEntries`]; once all replies land, materialize
    /// sorts by timestamp DESC and truncates to `count`. `count = None`
    /// means "default 10 (Redis default)"; `count = Some(n)` where `n < 0`
    /// means "all entries".
    SlowlogGet {
        count: Option<i64>,
        entries: Vec<crate::exec_slowlog::SlowlogEntry>,
    },
    /// Cross-shard RENAME / RENAMENX orchestrator. Two-step protocol:
    /// step 1 emits `Op::RenameTake` to src_shard → fold receives
    /// `Part::RenameTaken` (or `RenameNoSuchSrc`); step 2 emits
    /// `Op::RenamePut` to dst_shard → fold receives `Part::RenamePutDone`.
    /// On step transitions, `finalize_watch_agg`'s sibling
    /// `finalize_rename_agg` re-arms `slot.remaining = 1` and ships
    /// the next Op.
    /// `BITOP op dst src [src …]` — gather every source string on its
    /// own shard, combine the bytes on the origin, then write the
    /// result to the destination's shard. `keys` keeps the argv order,
    /// which `got` cannot: a gather answers per shard, and BITOP NOT
    /// and the zero-padding rules both depend on which source is which.
    BitOpGather {
        op: kevy_store::BitOp,
        dst: Vec<u8>,
        keys: Vec<Vec<u8>>,
        got: HashMap<Vec<u8>, Gathered>,
    },
    /// Cross-shard `COPY src dst [REPLACE]`. Step 1 clones the source
    /// on its shard; step 2 places the clone on the destination's. The
    /// two are not atomic together — a crash between them leaves the
    /// destination unwritten, which is the safe direction for a copy
    /// and the reason this family needs no Restore step, unlike
    /// [`Self::RenameOrchestrator`].
    CopyOrchestrator {
        step: CopyStep,
        replace: bool,
        dst: Vec<u8>,
        dst_shard: usize,
        /// Step 1's clone, populated by fold when `Part::CopyRead`
        /// lands. `Some(None)` = the source was absent.
        read: Option<Option<(kevy_store::Value, Option<u64>)>>,
        /// Step 2's result, populated when `Part::CopyPutDone` lands.
        stored: Option<bool>,
    },
    RenameOrchestrator {
        /// Which step we're in (Take then Put). The taken value lives
        /// in `taken` once step 1 lands.
        step: RenameStep,
        /// `true` for `RENAMENX` — modifies step 2's reply shape (`:1`
        /// vs `+OK`) + would gate dst-overwrite (but the pre-check is
        /// in the Put-side response since cross-shard race is
        /// unavoidable without 2-phase commit; see comment in
        /// `exec_rename::finalize_rename_agg`).
        nx: bool,
        src: Vec<u8>,
        dst: Vec<u8>,
        dst_shard: usize,
        /// Value+TTL captured from step 1; populated when step
        /// transitions to Put.
        taken: Option<(kevy_store::Value, Option<u64>)>,
        /// Step 2's result, populated by fold when
        /// `Part::RenamePutDone` lands. `Some(true)` = stored,
        /// `Some(false)` = NX-blocked, `None` = step 2 hasn't run yet
        /// (we're still in Take phase).
        put_stored: Option<bool>,
    },
    /// Cross-shard `LMOVEM` orchestrator (see [`crate::exec_listmovem`]).
    ListMoveMany(Box<crate::exec_listmovem::ManyMove>),
    /// Cross-shard `RPOPLPUSH` / `LMOVE` / `BRPOPLPUSH` orchestrator.
    ///
    /// Three steps, and the third only on failure:
    ///   Take   — `Op::ListMoveTake` on the source's shard pops one element.
    ///   Push   — `Op::ListMovePush` on the destination's shard pushes it.
    ///   Restore— `Op::ListMoveRestore` back on the source, if and only if
    ///            the destination refused it (WRONGTYPE). The element is
    ///            never dropped.
    ///
    /// This is NOT atomic: between Take and Push the element exists in
    /// neither list, and a crash in that window loses it. Redis's
    /// single-threaded RPOPLPUSH is atomic and a job queue may be relying on
    /// that. Co-locate the two keys with a `{hashtag}` to get the atomic
    /// same-shard path.
    ListMoveOrchestrator {
        step: ListMoveStep,
        /// Serving a parked `BRPOPLPUSH`. The reply does not go out through
        /// this slot — it goes back through the block arbiter, which has to
        /// unpark the conn and cancel its other watchers on a hit, and RE-ARM
        /// on a miss (another client drained the source between the readiness
        /// signal and our Take). A non-blocking move just replies nil there.
        blocking: bool,
        src: Vec<u8>,
        dst: Vec<u8>,
        src_shard: usize,
        dst_shard: usize,
        from_left: bool,
        to_left: bool,
        /// The element captured by step 1. `Ok(None)` = the source was
        /// empty, and the move ends there with a nil reply. `Err(())` = the
        /// source is not a list.
        taken: Option<Result<Option<Vec<u8>>, ()>>,
        /// Step 1 emptied the source: its `del` follows the move's events.
        src_emptied: bool,
        /// Step 2's verdict, `Some(false)` when the destination refused.
        pushed: Option<bool>,
    },
}

/// Phase of the cross-shard COPY orchestrator. Two steps and no third:
/// the source is cloned rather than taken, so a refused put has nothing
/// to put back. See [`Agg::CopyOrchestrator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CopyStep {
    Read,
    Put,
}

/// Phase of the cross-shard list-move orchestrator. See
/// [`Agg::ListMoveOrchestrator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListMoveStep {
    Take,
    Push,
    Restore,
}

/// Phase of the cross-shard RENAME orchestrator. See [`Agg::RenameOrchestrator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RenameStep {
    Take,
    Put,
    /// `RENAMENX` only: the Put was NX-refused (dst already existed), so
    /// the source taken in step 1 is being put back on its shard before
    /// the `:0` reply — a no-op `RENAMENX` must not lose the source.
    Restore,
}

/// A slot's aggregator as it is stored: a single target's reply needs none.
#[inline]
pub(crate) fn slot_agg(agg: Agg) -> Option<Box<Agg>> {
    match agg {
        Agg::First(None) => None,
        agg => Some(Box::new(agg)),
    }
}

/// One outstanding command slot awaiting `remaining` sub-results, held in a
/// per-connection seq-ordered ring.
pub(crate) struct PendingSlot {
    pub(crate) remaining: u32,
    /// How the sub-results combine; `None` is a single target's own reply
    /// (`Agg::First(None)`), which is nearly every slot. Any other
    /// aggregator is boxed: it sits beside a multi-shard command, and
    /// inline its largest form made every slot 168 bytes.
    pub(crate) agg: Option<Box<Agg>>,
    /// Materialized reply once `remaining == 0`; emitted in seq order.
    /// `SmallReply` so the forwarded tiny-reply path (+OK / :N / small
    /// GET) stays heap-free end to end.
    pub(crate) done: Option<SmallReply>,
    /// RESP version captured at dispatch time. Cross-shard gathers
    /// (SINTER / SUNION / SDIFF) materialise on the origin shard long
    /// after `start_multi` snapped this conn's proto; storing it here
    /// (vs. re-reading `conn.proto` at fold time) keeps each in-flight
    /// cmd shaped per the proto it was dispatched under — a HELLO 3
    /// after `start_multi` doesn't retroactively reshape its reply.
    /// 1 byte + alignment padding; not on any hot path.
    pub(crate) proto: RespVersion,
}

// A slot rides every pipelined command; it was 168 bytes while the
// largest aggregator sat inline.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<PendingSlot>() == 48);
