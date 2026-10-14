//! kevy-store — the keyspace.
//!
//! A single-threaded, multi-type keyspace with lazy expiration. Each type
//! answers as Redis does, held in kevy's own structures rather than Redis's
//! encodings; most have a small inline form, a general form, and for very
//! large values (past 16,384 elements) a form split into copy-on-write
//! pieces, so a snapshot taken while the value changes copies a piece, not
//! the whole value:
//!
//! | Type | Forms |
//! |------|-------|
//! | String | inline bytes (up to 23), an integer, or shared heap bytes |
//! | Hash | inline pairs, `KevyMap`, bucket-sharded `SegMap`, or a packed row for a declared table |
//! | Set | inline members, `KevySet`, or bucket-sharded `SegMap` |
//! | List | inline items, `VecDeque`, or a deque of shared segments |
//! | Sorted set | inline pairs, `KevyMap` plus a rank tree, or a sharded member map plus a B+ tree |
//! | Stream | entries in ID order plus consumer groups |
//! | Array | values in chunks of 256 slots, allocated only where values are |
//!
//! Wrong-type access returns [`StoreError::WrongType`]. The API is `&mut self`
//! and lock-free, so a thread-per-core runtime ([kevy-rt]) can own one shard per
//! core with no locking. Part of the [kevy] key–value server.
//!
//! `maxmemory` enforcement and the eight [`EvictionPolicy`] values are set
//! with [`Store::set_max_memory`]. With `maxmemory == 0` (the default) the hot-path
//! cost collapses to a single predicted-not-taken branch, matching the
//! "unlimited" mode in Redis byte-for-byte.
//!
//! [kevy]: https://crates.io/crates/kevy
//! [kevy-rt]: https://crates.io/crates/kevy-rt
//!
//! # Example
//!
//! ```
//! use kevy_store::Store;
//!
//! use std::borrow::Cow;
//! let mut s = Store::new();
//! s.set(b"greeting", b"hello".to_vec(), None, kevy_store::SetCondition::Always);
//! assert_eq!(s.get(b"greeting").unwrap(), Some(Cow::Borrowed(&b"hello"[..])));
//!
//! s.hset(b"user:1", &[(b"name".as_slice(), b"alice".as_slice())]).unwrap();
//! assert_eq!(s.hget(b"user:1", b"name").unwrap(), Some(&b"alice"[..]));
//!
//! // A string command on a hash key is a type error, as in Redis.
//! assert_eq!(s.get(b"user:1"), Err(kevy_store::StoreError::WrongType));
//! ```
#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(all(not(feature = "std"), not(feature = "external-clock")))]
compile_error!(
    "kevy-store without `std` needs the `external-clock` feature: the TTL \
     clock must be host-fed when std::time is unavailable"
);

extern crate alloc;

/// The alloc-crate slice of the std prelude, for `no_std` builds — glob-
/// imported per file so the std build stays byte-for-byte untouched.
#[cfg(not(feature = "std"))]
pub(crate) mod nostd_prelude {
    pub(crate) use alloc::boxed::Box;
    pub(crate) use alloc::format;
    pub(crate) use alloc::string::{String, ToString};
    pub(crate) use alloc::vec::Vec;
}
#[cfg(not(feature = "std"))]
use nostd_prelude::*;

/// The two side maps (`hfttl`, `watch_versions`) ride std's table on std
/// and the self-hosted `KevyMap` without it.
#[cfg(feature = "std")]
pub(crate) type SideMap<K, V> = std::collections::HashMap<K, V>;
#[cfg(not(feature = "std"))]
pub(crate) type SideMap<K, V> = kevy_map::KevyMap<K, V>;

