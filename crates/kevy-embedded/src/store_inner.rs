//! The [`Store`]'s shared internals — per-shard [`Inner`], the
//! last-clone [`DropGuard`], and the [`WeakStore`] handle (split out
//! of `store.rs` to keep it under the 500-LOC project ceiling;
//! behaviour unchanged).

// A discarded fsync. A transient failure self-heals — `dirty` stays
// set and the next tick retries — but a persistent one (full disk,
// read-only remount, EIO) means `appendfsync everysec` has quietly
// become "never" with nothing saying so. Open question §2.
#![expect(
    clippy::let_underscore_must_use,
    reason = "a persistent fsync failure is invisible; an open question"
)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::thread::JoinHandle;

#[cfg(feature = "persist")]
use kevy_persist::Aof;

use crate::config::Config;
use crate::pubsub::PubsubBus;
#[cfg(any(feature = "persist", not(target_arch = "wasm32")))]
use crate::store::lock_write;
use crate::store::{Shards, Store};

/// Weak handle to a `Store` — does not keep the underlying keyspace alive.
///
/// Used by the URL-keyed registry in `kevy-client` so that multiple
/// `Connection::connect("mem://name")` calls share the same backing store
/// without leaking it when all strong handles go away.
///
/// ```
/// let s = kevy_embedded::Store::open(kevy_embedded::Config::default())?;
/// s.set(b"k", b"v")?;
/// let weak = s.downgrade();
/// let again = weak.upgrade().ok_or("the store is still alive")?;
/// assert_eq!(again.get(b"k")?.as_deref(), Some(&b"v"[..]), "same keyspace");
/// drop((s, again));
/// assert!(weak.upgrade().is_none(), "the last strong handle is gone");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone)]
pub struct WeakStore {
    shards: Weak<Vec<Arc<RwLock<Inner>>>>,
    guard: Weak<DropGuard>,
    config: Config,
    #[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
    feed_weak: Option<std::sync::Weak<Mutex<kevy_replicate::feed::FeedSource>>>,
    blocker_weak: Weak<crate::ops_blocking::Blocker>,
    #[cfg(feature = "index")]
    indexes_weak: Weak<crate::ops_index::IndexReg>,
    #[cfg(feature = "index")]
    views_weak: Weak<crate::ops_view::ViewReg>,
}

impl WeakStore {
    /// Try to upgrade back to a `Store`. Returns `None` if the last strong
    /// reference has already been dropped.
    pub fn upgrade(&self) -> Option<Store> {
        let guard = self.guard.upgrade()?;
        Some(Store {
            shards: self.shards.upgrade()?,
            config: self.config.clone(),
            #[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
            feed: self.feed_weak.as_ref().and_then(std::sync::Weak::upgrade),
            blocker: self.blocker_weak.upgrade()?,
            #[cfg(feature = "index")]
            indexes: self.indexes_weak.upgrade()?,
            #[cfg(feature = "index")]
            views: self.views_weak.upgrade()?,
            #[cfg(feature = "index")]
            tables: guard.catalog.tables.clone(),
            // The report rides the DropGuard (engine lifetime), so a
            // resurrection that outlives every full Store handle
            // still reports the ORIGINAL boot's replay verdict.
            open_report: guard.open_report.clone(),
            guard,
        })
    }
}

