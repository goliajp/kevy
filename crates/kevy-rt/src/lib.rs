//! kevy-rt — shared-nothing, thread-per-core runtime.
//!
//! Each core runs its own reactor (kqueue/epoll) and owns one **shard** of the
//! keyspace (`hash(key) % nshards`). There is no shared mutable state and no
//! lock on the hot path — cores communicate only by message passing over
//! channels, woken via a self-pipe ([`kevy_sys::Waker`]). Connections are spread
//! across cores by `SO_REUSEPORT`; a command whose key lives on another core is
//! forwarded to that core, executed there, and the reply routed back to the
//! originating connection.
//!
//! Per-connection reply ordering is preserved (RESP is pipelined): each command
//! gets a monotonic seq; replies are emitted only in contiguous seq order, so an
//! async cross-core reply never overtakes an earlier one.
//!
//! The cross-core channel currently uses `std::sync::mpsc` (pure Rust, zero
//! deps); swapping in a lock-free SPSC/MPSC ring is a perf-polish item.
//! Command semantics are injected via the [`Commands`] trait, keeping the
//! runtime independent of the concrete command set. Part of the [kevy] server.
//!
//! [kevy]: https://crates.io/crates/kevy
//!
//! # Module map
//!
//! - [`Runtime`] (in `runtime`) — public entry point; spawns one `shard` per core.
//! - `shard` — the per-core reactor: sockets, the inbound queue, reply flushing.
//! - `exec` — command semantics: routing, execution, and result reduction.
//! - `message` — internal cross-core work/result types.
//! - `conn` — per-connection state (input/output, seq ring, subscriptions).
//! - `reduce` — reply reduction (`materialize`) and pure helpers (set algebra,
//!   shard hashing, pub/sub framing).
//!
//! # Example
//!
//! Implement [`Commands`] for your command set and run it. ([`Store`] is
//! re-exported so you don't need a separate dependency.)
//!
//! ```
//! use kevy_rt::{ArgvView, Commands, Route, Runtime, Store, TxnKind};
//! use std::io::{Read, Write};
//! use std::sync::Arc;
//! use std::sync::atomic::{AtomicBool, Ordering};
//!
//! #[derive(Clone)]
//! struct MyCommands;
//! impl Commands for MyCommands {
//!     fn route<A: ArgvView + ?Sized>(&self, args: &A) -> Route {
//!         if args.len() >= 2 { Route::Single(1) } else { Route::Local }
//!     }
//!     fn dispatch<A: ArgvView + ?Sized>(&self, _store: &mut Store, _args: &A) -> Vec<u8> {
//!         b"+OK\r\n".to_vec()
//!     }
//!     fn is_quit<A: ArgvView + ?Sized>(&self, args: &A) -> bool {
//!         args.first().is_some_and(|c| c.eq_ignore_ascii_case(b"QUIT"))
//!     }
//!     fn is_write<A: ArgvView + ?Sized>(&self, _args: &A) -> bool { false }
//!     fn txn_kind<A: ArgvView + ?Sized>(&self, _args: &A) -> TxnKind { TxnKind::Other }
//! }
//!
//! # let port = kevy_testnet::free_port();
//! # let dir = std::env::temp_dir().join(format!("kevy-rt-example-{}", std::process::id()));
//! // Two shards on 127.0.0.1, in memory only, until `stop` is set.
//! let rt = Runtime::builder(MyCommands)
//!     .bind([127, 0, 0, 1], port)
//!     .shards(2)
//!     .with_aof(false)
//!     .with_data_dir(&dir);
//! let stop = Arc::new(AtomicBool::new(false));
//! let server = std::thread::spawn({
//!     let stop = Arc::clone(&stop);
//!     move || rt.run(stop)
//! });
//! # kevy_testnet::assert_listening(port, "the example runtime");
//!
//! let mut conn = std::net::TcpStream::connect(("127.0.0.1", port))?;
//! conn.write_all(b"*3\r\n$3\r\nSET\r\n$1\r\nk\r\n$1\r\nv\r\n")?;
//! let mut reply = [0; 5];
//! conn.read_exact(&mut reply)?;
//! assert_eq!(&reply, b"+OK\r\n");
//!
//! stop.store(true, Ordering::Relaxed);
//! server.join().expect("no shard panicked")?;
//! # let _ = std::fs::remove_dir_all(&dir);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
// Almost entirely safe: the only `unsafe` is in `uring_reactor` (Linux io_uring),
// which needs raw buffer pointers for zero-allocation completion I/O — on the hot
// path toward kevy's disk-I/O-ceiling goal, where a buffer-ownership safe wrapper
// would add per-op cost. Each such block documents its invariant; the
// epoll/kqueue path and every other module stay safe, and all libc lives in
// kevy-sys.