mod accounting;
mod array;
mod array_ops;
mod array_value;
pub use array::{ARRAY_CHUNK_SLOTS, ARRAY_MAX_INDEX, ArrayData};
pub use array_value::{ArrayValue, array_text};
#[cfg(feature = "std")]
mod bio_drop;
#[cfg(not(feature = "std"))]
#[path = "bio_drop_inline.rs"]
mod bio_drop;
mod bitfield;
mod bitmap;
mod bitop;
mod clock;
mod collection_scan;
mod cond;
pub use cond::{InsertPosition, ListEnd, ScoreCompare, SetCondition};
pub use list_movem::ListMoveMany;
mod defrag;
pub use defrag::{DefragHint, DefragStep};
mod entry;
mod entry_weight;
mod error;
mod float_incr;
pub use bitmap::BitUnit;
pub use bitop::BitOp;
pub use error::{KevyError, KevyResult};
mod evict;
pub mod expire;
pub(crate) use entry::Entry;
pub use expire::ExpireStats;
pub use store_admin::DetachedEntries;
mod hash;
mod hash_read;
mod hash_weight;
mod hll;
mod increx;
pub use hash_read::FieldValuePairs;
pub use increx::{Increx, IncrexBounds, IncrexTtl, IncrexWrite};
mod hash_ttl;
mod hash_ttl_read;
pub use hash_ttl::{HExpireCode, HExpireCond};
mod digest;
mod elements;
mod keyspace;
mod keyspace_deadline;
mod keyspace_load;
mod keyspace_map;
mod keyspace_rename;
mod list;
mod list_pop;
mod list_read;
pub mod list_seg;
mod notify;
mod rng;
mod row_watch;
mod row_watch_store;
mod stamps;
pub use row_watch::{RowChange, RowChanges, RowWatch};
pub use stamps::RowFreshness;
mod scan;
pub mod seg_map;
pub use notify::KeyspaceEvent;
mod list_movem;
mod list_ops;
mod set;
mod set_read;
mod small_set;
pub use small_set::{SmallSetData, SmallSetIter};
pub mod packed_row;
mod small_hash;
mod value_weight;
pub use small_hash::{SmallHashData, SmallHashIter};
mod small_list;
pub use small_list::{SmallListData, SmallListIter};
mod small_zset;
pub use small_zset::{SmallZSetData, SmallZSetIter};
mod snapshot;
pub use snapshot::SnapshotView;
mod cold_entry;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
mod peek_each;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
mod segrows;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
mod segrows_error;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
mod segwindow;
mod stream;
mod string;
mod string_rmw;
mod string_set;
mod tier;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
mod tier_batch;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
mod tier_codec;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
mod tier_codec_coll;
mod tier_demote;
mod tier_serve;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
mod tier_state;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
mod tier_stats;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
mod tier_ticket;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub use {segrows::SealedRows, segrows_error::SegRowsError};

// the cold tier's public signatures name these; a caller can name them too
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub use kevy_vlog::{CompressionStats, VlogFile, VlogRef};
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub use peek_each::PeekFields;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub use tier::TierStats;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub use tier_serve::{ColdBatchReader, ColdRead, PeekRow, SyncColdRead};
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub use tier_ticket::{ColdBytes, ColdReadPlan, ColdTicket, STAGED_MAX};
mod types;
pub use types::{EvictionPolicy, RANDOM_REPEATS_MAX, RenameOutcome, STRING_MAX_BYTES, StoreError};
mod util;
mod value;
mod value_cold;
mod value_enum;
mod zindex;
mod zset;
mod zset_algebra;
mod zset_lex;
mod zset_pick;
mod zset_range;
pub mod zset_seg;
mod zset_select;
pub use zset_algebra::{ZAggregate, zdiff, zinter, zintercard, zunion};
mod zset_flags;
pub use bitfield::{BitFieldOp, BitType, Overflow};
pub use stream::{
    APPROX_TRIM_LIMIT, AckMode, AutoclaimResult, ClaimMode, ConsumerGroup, ConsumerState,
    DroppedRef, EntryBatch, GroupBatch, GroupCreateMode, LoadedGroup, LoadedPelEntry,
    LoadedStreamEntry, MissingStream, NackMode, NackUnpending, PelEntry, PendingExtended,
    PendingExtendedRow, PendingSummary, RELEASED_DELIVERY, ReadGroupId, StreamData, StreamId,
    StreamIdError, TrimMode, TrimRefs, TrimTo, Trimmed, XAddIdSpec, XClaimOpts, now_unix_ms,
    parse_explicit_id, parse_range_end, parse_range_start, parse_xadd_id,
};
pub use string::{GetReply, GetShared};
pub use util::{glob_match, glob_match_nocase};
pub use value::*;
pub use zset_flags::{ZaddFlags, ZaddReport};
pub use zset_lex::{LexBound, LexEnd};
pub use zset_select::{ZOrder, ZRange, ZSpan};

