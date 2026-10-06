//! Internal cross-core message and aggregation types.
//!
//! These describe the work shipped between shards ([`Op`], [`Part`],
//! [`Inbound`]) and how a command's (possibly multi-shard) result is
//! accumulated on its origin shard ([`Agg`], [`PendingSlot`]). All crate-private.

use kevy_resp::{Argv, RespVersion};

pub(crate) use crate::message_kinds::{DispatchMeta, GatherKind, Gathered};
pub use crate::message_kinds::{MultiOp, ZCombine};
pub(crate) use crate::message_part::Part;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

/// A list of key/value pairs (for MSET).
pub(crate) type KvPairs = Vec<(Vec<u8>, Vec<u8>)>;

/// Shared pub/sub channel registry: `channel → (global subscriber count, bitset
/// of shard ids that have ≥1 subscriber)`. Written on SUBSCRIBE/UNSUBSCRIBE/conn
/// close (rare); read on every PUBLISH (hot) so the publisher can reply with the
/// receiver count **locally** (no cross-shard count aggregation) and fan the
/// delivery out **only** to shards that hold a subscriber. The bitset is an
/// over-approximation between a channel's first sub and its count reaching 0
/// (cleared then) — safe, since a stray delivery just finds no local subscriber.
pub(crate) type PubSubReg = Arc<RwLock<HashMap<Vec<u8>, (u32, u64)>>>;

/// Shared pub/sub pattern registry: `pattern → (global subscriber count,
/// bitset of shard ids that have ≥1 subscriber to this pattern)`. Like
/// [`PubSubReg`] but for `PSUBSCRIBE` patterns. PUBLISH walks this Vec
/// linearly running [`kevy_store::glob_match`] against each pattern;
/// matchers contribute to the reply count and the union shard bitset that
/// receives the publish delivery. A `Vec<(...)>` (not a HashMap) because
/// the keyspace is patterns, not exact strings — we have to glob_match
/// every entry no matter how it's stored. The pmessage fan-out plus the
/// channel-precise path remain disjoint code paths so the channel-only
/// PUBLISH hot path is undisturbed by the existence of pattern subscribers.
pub(crate) type PubSubPatternReg = Arc<RwLock<Vec<(Vec<u8>, u32, u64)>>>;

/// One pub/sub message `(channel, payload)`, shared (not cloned) across the
/// shards it fans out to.
pub(crate) type PubMsg = Arc<(Vec<u8>, Vec<u8>)>;