//! Every public item here is documented, and the lint keeps it that
//! way: kevy-rt is the reactor, and `warnings = "deny"` turns a new
//! gap into a compile error rather than a number that drifts. Closed
//! from 35 sites in v6 — all of them fields inside well-documented
//! variants, which is where prose review does not look.
#![warn(missing_docs)]
// `--cfg loom` is a known custom cfg: it swaps the park/wake fence's atomic
// for loom's instrumented one and publishes `park_fence` so `tests/loom.rs`
// can schedule it. rustc cannot learn a RUSTFLAGS-set cfg name, so silence
// the lint rather than let it fail every normal build.
#![allow(unexpected_cfgs)]
mod accept_balance;
mod bio;
mod block_xshard;
mod block_xshard_confirm;
mod port_claim;
pub use block_xshard_confirm::counters as serve_counters;
mod aof_writer;
mod batch_ends;
mod batch_lane;
mod block_xshard_registry;
mod block_xshard_target;
mod blocked;
mod cache_padded;
mod client_dir;
mod client_ops;
mod cluster;
mod cold_forward;
mod cold_reader;
mod cold_wait;
mod conn;
mod exec;
mod exec_bitop;
mod exec_build;
mod exec_client_intercept;
mod exec_clock;
mod exec_copy;
mod exec_crossslot;
mod exec_dispatch;
mod exec_ext;
mod exec_feed;
mod exec_first_hit;
mod exec_fold;
mod exec_geostore;
mod exec_hold;
mod exec_listmove;
mod exec_listmovem;
mod exec_msetex;
mod exec_msetnx;
mod exec_mutated;
mod exec_notify;
mod exec_op;
mod exec_propagate;
mod exec_pubsub;
mod exec_pubsub_info;
mod exec_pubsub_pattern;
mod exec_read_across;
mod exec_rename;
mod exec_replwait;
mod exec_reset;
mod exec_scan;
mod exec_slowlog;
mod exec_smove;
mod exec_txn;
mod exec_watch;
mod exec_xread;
mod exec_zalgebra;
mod inbox;
mod lua_publish_bridge;
mod lua_wake_bridge;
mod message;
mod message_agg;
mod message_inbound;
mod message_kinds;
mod message_part;
// Private in every normal build. A `--cfg loom` build publishes it so
// `tests/loom.rs` — a separate crate — can schedule the real functions
// instead of a hand-built replica of them. The public API is unchanged
// for every build anyone ships.
#[cfg(loom)]
pub mod park_fence;
#[cfg(not(loom))]
mod park_fence;
mod persist_jobs;
mod persist_queue;
mod persist_rewrite;
mod persist_worker;
pub mod propagation;
mod pubsub_frames;
mod reduce;
mod repl_trace;
mod replica_inbox;
mod replication;
mod replication_apply;
mod replication_gate;
mod replication_io;
mod replication_pump;
mod replication_secure;
mod replication_trace;
mod reply_batch;
mod reshard;
mod restore_gate;
mod route;
mod route_xgroup;
mod runtime;
mod runtime_builders;
mod runtime_run;
mod runtime_thread;
mod script_record;
mod shard;
mod shard_flush;
mod shard_lifecycle;
mod shard_run;
mod shard_tick;
mod slow_iter;
mod small_reply;
mod txn_kind;
mod types;
#[cfg(target_os = "linux")]
mod uring_aof;
#[cfg(target_os = "linux")]
mod uring_arm;
#[cfg(target_os = "linux")]
mod uring_bigbulk;
#[cfg(target_os = "linux")]
mod uring_bigbulk_b2alt;
#[cfg(target_os = "linux")]
mod uring_bigbulk_probe;
#[cfg(target_os = "linux")]
mod uring_conn;
#[cfg(any(target_os = "linux", test))] // `test` too: pure, tested everywhere
mod uring_idle;
#[cfg(target_os = "linux")]
mod uring_inbox;
#[cfg(target_os = "linux")]
mod uring_io;
#[cfg(target_os = "linux")]
mod uring_io_write;
#[cfg(target_os = "linux")]
mod uring_ops;
#[cfg(target_os = "linux")]
mod uring_park;
#[cfg(target_os = "linux")]
mod uring_reactor;
#[cfg(target_os = "linux")]
mod uring_setup;
#[cfg(any(target_os = "linux", test))] // `test` too: pure, tested everywhere
mod uring_stall_cadence;
#[cfg(target_os = "linux")]
mod uring_stalldump;
#[cfg(target_os = "linux")]
mod uring_wake;
#[cfg(any(target_os = "linux", test))] // `test` too: pure, tested everywhere
mod uring_write_linearize;
mod verb_id;