impl Store {
    /// Get a weak handle that does not keep the keyspace alive.
    pub fn downgrade(&self) -> WeakStore {
        WeakStore {
            shards: Arc::downgrade(&self.shards),
            guard: Arc::downgrade(&self.guard),
            config: self.config.clone(),
            #[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
            feed_weak: self.feed.as_ref().map(Arc::downgrade),
            blocker_weak: Arc::downgrade(&self.blocker),
            #[cfg(feature = "index")]
            indexes_weak: Arc::downgrade(&self.indexes),
            #[cfg(feature = "index")]
            views_weak: Arc::downgrade(&self.views),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Inner {
    pub(crate) store: kevy_store::Store,
    #[cfg(feature = "persist")]
    pub(crate) aof: Option<Aof>,
    /// Pub/sub bus. Only shard 0's is ever used (pub/sub is process-wide);
    /// other shards carry an idle one (cheap).
    pub(crate) bus: PubsubBus,
    /// Shared replication source if this store is an embed-as-writer.
    /// Every shard holds a clone of the same `Arc<Mutex<...>>` so
    /// `commit_write` can push mutations without reaching back up
    /// through the `DropGuard`.
    #[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
    pub(crate) writer_source:
        Option<std::sync::Arc<Mutex<kevy_replicate::source::ReplicationSource>>>,
    /// CDC feed (one stream per store); every shard holds a clone
    /// so `commit_write` pushes effects inline. `None` = feed off.
    #[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
    pub(crate) feed: Option<std::sync::Arc<Mutex<kevy_replicate::feed::FeedSource>>>,
    /// Blocking-pop wake channel clone (see `Store::blocker`).
    pub(crate) blocker: Option<Arc<crate::ops_blocking::Blocker>>,
    /// This shard's index segments + the store-level registry
    /// handle (for the commit_write hook).
    #[cfg(feature = "index")]
    pub(crate) idx_segs: crate::ops_index::ShardSegs,
    #[cfg(feature = "index")]
    pub(crate) idx_reg: Option<Arc<crate::ops_index::IndexReg>>,
    /// This shard's view states + registry handle.
    #[cfg(feature = "index")]
    pub(crate) view_segs: crate::ops_view::ShardViews,
    #[cfg(feature = "index")]
    pub(crate) view_reg: Option<Arc<crate::ops_view::ViewReg>>,
    /// The catalog registries and where the catalog stands as recorded
    /// state (the replica runner and the snapshot writers reach it here).
    #[cfg(feature = "index")]
    pub(crate) catalog: Option<Arc<crate::catalog_record::CatalogRegs>>,
    /// The second and stamp-prefix epoch the last clock record on the AOF
    /// (0) and on the replication stream and feed (1) carried.
    #[cfg(any(feature = "persist", all(feature = "replicate", not(target_arch = "wasm32"))))]
    pub(crate) clock_marks: [(u32, u32); 2],
}

impl Inner {
    pub(crate) fn new(
        store: kevy_store::Store,
        #[cfg(feature = "persist")] aof: Option<Aof>,
    ) -> Self {
        Inner {
            store,
            #[cfg(feature = "persist")]
            aof,
            bus: PubsubBus::new(),
            #[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
            writer_source: None,
            #[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
            feed: None,
            blocker: None,
            #[cfg(feature = "index")]
            idx_segs: crate::ops_index::ShardSegs::default(),
            #[cfg(feature = "index")]
            idx_reg: None,
            #[cfg(feature = "index")]
            view_segs: crate::ops_view::ShardViews::default(),
            #[cfg(feature = "index")]
            view_reg: None,
            #[cfg(feature = "index")]
            catalog: None,
            #[cfg(any(
                feature = "persist",
                all(feature = "replicate", not(target_arch = "wasm32"))
            ))]
            clock_marks: [(0, 0); 2],
        }
    }
}

