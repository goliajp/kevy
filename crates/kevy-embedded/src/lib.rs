//! kevy-embedded — kevy without the network.
//!
//! In-process Redis-compatible key–value store: load + reply directly from
//! your own threads, no TCP, no shards, no reactor. Use this when you want
//! kevy's data structures + persistence in the same address space as your
//! app — caches, embedded databases, WASM blobs, sidecar tools.
//!
//! Zero crates.io dependencies: only kevy's own crates, the keyspace
//! (`kevy-store`), persistence (`kevy-persist`) and the indexes, verbs and
//! codecs behind them, with `kevy-sys` as the OS boundary when `persist`
//! or `tier` is on. The network runtime (`kevy-rt`, `kevy-uring`) is not
//! pulled in.
//!
//! # Quick start
//!
//! ```
//! use kevy_embedded::{Store, Config};
//!
//! # fn main() -> kevy_embedded::KevyResult<()> {
//! let s = Store::open(Config::default())?;
//! s.set(b"greeting", b"hello")?;
//! assert_eq!(s.get(b"greeting")?, Some(b"hello".to_vec()));
//! # Ok(())
//! # }
//! ```
//!
//! # With persistence
//!
//! `with_persist(dir)` enables AOF auto-append on every write and replays
//! on `open` — restart-safe out of the box. Snapshot (`dump-0.rdb`) is
//! loaded first if present; AOF (`aof-0.aof`) is replayed on top.
//!
//! ```
//! use kevy_embedded::{Store, Config};
//!
//! # fn main() -> kevy_embedded::KevyResult<()> {
//! # let tmp = kevy_tmpdir::TmpDir::new("embedded-persist");
//! # let data = tmp.path();
//! let s = Store::open(Config::default().with_persist(data))?;
//! s.set(b"counter", b"42")?;
//! drop(s); // flushes AOF on drop
//!
//! // Next process: state survives.
//! let s2 = Store::open(Config::default().with_persist(data))?;
//! assert_eq!(s2.get(b"counter")?, Some(b"42".to_vec()));
//! # Ok(())
//! # }
//! ```
//!
//! # When NOT to use this crate
//!
//! - You want a Redis-protocol TCP server → use the `kevy` crate's
//!   [`serve`](https://docs.rs/kevy/latest/kevy/fn.serve.html) instead.
//! - You need cross-process concurrency → kevy-embedded is single-process
//!   (one mutex). Multi-process needs the network layer. A persist dir is
//!   one engine's: `Store::open` on a dir a live engine holds — in this
//!   process or another — errors (`flock` on `<dir>/LOCK`) instead of
//!   letting two writers interleave one AOF.
//!
//! # Locking & concurrency
//!
//! The keyspace is split into `Config::shards` independent shards, each a
//! `kevy_store::Store` behind its own `RwLock` (default: **1 shard** = one
//! lock over the whole keyspace). A key maps to its shard by hash; writes take
//! that shard's exclusive lock.
//!
//! **Reads take a *shared* per-shard lock where it's sound to.** `GET` (and the
//! FFI zero-copy `get_shared` lane) use the shared lock whenever the active
//! eviction policy won't consume a per-read LRU/LFU tick — `maxmemory == 0`
//! (the default), or the `NoEviction` / `*Random` / `VolatileTtl` policies. The
//! true LRU/LFU policies (`*Lru` / `*Lfu`) instead take the exclusive lock so
//! each access stamps the clock the eviction scorer ranks by. Read-only
//! aggregations (`DBSIZE`, `used_memory`, the `INFO` counters) likewise take
//! shared locks so a full-keyspace scan doesn't stall concurrent writers.
//!
//! This is a **lock-correctness** property, not a throughput one: a read-only
//! operation doesn't hold the exclusive lock against a concurrent writer on its
//! shard. It is **not** a lock-free read path — concurrent readers still
//! contend on the shard's `RwLock` word (a shared cache line), so read scaling
//! is bounded by **shard count**, not core count. To spread read/write
//! contention across cores, raise `Config::shards`.
//!
//! **Known limitation:** the sibling reads (`hget`, `exists`, `smembers`,
//! `zscore`, `llen`, `scard`, `zcard`, `type_of`, `ttl_ms`, …) currently still
//! take the shard's *write* lock even though the underlying keyspace methods
//! are read-only.
//!
//! # Cargo features
//!
//! `default` is the full surface. For constrained targets (IoT / edge)
//! cut it down with `default-features = false, features = [...]`:
//!
//! | feature | adds |
//! |---------|------|
//! | `core` | in-memory KV + TTL + pub/sub + pipeline/atomic (the minimal base) |
//! | `persist` | snapshot + AOF durability (`with_persist`, replay on open) |
//! | `index` | secondary indexes + views |
//! | `text` | full-text index segments (implies `index`) |
//! | `vector` | HNSW vector index segments (implies `index`) |
//! | `replicate` | embed-as-replica / embed-as-writer + CDC feed (implies `persist`) |
//! | `listener` | the read-only RESP listener |
//! | `host-log` | `Store::dispatch_argv_recorded`: the frames a command's write records, for a host that keeps the log itself |
//! | `tier` | transparent tiering: `with_tier_budget` and the cold value log under `<data_dir>/tier/` (implies `persist`) |
//! | `streams-geo` | the stream (`X*`) and geo (`GEO*`) commands on `dispatch_argv`, and in the replay of a log or a primary's stream that carries them |
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod assert_traits;
mod config;
#[cfg(feature = "replicate")]
mod config_secure;
mod config_stage;
mod dispatch;
#[cfg(feature = "host-log")]
mod host_log;
mod info;
mod info_compression;
#[cfg(all(feature = "listener", not(target_arch = "wasm32")))]
mod listener;
// Unconditional: `OpenReport` rides the DropGuard and the Store
// handle in every archetype (a no-persist open reports zeros); only
// the sink wiring stays persist-gated in config.rs.
mod metric;
mod modes;
mod op_manifest;
mod ops;
mod ops_atomic;
mod ops_atomic_all;
#[cfg(feature = "index")]
mod ops_atomic_all_index;
mod ops_atomic_all_reads;
mod ops_atomic_txn;
mod ops_bitmap;
mod ops_blocking;
mod ops_bonus;
mod ops_coll;
#[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
mod ops_feed;
mod ops_hash_ttl;
#[cfg(feature = "index")]
mod ops_index;
#[cfg(feature = "index")]
mod ops_index_changes;
#[cfg(feature = "index")]
mod ops_index_cold;
#[cfg(feature = "index")]
mod ops_index_sync;
#[cfg(feature = "index")]
mod ops_index_tidy;
#[cfg(all(feature = "index", feature = "persist", not(target_arch = "wasm32")))]
mod ops_index_window;
mod ops_keyspace;
mod ops_more;
mod ops_p2;
mod ops_p3;
mod ops_pipeline;
mod ops_reconcile;
mod ops_scan;
pub use ops_scan::KeysIter;
#[cfg(feature = "index")]
mod catalog_record;
mod ops_snapshot_view;
#[cfg(feature = "index")]
mod ops_table;
#[cfg(feature = "index")]
mod ops_table_stamps;
#[cfg(feature = "index")]
mod ops_view;
mod ops_zset_algebra;
mod ops_zset_flags;
mod store_glue;
pub use ops_atomic::AtomicCtx;
pub use ops_atomic_all::AtomicAllShards;
// BITOP's operator lives with its arithmetic in kevy-store, so the
// server's wire path reaches the same one; the embedded API names it too.
pub use kevy_store::BitOp;
pub use ops_pipeline::Pipeline;
mod pubsub;
mod pubsub_bus;
mod reaper;
#[cfg(feature = "persist")]
mod replay;
#[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
mod replica_glue;
#[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
mod replica_runner;
#[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
mod replica_source;
#[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
mod replica_wire;
mod shard;
#[cfg(feature = "persist")]
mod shard_restore;
#[cfg(all(feature = "tier", not(target_arch = "wasm32")))]
mod shard_tier;
mod store;
mod store_inner;
#[cfg(feature = "persist")]
mod store_persist;
mod store_tick;
mod store_wire;
mod verb_keys;