/// Hard cap on a single connection's accumulated unflushed reply
/// bytes. A client that stops reading (or a slow pub/sub subscriber)
/// lets its per-conn output buffer grow without bound; past this it is
/// disconnected so it can't OOM the shard. Deliberately generous
/// (512 MiB, one max bulk's order of magnitude): a legitimate large
/// reply drains progressively and never accumulates near it — only a
/// non-draining reader does. Enforced out-of-band per tick by
/// `Shard::enforce_output_limit` / `uring_enforce_output_limit`.
pub(crate) const CLIENT_OUTPUT_HARD_LIMIT: usize = 512 * 1024 * 1024;

/// Cap on a conn's ACCUMULATED unparsed input (Redis's
/// client-query-buffer-limit, same 1GB default): a client streaming an
/// incomplete-but-valid giant frame (1M declared args × 512MB bulks)
/// would otherwise grow `conn.input` without bound and OOM the shard.
/// Overridable via `KEVY_DEBUG_INPUT_LIMIT` (a debug surface, like
/// `KEVY_DEBUG_STALL_MS`) so the guard is e2e-testable without
/// streaming a real gigabyte.
pub(crate) const CLIENT_INPUT_HARD_LIMIT: usize = 1024 * 1024 * 1024;

pub use blocked::{BlockHint, BlockKind};
pub use client_dir::client_name_ok;
pub use client_ops::{ClientKillFilter, ClientListError, ClientListFilter, KillReply};
pub use cluster::{relayed_client, shard_slot_range};
pub use exec_geostore::GeoHits;
pub use exec_slowlog::SlowlogSub;
pub use kevy_config::NotificationFlags;
pub use kevy_persist::Fsync;
pub use kevy_resp::ops_table::NotifyKind;
pub use kevy_resp::{Argv, ArgvBorrowed, ArgvView, RespVersion};
pub use kevy_store::Store;
pub use lua_publish_bridge::lua_publish;
pub use lua_wake_bridge::push_lua_wake_key;
pub use message::{MultiOp, ZCombine};
pub use reduce::shard_of as shard_of_key;
pub use repl_trace::{repl_trace, repl_trace_line};
pub use replica_inbox::{
    ReplicaApply, ReplicaInboxReceiver, ReplicaInboxSender, SnapshotGate, replica_inbox_pair,
};
pub use replication_gate::{RecordApplyGuard, ReplicatedApplyGuard, applying_record};
pub use replication_secure::ReplicationSecurity;
pub use route::Route;
pub use route_xgroup::XGroupCtx;
pub use runtime::Runtime;
pub use txn_kind::TxnKind;
pub use types::{ExtensionReduced, LiveRuntimeConfig, ReplicaAck, ReplicaViewRow, ResolvedCmd};
pub use verb_id::VerbId;

const _: () = {
    const fn send_sync<T: Send + Sync>() {}
    // a shard owns its receiver alone
    const fn send<T: Send>() {}
    send_sync::<BlockHint>();
    send_sync::<BlockKind>();
    send_sync::<ClientKillFilter>();
    send_sync::<KillReply>();
    send_sync::<GeoHits>();
    send_sync::<SlowlogSub>();
    send_sync::<MultiOp>();
    send_sync::<ZCombine>();
    send_sync::<propagation::Propagate>();
    send_sync::<ReplicaApply>();
    send_sync::<ReplicaInboxSender>();
    send::<ReplicaInboxReceiver>();
    send_sync::<SnapshotGate>();
    send_sync::<RecordApplyGuard>();
    send_sync::<ReplicatedApplyGuard>();
    send_sync::<ReplicationSecurity>();
    send_sync::<Route>();
    send_sync::<XGroupCtx>();
    send_sync::<ExtensionReduced>();
    send_sync::<LiveRuntimeConfig>();
    send_sync::<ReplicaAck>();
    send_sync::<ResolvedCmd>();
    send_sync::<TxnKind>();
};

pub use crate::commands_trait::Commands;
mod commands_trait;
#[cfg(test)]
mod commands_trait_tests;