/// Owns the reaper-thread handle + the shards for the final AOF flush. Lives
/// in an `Arc<DropGuard>` shared across every `Store` clone; the drop logic
/// fires only when the last clone goes away.
#[derive(Debug)]
pub(crate) struct DropGuard {
    /// Set by [`Store::shutdown`]: every later write fails with
    /// `KevyError::Closed`. Shared across clones (it lives here so ANY
    /// clone's shutdown gates ALL clones' writes).
    pub(crate) shutdown: AtomicBool,
    /// The boot replay verdict. Owned by the guard (engine lifetime),
    /// so `WeakStore::upgrade` can rebuild a full `Store` — with the
    /// original boot's report — even after every full handle dropped
    /// while a subscription kept the engine alive.
    pub(crate) open_report: Arc<crate::metric::OpenReport>,
    /// The catalog registries — owned by the guard (engine lifetime) for
    /// the same reason as `open_report`: a `WeakStore::upgrade` after
    /// every full handle dropped must still see the declared tables.
    #[cfg(feature = "index")]
    pub(crate) catalog: Arc<crate::catalog_record::CatalogRegs>,
    pub(crate) reaper_stop: Option<Arc<AtomicBool>>,
    pub(crate) reaper_join: Mutex<Option<JoinHandle<()>>>,
    // Read by the persist flush; without it the strong ref still
    // pins the shards until the LAST clone (incl. subscriptions) drops.
    #[cfg_attr(not(feature = "persist"), allow(dead_code))]
    pub(crate) shards_for_flush: Shards,
    /// Replica runner thread + reconnect machinery, present iff this
    /// store was opened with `Config::replica_upstream = Some(...)`.
    /// Joined here so the runner stops cleanly when the last `Store`
    /// clone goes away.
    #[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
    pub(crate) replica_runner: Option<crate::replica_runner::ReplicaRunner>,
    /// Feed close-marker inputs — the feed handle + data dir,
    /// present iff feed enabled AND persistent. Written after the AOF
    /// flush so the marker's cursor describes durable state.
    #[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
    pub(crate) feed_close:
        Option<(std::sync::Arc<Mutex<kevy_replicate::feed::FeedSource>>, std::path::PathBuf)>,
    /// Replica-source listener + accepted connection threads, present
    /// iff this store is an embed-as-writer
    /// (`Config::embed_writer_listen_addr = Some(...)`). Joined on
    /// last-clone drop.
    #[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
    pub(crate) replica_source: Option<crate::replica_source::ReplicaSource>,
    /// Exclusive claim on the persist dir (`with_persist`) — one engine
    /// per directory; a second `Store::open` on the same dir errors
    /// instead of interleaving appends into this engine's AOF. Held for
    /// the engine lifetime; released here when the last clone drops
    /// (the drop body's final AOF flush runs before fields drop).
    #[cfg(feature = "persist")]
    pub(crate) _dir_lock: Option<kevy_persist::DirLock>,
}

impl Drop for DropGuard {
    fn drop(&mut self) {
        // Stop the replica runner FIRST so no more frames arrive while
        // we're shutting down + flushing the AOF (frames would race
        // with the shutdown path).
        #[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
        if let Some(r) = &self.replica_runner {
            r.shutdown();
        }
        // Stop the writer-source accept + connection threads next, so
        // no new replica picks up bytes mid-flush.
        #[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
        if let Some(rs) = &self.replica_source {
            rs.shutdown();
        }
        // Stop + join the reaper, then flush every shard's AOF so EverySec
        // users don't lose the last sub-second of writes.
        if let Some(stop) = &self.reaper_stop {
            stop.store(true, Ordering::Relaxed);
        }
        if let Some(j) =
            self.reaper_join.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
        {
            j.thread().unpark();
            let _ = j.join();
        }
        #[cfg(feature = "persist")]
        for shard in self.shards_for_flush.iter() {
            let mut g = lock_write(shard);
            if let Some(aof) = &mut g.aof {
                // Unconditional: `maybe_sync` is a no-op inside the EverySec
                // window, which let the fsynced close marker below claim
                // durability the AOF tail didn't have yet — a power loss in
                // that gap resumed the cursor over a rolled-back store, the
                // one phantom the generation fence cannot detect. Same
                // discipline as the server's shutdown_drain.
                let _ = aof.sync_now();
            }
        }
        // With the AOF durable, record the feed continuity
        // marker — the cursor now exactly describes on-disk state.
        #[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
        if let Some((feed, dir)) = &self.feed_close {
            Store::feed_write_close_marker(feed, dir);
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.free_entries_off_thread();
    }
}

impl DropGuard {
    /// Freeing the entries is most of the cost of closing a large store,
    /// and nothing after the close depends on it, so a thread does it. The
    /// parts that hold files (the AOF, the tier log) stay behind and close
    /// here, before the directory lock is released. If the thread cannot
    /// start, the closure holding the entries drops here instead.
    #[cfg(not(target_arch = "wasm32"))]
    fn free_entries_off_thread(&self) {
        let entries: Vec<kevy_store::DetachedEntries> =
            self.shards_for_flush.iter().map(|s| lock_write(s).store.detach_entries()).collect();
        let _ = std::thread::Builder::new()
            .name(String::from("kevy-embedded-free"))
            .spawn(move || drop(entries));
    }
}