/// A unit of work shipped to the owning shard. Forwarded single-key
/// commands don't ride here — they go through the batched
/// [`Inbound::RequestBatch`] lane (one `(conn, seq, Argv, RespVersion,
/// DispatchMeta)` entry each) and execute via `Shard::run_dispatch`.
pub(crate) enum Op {
    Del(Vec<Vec<u8>>),
    Exists(Vec<Vec<u8>>),
    Dbsize,
    /// `FLUSHALL`; `true` frees the old keyspace off the reactor (`ASYNC`).
    Flush(bool),
    Save,
    /// Background snapshot: freeze a COW view now, persist off-thread;
    /// `true` (`SCHEDULE`) queues it behind a running rewrite.
    BgSave(bool),
    /// Rebuild the AOF from this shard's in-memory state (BGREWRITEAOF),
    /// serialized off-thread from a COW view.
    RewriteAof,
    /// Set these key/value pairs (MSET).
    MSet(KvPairs),
    /// Set these key/value pairs with one deadline (MSETEX's write step).
    MSetEx(KvPairs, kevy_verbs::msetex::MsetTtl),
    /// Fetch per-key payloads (MGET / set algebra).
    Gather(GatherKind, Vec<Vec<u8>>),
    /// Step-2 of the zset-algebra orchestrator: materialize the
    /// combined result at `dst` on its owning shard (overwrite; empty
    /// deletes). Replies `Part::Int(cardinality)`.
    ZStoreResult {
        dst: Vec<u8>,
        pairs: Vec<(Vec<u8>, f64)>,
    },
    /// Set-form step-2 (`SINTERSTORE` family).
    SetStoreResult {
        dst: Vec<u8>,
        members: Vec<Vec<u8>>,
    },
    /// FEED.READ executed on the target shard.
    FeedRead {
        cursor_gen: u64,
        offset: u64,
        count: usize,
        prefixes: Vec<Vec<u8>>,
    },
    /// FEED.TAIL executed on the target shard.
    FeedTail,
    /// Extension fan-out: run `Commands::extension_op` on this
    /// shard with the original argv; reply is an opaque chunk.
    /// Shared, not cloned: the same argv goes to every shard, and copying
    /// ten byte-strings sixteen times to hand each thread its own set was
    /// ~160 allocations a query for bytes nobody mutates.
    Extension {
        argv: std::sync::Arc<[Vec<u8>]>,
    },
    /// Step-1 of the geo `*STORE` orchestrator: run the search half of
    /// `GEOSEARCHSTORE` / `GEORADIUS[BYMEMBER] … STORE` on the SOURCE key's
    /// shard (read-only — the destination write is a separate
    /// [`Op::ZStoreResult`] on the destination's shard). Reply
    /// [`Part::GeoHits`].
    GeoSearch {
        argv: Vec<Vec<u8>>,
    },
    /// `REPL.TOKEN` fan-out: read this shard's live
    /// `(feed generation, next_offset)` pair. Reply [`Part::ReplToken`].
    /// Live (not tick-stale): a token minted right after a write must
    /// cover that write.
    ReplToken,
    /// `PREFIX.STATS <prefix>` — per-shard prefix walk, summed at
    /// the origin.
    PrefixStats(Vec<u8>),
    /// `CLIENT LIST` — render this shard's conn-table rows; reply is
    /// an opaque text chunk ([`Part::ExtensionChunk`]).
    ClientList(crate::client_ops::ClientListFilter),
    /// `CLIENT KILL` — close this shard's conns matching the selector;
    /// reply is the matched count ([`Part::Int`]).
    ClientKill(crate::client_ops::ClientKillFilter),
    /// Collect this shard's matching keys — KEYS. (SCAN pages through
    /// [`Op::ScanStep`]; RANDOMKEY draws through [`Op::RandomKey`].)
    CollectKeys(Option<Vec<u8>>, Option<usize>),
    /// One arbitrary key from this shard, plus the weight and randomness the
    /// origin needs to fold candidates fairly (see [`Part::RandomKey`]).
    RandomKey,
    /// One `SCAN` page on this shard: walk ~`count` buckets from the
    /// in-shard `cursor` (reverse-binary, rehash-tolerant — see
    /// [`kevy_store::Store::scan_page`]), applying the MATCH glob and
    /// TYPE filter. Reply: [`Part::ScanPage`].
    ScanStep {
        cursor: u64,
        count: usize,
        pattern: Option<Vec<u8>>,
        type_filter: Option<Vec<u8>>,
    },
    /// `WATCH key [key ...]` — register each key in this shard's
    /// version tracker and report its current version back. The origin
    /// shard collates the (key, version) pairs into the conn's
    /// `watched` set; `EXEC` later asks every owning shard whether
    /// the version is still current via [`Op::CheckWatch`].
    CollectWatchVersions(Vec<Vec<u8>>),
    /// `EXEC`'s pre-execution fan-out: for each `(key, version)` pair,
    /// compare against this shard's current `key_version(key)`. The
    /// reply ([`Part::Int`]) is `1` if ANY key on this shard has been
    /// modified since the recorded version, else `0`. The origin shard
    /// ORs the partial replies and aborts EXEC on any `1`.
    CheckWatch(Vec<(Vec<u8>, u64)>),
    /// `RENAME` / `RENAMENX` — both keys on the same shard. Atomic on
    /// that shard via [`kevy_store::Store::rename`]. Reply: `Part::Reply`
    /// carrying `+OK\r\n` (RENAME ok), `:1\r\n` / `:0\r\n` (RENAMENX
    /// ok / dst-exists), or `-ERR no such key\r\n`.
    Rename {
        src: Vec<u8>,
        dst: Vec<u8>,
        /// `true` for `RENAMENX` semantics (no overwrite — reply `:0`
        /// if dst exists; reply `:1` on successful rename).
        nx: bool,
    },
    /// Cross-shard RENAME step 1: atomically take `src` (entry + TTL)
    /// off this shard. Reply `Part::RenameTaken` on success or
    /// `Part::RenameNoSuchSrc` if the key doesn't exist. The
    /// orchestrator on the origin shard chains the value into a
    /// follow-up [`Op::RenamePut`] on the destination shard.
    RenameTake(Vec<u8>),
    /// Cross-shard RENAME step 2: store the just-taken value at `dst`
    /// on this shard. If `nx` is set and dst already exists, the put
    /// is refused — orchestrator must rollback (restore src) or accept
    /// loss. Reply: `Part::RenamePutDone { stored: bool }`.
    RenamePut {
        dst: Vec<u8>,
        value: kevy_store::Value,
        ttl_ms: Option<u64>,
        nx: bool,
    },
    /// Cross-shard BITOP step 2: store the combined bytes at `key`, or
    /// delete `key` when they are empty. Reply [`Part::Int`] with the
    /// stored length.
    BitOpResult {
        key: Vec<u8>,
        value: Vec<u8>,
    },
    /// Same-shard COPY: both keys hash here, so one atomic
    /// clone-then-put. Reply [`Part::CopyPutDone`].
    Copy {
        src: Vec<u8>,
        dst: Vec<u8>,
        replace: bool,
    },
    /// Cross-shard COPY step 1: clone `src`'s value and its remaining
    /// TTL WITHOUT removing it. That one word is the whole difference
    /// from [`Op::RenameTake`], and it is why this family needs no
    /// Restore step: a refused put leaves the source where it was.
    /// Reply [`Part::CopyRead`], `None` when `src` does not exist.
    CopyRead(Vec<u8>),
    /// Cross-shard COPY step 2: place the clone at `dst` on this shard.
    /// Refused, without a rollback to arrange, when `dst` exists and
    /// `replace` is not set. Reply [`Part::CopyPutDone`].
    CopyPut {
        dst: Vec<u8>,
        value: kevy_store::Value,
        ttl_ms: Option<u64>,
        replace: bool,
    },
    /// Same-shard list move — one atomic pop+push on the owning shard.
    /// Reply [`Part::ListMoved`].
    ListMove {
        src: Vec<u8>,
        dst: Vec<u8>,
        from_left: bool,
        to_left: bool,
    },
    /// Cross-shard list move step 1: pop one element off `key` on this
    /// shard. Reply [`Part::ListMoveTaken`] — `None` when the source is
    /// empty or absent, which the orchestrator turns into a nil reply
    /// without ever touching the destination.
    ListMoveTake {
        key: Vec<u8>,
        from_left: bool,
    },
    /// Cross-shard list move step 2: push the taken element onto `key` on
    /// this shard. Reply [`Part::ListMovePushed`] — `refused` carries the
    /// element back when the destination exists and is not a list, so the
    /// orchestrator can put it back where it came from instead of dropping
    /// it on the floor.
    ListMovePush {
        key: Vec<u8>,
        value: Vec<u8>,
        to_left: bool,
    },
    /// Cross-shard list move rollback: the destination refused the element
    /// (WRONGTYPE), so put it back on the source, at the end it came from.
    /// Reply [`Part::Ok`] — the orchestrator has already decided the client
    /// gets `-WRONGTYPE`.
    ListMoveRestore {
        key: Vec<u8>,
        value: Vec<u8>,
        from_left: bool,
    },
    /// Cross-shard `LMOVEM` step 1: up to `count` elements off `key`'s end
    /// (none when `exact` asks for more than it holds). Reply
    /// [`Part::ListMoveManyTaken`].
    ListMoveManyTake {
        key: Vec<u8>,
        from_left: bool,
        count: usize,
        exact: bool,
    },
    /// Cross-shard `LMOVEM` step 2: push the elements onto `key`, one by one.
    /// Reply [`Part::ListMoveManyPushed`].
    ListMoveManyPush {
        key: Vec<u8>,
        values: Vec<Vec<u8>>,
        to_left: bool,
    },
    /// Cross-shard `LMOVEM` rollback: the destination refused the elements,
    /// so push them back onto the source's end they came from. Reply
    /// [`Part::Ok`].
    ListMoveManyRestore {
        key: Vec<u8>,
        values: Vec<Vec<u8>>,
        from_left: bool,
    },
    /// `SLOWLOG GET` — collect this shard's ring buffer. Reply
    /// [`Part::SlowlogEntries`] with a clone of the deque (origin
    /// sorts + truncates after merging across shards).
    SlowlogGet,
    /// `SLOWLOG LEN` — this shard's ring length. Reply [`Part::Int`].
    SlowlogLen,
    /// `SLOWLOG RESET` — clear this shard's ring. Reply [`Part::Ok`].
    SlowlogReset,
    /// One stream of a multi-stream non-blocking `XREAD` / `XREADGROUP`
    /// whose streams span shards. `argv` is a complete single-stream
    /// rewrite (`XREAD [COUNT n] STREAMS key id` or `XREADGROUP GROUP g c
    /// [COUNT n] [NOACK] STREAMS key id`) dispatched on the stream's owning
    /// shard (so `$` resolves to that shard's `last_id`); `index` is the
    /// stream's position in the original request, used to reassemble the
    /// reply in request order. `write` marks the XREADGROUP form — it
    /// mutates group state (PEL / last-delivered), so the owning shard runs
    /// the post-write housekeeping (AOF log of the rewritten argv, WATCH
    /// bump, keyspace notify) after dispatch. Reply: [`Part::XReadElement`].
    XReadOne {
        index: u32,
        argv: Argv,
        write: bool,
    },
    /// One key's try of a [`crate::Route::FirstHit`] pop: `argv` is the
    /// command naming that key alone, run in the waiting conn's protocol
    /// as a write. Reply: [`Part::Reply`], null when the key held nothing.
    FirstHitTry {
        /// The waiting connection, for the slow log.
        conn: u64,
        argv: Argv,
        proto: RespVersion,
    },
    /// `SMOVE` step 1, on the destination's shard: is `key` a set or
    /// absent? Reply [`Part::Int`]: 1 yes, 0 no.
    SetMoveCheck(Vec<u8>),
    /// `SMOVE` step 2, on the source's shard: Redis's checks, then the
    /// removal. Reply [`Part::Int`]: 1 removed, 0 the reply is 0, -1 the
    /// reply is WRONGTYPE.
    SetMoveTake {
        src: Vec<u8>,
        member: Vec<u8>,
        dst_is_set: bool,
    },
    /// `SMOVE` step 3 (and its undo): add `member` to `key`. Reply
    /// [`Part::Int`]: 1 added or there, -1 `key` is not a set.
    SetMovePut {
        key: Vec<u8>,
        member: Vec<u8>,
    },
    /// Place a value computed elsewhere at `key`, replacing whatever it
    /// held, and announce it as `event` of `class`. Reply [`Part::Ok`].
    StoreValue {
        key: Vec<u8>,
        value: kevy_store::Value,
        event: Vec<u8>,
        class: Option<crate::NotifyKind>,
        /// Keep the deadline `key` already has, instead of none.
        keep_ttl: bool,
    },
    /// The check an `XREADGROUP` split across shards runs on each
    /// stream's shard before any is read: `argv` is the same
    /// single-stream rewrite [`Op::XReadOne`] would run, only checked
    /// (`Commands::xreadgroup_refusal`), never read. Reply:
    /// [`Part::XReadElement`] carrying the refusal, or no element.
    XReadCheck {
        index: u32,
        argv: Argv,
    },
}