/// Feed kevy's monotonic clock where the host supplies time: on
/// `wasm32-unknown-unknown`, which has no `Instant`, and in builds with the
/// `external-clock` feature (no_std targets). The host advances time (ns
/// since an arbitrary fixed epoch, e.g. `Date.now() * 1e6`) before
/// TTL-sensitive ops and once per reaper tick. Other targets read the OS
/// clock and do not have this function.
#[cfg(any(feature = "external-clock", all(target_arch = "wasm32", target_os = "unknown")))]
pub use clock::set_clock_ns;
/// Feed kevy's wall clock (Unix-epoch millis, e.g. `Date.now()`) where the
/// host supplies time: on `wasm32-unknown-unknown`, where
/// `SystemTime::now()` traps, and with the `external-clock` feature. Used by
/// `XADD` auto-IDs and `EXPIREAT`/`PEXPIREAT`.
#[cfg(any(feature = "external-clock", all(target_arch = "wasm32", target_os = "unknown")))]
pub use clock::set_wall_clock_ms;
pub(crate) use clock::{deadline_at, now_ns, pack_deadline, remaining_ms};
use kevy_map::KevyMap;

/// A single-database keyspace.
///
/// The keyspace map is a [`KevyMap`] — a pure-Rust open-addressing Swiss
/// table tuned for kevy's per-shard, single-trust-domain keyspace. The
/// hasher is [`kevy_hash::KevyHash`] (one-call inlinable; no DoS hardening
/// since the shard is single-threaded with no cross-trust keys). Owning the
/// table also exposes bucket addresses for software prefetch on the batch
/// driver.
///
/// ```
/// use core::time::Duration;
/// use kevy_store::{SetCondition, Store};
/// let mut s = Store::new();
/// assert!(s.set(b"k", b"v".to_vec(), Some(Duration::from_secs(60)), SetCondition::Always));
/// assert_eq!(s.type_of(b"k"), "string");
/// assert_eq!(s.del(&[b"k".as_slice(), b"missing"]), 1);
/// assert_eq!(s.type_of(b"k"), "none");
/// ```
#[derive(Debug, Default)]
pub struct Store {
    pub(crate) map: keyspace_map::Keyspace,
    pub(crate) defrag: defrag::DefragState,
    /// The random source for SPOP, SRANDMEMBER and the other random picks.
    pub(crate) rng: rng::Rng,
    /// Per-field hash TTLs: key → (field → absolute unix-ms
    /// deadline). Holds ONLY keys with live field TTLs — one
    /// `is_empty()` branch per hash access when the feature is unused.
    pub(crate) hfttl: SideMap<SmallBytes, KevyMap<SmallBytes, u64>>,
    /// Whether a row under a declared prefix may take the packed
    /// representation. Off means every hash keeps the general form, which is
    /// what makes the packed row measurable: the same binary answers both
    /// ways, so a comparison is one flag apart rather than two builds apart.
    pub(crate) packed_rows: bool,
    /// The column-name lists packed rows point at, one per table shape.
    /// A row is packed on its table's list, and a row back from the cold
    /// tier — whose payload names only the columns it has — is rebuilt on
    /// the first list here that names all of them, so a table's rows hold
    /// one list between them instead of a copy each.
    pub(crate) row_shapes: Vec<packed_row::ColumnNames>,
    /// Coarse cached monotonic clock (ns since [`epoch`]), refreshed by the
    /// reactor loop / reaper tick via [`Self::refresh_clock`]. Lazy expiry on
    /// the read path (`live_entry`) compares deadlines against this instead of
    /// calling `Instant::now()` per access — the Redis cached-`mstime` model.
    /// `0` (the `Default`) reads as "epoch" → keys look live until the first
    /// refresh, the safe direction (expires at most one refresh-interval late,
    /// never early — writes stamp deadlines from a *fresh* clock).
    pub(crate) cached_ns: u64,
    /// Whether lazy expiry trusts `Self::cached_ns` (set by a reactor/reaper
    /// that calls [`Self::refresh_clock`]) instead of reading a fresh clock per
    /// access. Enabled by the server reactor and the embedded background
    /// reaper; left `false` (the `Default`) for manual-reaper / bare-`Store`
    /// use, where nothing refreshes the cache so each access reads fresh —
    /// preserving "lazy expiry works without an explicit tick".
    pub(crate) cached_clock: bool,
    /// Live byte estimate: the per-entry weights plus the keyspace table at
    /// its real size. Compared against [`Self::maxmemory`] to drive eviction.
    pub(crate) used_memory: u64,
    /// Soft byte ceiling. `0` = unlimited; the entire accounting + eviction
    /// machinery short-circuits to a single not-taken branch in that case.
    pub(crate) maxmemory: u64,
    /// Growing writes refused whatever `maxmemory` says (the tier's hard stop).
    pub(crate) memory_refused: bool,
    /// `maxmemory > 0 || memory_refused`: the one field the write path reads.
    pub(crate) write_gate: bool,
    /// Active eviction policy. Only consulted when `used_memory > maxmemory`.
    pub(crate) eviction_policy: EvictionPolicy,
    /// Total keys evicted by [`Self::try_evict_after_write`] — surfaced via
    /// `INFO memory` / `MEMORY STATS`.
    pub(crate) evictions_total: u64,
    /// Monotonic access counter; the upper 32 bits are unused, the lower 32
    /// stamp the access clock in each entry's side word while eviction or
    /// tiering is on.
    pub(crate) clock_counter: u64,
    /// The keyspace table's bytes as `used_memory` last charged them.
    pub(crate) keyspace_bytes: u64,
    /// `used_memory` peak across the shard's lifetime; surfaced as
    /// `used_memory_peak` in `INFO memory`.
    pub(crate) used_memory_peak: u64,
    /// Keys expired since startup (lazy reap path and
    /// [`Self::tick_expire`]), reported as `expired_keys` in `INFO`.
    pub(crate) expired_keys_total: u64,
    /// Which store-origin keyspace events to capture (see
    /// [`crate::notify`]). All-off default = every hook is one byte
    /// test.
    pub(crate) notify_capture: u8,
    /// Captured events awaiting the serving layer's drain
    /// ([`Self::take_notify_events`]), in capture order.
    pub(crate) notify_events: Vec<(notify::KeyspaceEvent, Vec<u8>)>,
    /// Keys this store dropped because their TTL passed, awaiting the
    /// serving layer's drain ([`Self::take_expired_keys`]).
    ///
    /// Separate from `notify_events` and **always on**, because it
    /// carries correctness rather than observability: an expiring key
    /// must still leave every secondary index and invalidate every
    /// WATCH on it, and neither may depend on whether some client
    /// happened to subscribe to keyspace notifications.
    pub(crate) expired_keys: Vec<Vec<u8>>,
    /// Count of live keys carrying a TTL — the size of Redis's "expire set"
    /// (`INFO keyspace`'s `expires=`). Maintained in O(1) at every TTL
    /// transition (`insert_entry` / `remove_entry` deltas + the in-place
    /// EXPIRE / PERSIST / SET sites) so the gauge never pays an O(n) keyspace
    /// scan; [`Self::ttl_pending_count`] is the O(n) ground truth used to
    /// assert this counter never drifts.
    pub(crate) expires: u64,
    /// `WATCH` version counters — present only for keys that have been
    /// `WATCH`-ed at least once. [`Self::record_watch`] inserts the entry
    /// (version 0 = "never written since first watch"); every subsequent
    /// write on this shard calls [`Self::bump_if_watched`] which increments
    /// only if the key is present in the map. Keys never `WATCH`-ed pay
    /// one empty-map hashmap lookup per write (~10 ns).
    ///
    /// The map grows monotonically — entries are never evicted, even
    /// when no conn is currently watching the key. Each entry is
    /// `Vec<u8>` + `u64` (~30 B plus the key), touched only on writes
    /// and WATCH calls.
    pub(crate) watch_versions: SideMap<Vec<u8>, u64>,
    /// Optional handle to the runtime's bio thread. Set by
    /// `kevy-rt::Runtime::run` via [`Self::set_bio_drop_sender`] before
    /// the shard reactor loop starts. `None` = inline drop (bare-Store
    /// embedders, snapshots-loader programs, the test harness — anything
    /// without a kevy-rt runtime around it). Reads on the hot path are
    /// one `Option::as_ref` branch; the steady-state inline-drop path
    /// pays nothing beyond that branch.
    #[cfg(feature = "std")]
    pub(crate) bio_drop_sender: Option<value::BioDropSender>,
    /// Batch-send buffer. Heavy `Value`s displaced by SET
    /// overwrites accumulate here instead of paying one mpsc send per
    /// drop; flushed in one `mpsc::Sender::send` at the end of every
    /// reactor iteration (via [`Self::flush_pending_drops`], invoked
    /// from `kevy-rt`'s epoll + io_uring reactor loops before the AOF
    /// fsync window). Amortising the channel cost over N drops lets
    /// the heap-heavy threshold ([`HEAP_HEAVY_BYTES`]) sit low enough
    /// that mid-sized overwrites benefit, while small drops still go
    /// inline (the push and flush would cost more than the free).
    ///
    /// **Latency window**: drops sit in this buffer ≤ one reactor
    /// iteration (10s of µs at busy-poll, ≤ park-timeout at idle —
    /// 50 ms by default). On a reactor with no traffic the buffer
    /// stays small (no new SETs to displace anything); on a reactor
    /// with sustained writes the per-iter flush fires fast enough
    /// that worst-case stall is bounded by `MAX_PENDING_DROPS`.
    ///
    /// **Bounded growth**: at `MAX_PENDING_DROPS` items the
    /// `maybe_offload_drop` path force-flushes — protects against
    /// pathological "thousand SETs in one iter never flush" cases
    /// (would otherwise hold thousands of `Value`s in RAM until the
    /// iteration ends).
    #[cfg(feature = "std")]
    pub(crate) pending_drops: Vec<Value>,
    /// Transparent-tiering state. `None` = off —
    /// today's paths byte-identical ([`Store::enable_tiering`]).
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(crate) tier: Option<tier::TierState>,
    /// Row-segment directory — the persistent second backing behind
    /// `Value::Cold` ([`segrows`]). `None` = off, today's paths
    /// byte-identical.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(crate) segrows: Option<segrows::SegRows>,
    /// Hot gate for the stub funnels: true iff EITHER cold backing
    /// (vlog tier / row segments) is enabled. One predictable branch
    /// keeps tier_serve/tier_resolve at their no-backing cost on
    /// deployments that never demote.
    #[cfg_attr(any(not(feature = "std"), target_arch = "wasm32"), allow(dead_code))]
    pub(crate) cold_backing: bool,
    /// The promotion gate's first-touch serve scratch (`tier_serve`):
    /// a cold value decoded for ONE read, never installed in the map.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(crate) tier_scratch: Option<Entry>,
    /// A cold record read with the lock released, waiting for the read
    /// it was fetched for ([`Store::stage_cold`]).
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(crate) tier_staged: Vec<tier_ticket::Staged>,
    /// Bulk-read (no-promote peek) mode, scoped by
    /// [`Store::peek_scope`]: while set, a cold materializing read serves
    /// via pread WITHOUT setting the probation mark and WITHOUT
    /// promoting — digest / scope-move / export reads are not access
    /// signals.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(crate) tier_peek: bool,
}