#[cfg(feature = "tier")]
pub use config::TierBudgetSpec;
pub use config::{Config, EvictionPolicy, TtlReaperMode};
#[cfg(feature = "replicate")]
pub use config_secure::{Keypair, LinkKeys};
#[cfg(feature = "tier")]
mod config_tier;
#[cfg(feature = "persist")]
pub use config::{AppendFsync, ReplayMode};
pub use info::{KevyInfo, KevyTierCompression, KevyTierInfo};
#[cfg(feature = "index")]
pub use kevy_index::SortOrder;
#[cfg(feature = "index")]
pub use kevy_index::{AggBy, AnnSpec, GroupStats, Leaf as ViewLeaf, Tree as ViewTree, ViewMode};
#[cfg(feature = "index")]
pub use kevy_index::{
    Cursor as IndexCursor, IndexKind, IndexSpec, IndexValue, SegmentStats as IndexStats,
    ValType as IndexValType,
};
#[cfg(feature = "persist")]
pub use kevy_persist::RewriteStats;
#[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
pub use kevy_replicate::feed::FeedPosition;
pub use kevy_store::{
    ExpireStats, GetShared, HExpireCode, HExpireCond, InsertPosition, KevyError, KevyResult,
    ScoreBound, ScoreCompare, SetCondition, StoreError, ZAggregate, ZaddFlags, ZaddReport,
};
#[cfg(feature = "persist")]
pub use metric::KevyMetric;
pub use metric::OpenReport;
pub use modes::CopyMode;
#[cfg(feature = "text")]
pub use modes::TokenPositions;
#[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
pub use ops_feed::{Change, ChangeBatch, FeedError, PrefixInfo};
#[cfg(feature = "index")]
pub use ops_index::IndexPage;
#[cfg(feature = "index")]
pub use ops_index::advise::IdxAdvice;
#[cfg(feature = "index")]
pub use ops_index::claused::ScalarPage;
#[cfg(feature = "text")]
pub use ops_index::highlight::{FacetCounts, MatchPage};
#[cfg(feature = "text")]
pub use ops_index::opts::MatchOpts;
#[cfg(feature = "index")]
pub use ops_index::opts::{ScalarQueryOpts, ValueFilter};
pub use ops_reconcile::ReconcileReport;
pub use ops_snapshot_view::{Snapshot, SnapshotEntry};
#[cfg(feature = "index")]
pub use ops_view::ViewPage;
// The types `Store::table_declare` and the TABLE methods take and return,
// so a caller needs no direct kevy-index dependency.
#[cfg(feature = "index")]
pub use kevy_index::{IndexVerify, OrderPath, TableEnsure, TableIndex, TableSpec, TableVerify};
#[cfg(feature = "index")]
pub use kevy_store::RowFreshness;
// `each_prefix` hands the callback a `kevy_store::Value` — same class of
// gap: a public signature whose type the facade could not name.
pub use kevy_store::Value;
pub use pubsub::{PubsubEvent, Subscription};
pub use store::{Store, WeakStore};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

/// Feed kevy's clocks on `wasm32-unknown-unknown`, which has neither
/// `Instant` nor `SystemTime`. Without a host-fed clock, TTL operations and
/// the reaper would trap. Call [`set_clock_ns`] (monotonic ns, e.g.
/// `Date.now() * 1e6`) before TTL-sensitive ops and once per `tick`, and
/// [`set_wall_clock_ms`] (Unix-epoch millis) if you use `XADD` auto-IDs or
/// `EXPIREAT`. No-ops conceptually on native targets — hence wasm-only.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub use kevy_store::{set_clock_ns, set_wall_clock_ms};