/// A RESP reply fragment with a 30-byte inline arm. The forwarded-dispatch
/// hot path produces tiny replies (`+OK`, `:N`, a `$16` GET payload = 23 B)
/// whose heap `Vec` round-trip (alloc on the owning shard, free after the
/// origin's drain) dominated the data itself — ~19 % of 8-shard SET CPU sat
/// in the allocator. `Inline` keeps those entirely on the stack across the
/// ring; `Heap` carries anything bigger with the old one-alloc semantics.
pub(crate) enum SmallReply {
    Inline {
        len: u8,
        buf: [u8; 30],
    },
    Heap(Vec<u8>),
    /// `len` bytes at `off` in the waiting conn's `parked` buffer: a reply
    /// held in that conn's pending slot behind an earlier one (see
    /// [`crate::conn::Conn::park`]). Means nothing outside that slot.
    Parked {
        off: u32,
        len: u32,
    },
}

/// A batch of single-key dispatches forwarded to one owning shard:
/// `(conn, seq, argv, proto)` each. Batched per loop so a -c50 flood
/// costs one cross-core send per target shard, not one per command.
/// The per-entry `proto` lets a single batch carry cmds from V2 and V3
/// conns to the same owning shard.
pub(crate) type ReqBatch = Vec<(u64, u64, Argv, RespVersion, DispatchMeta)>;
pub(crate) use crate::batch_lane::RespBatch;

pub(crate) use crate::message_inbound::Inbound;

// The aggregation half (`Agg` / `RenameStep` / `PendingSlot`) lives in
// [`crate::message_agg`] — split out so this file stays under the
// 500-LOC house rule. Re-exported here so every user keeps its
// `crate::message::…` path.
pub(crate) use crate::message_agg::{Agg, PendingSlot, RenameStep};