mod store_admin;

/// No row-segment backend on this target.
#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
impl Store {
    /// Cfg twin of the segrows accessor: always empty.
    pub fn row_seg_files(&self) -> Vec<(u32, alloc::string::String)> {
        Vec::new()
    }
}

// accounting helpers, re-exported for the crate-wide paths
pub(crate) use util::{apply_delta, key_heap_bytes_for};

mod send_sync;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_array;
#[cfg(test)]
mod tests_bit_in_place;
#[cfg(test)]
mod tests_collection_scan;
#[cfg(test)]
mod tests_far_deadline;
#[cfg(test)]
mod tests_list_seg;
#[cfg(test)]
mod tests_live_entry;
#[cfg(test)]
mod tests_memory;
#[cfg(test)]
mod tests_range_past_the_end;
#[cfg(test)]
mod tests_row_watch;
#[cfg(test)]
mod tests_score_order;
#[cfg(test)]
mod tests_seg_map;
#[cfg(test)]
mod tests_snapshot;
#[cfg(test)]
mod tests_string_encoding;
#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod tests_tier;
#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod tests_tier_budget;
#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod tests_tier_coll;
#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod tests_tier_pack;
#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod tests_tier_peek;
#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod tests_tier_ticket;
#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod tests_tier_unreadable;
#[cfg(test)]
mod tests_zadd_same_score;
#[cfg(test)]
mod tests_zset_seg;
#[cfg(test)]
mod tests_zset_select;
