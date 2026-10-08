//! Public point-in-time snapshot view.
//!
//! [`Store::snapshot`] freezes a consistent COW view of the WHOLE
//! keyspace: all shard write locks are taken in shard order (the same
//! deterministic-order discipline as `atomic_all_shards`, so the two
//! can't deadlock against each other), every shard's O(n)-shallow
//! view is collected inside that single window, then the locks drop.
//! Writers block only for the collection, not for the
//! caller's subsequent iteration.
//!
//! The primary consumer: rebuilding derived state after a
//! `FeedError::Resync` — freeze a view, note `changes_tail()`, scan
//! your prefix from the view, resume the feed from the noted cursor.

use kevy_store::SnapshotView;

use crate::store::{Store, lock_write};

/// A frozen, consistent point-in-time view of the whole store.
///
/// ```
/// let s = kevy_embedded::Store::open(kevy_embedded::Config::default())?;
/// s.set(b"u:1", b"a")?;
/// let frozen = s.snapshot();
/// s.set(b"u:2", b"b")?; // lands after the freeze
/// assert_eq!(frozen.keys_prefix(b"u:").len(), 1);
/// assert_eq!(s.snapshot().keys_prefix(b"u:").len(), 2);
/// # Ok::<(), kevy_embedded::KevyError>(())
/// ```
#[derive(Debug)]
pub struct Snapshot {
    views: Vec<SnapshotView>,
}

/// One entry from [`Snapshot::each_prefix`] / [`Snapshot::keys_prefix`].
///
/// ```
/// let s = kevy_embedded::Store::open(kevy_embedded::Config::default())?;
/// s.set(b"u:1", b"a")?;
/// let entries = s.snapshot().keys_prefix(b"u:");
/// assert_eq!((entries[0].key.as_slice(), entries[0].ttl_ms), (&b"u:1"[..], None));
/// # Ok::<(), kevy_embedded::KevyError>(())
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct SnapshotEntry {
    /// The key.
    ///
    /// ```
    /// let s = kevy_embedded::Store::open(kevy_embedded::Config::default())?;
    /// s.set(b"u:1", b"a")?;
    /// s.set(b"other", b"b")?;
    /// let keys: Vec<Vec<u8>> = s.snapshot().keys_prefix(b"u:").into_iter().map(|e| e.key).collect();
    /// assert_eq!(keys, [b"u:1".to_vec()]);
    /// # Ok::<(), kevy_embedded::KevyError>(())
    /// ```
    pub key: Vec<u8>,
    /// Remaining TTL in ms at freeze time (`None` = no expiry).
    ///
    /// ```
    /// let s = kevy_embedded::Store::open(kevy_embedded::Config::default())?;
    /// s.set_with_ttl(b"u:1", b"a", std::time::Duration::from_secs(60))?;
    /// let ttl = s.snapshot().keys_prefix(b"u:")[0].ttl_ms;
    /// assert!(ttl.is_some_and(|ms| ms > 50_000 && ms <= 60_000));
    /// # Ok::<(), kevy_embedded::KevyError>(())
    /// ```
    pub ttl_ms: Option<u64>,
}

impl Snapshot {
    /// Visit every entry under `prefix` as `(key, value, ttl_ms)` —
    /// the [`kevy_store::Value`] borrow, for callers that want the typed
    /// payload without copies. A value that was on disk at freeze time is
    /// read back for the visit, so a callback always sees the value itself.
    ///
    /// ```
    /// use kevy_embedded::{Config, Store};
    /// # let dir = kevy_tmpdir::TmpDir::new("each-prefix-cold-doc");
    /// let s = Store::open(Config::default().with_persist(dir.path()).with_tier_budget(1 << 20))?;
    /// s.set(b"u:1", &[b'x'; 4096])?;
    /// assert!(s.debug_force_demote(b"u:1"));
    /// let mut seen = Vec::new();
    /// s.snapshot().each_prefix(b"u:", |_, v, _| seen.push(matches!(v, kevy_store::Value::Cold(_))));
    /// assert_eq!(seen, [false]);
    /// # Ok::<(), kevy_embedded::KevyError>(())
    /// ```
    ///
    /// # Panics
    ///
    /// If a value on disk cannot be read back;
    /// [`Self::try_each_prefix`] reports that as an error instead.
    pub fn each_prefix<F: FnMut(&[u8], &kevy_store::Value, Option<u64>)>(
        &self,
        prefix: &[u8],
        f: F,
    ) {
        self.try_each_prefix(prefix, f).expect("a cold value could not be read back");
    }

    /// [`Self::each_prefix`], reporting a value on disk it cannot read
    /// back: every value it can read is visited, the rest are skipped.
    ///
    /// # Errors
    ///
    /// `StoreError::ColdUnreadable` when a value on disk could not be
    /// read back; the callback did not see it.
    pub fn try_each_prefix<F: FnMut(&[u8], &kevy_store::Value, Option<u64>)>(
        &self,
        prefix: &[u8],
        mut f: F,
    ) -> crate::KevyResult<()> {
        let mut failed = None;
        self.each_prefix_read(prefix, |k, v, ttl| match v {
            Ok(v) => f(k, v, ttl),
            Err(e) => {
                failed.get_or_insert(e);
            }
        });
        failed.map_or(Ok(()), |e| Err(crate::store::store_err(e)))
    }

    /// Every entry under `prefix`, a value on disk read back, or the error
    /// that stopped it.
    pub(crate) fn each_prefix_read(
        &self,
        prefix: &[u8],
        mut f: impl FnMut(&[u8], Result<&kevy_store::Value, kevy_store::StoreError>, Option<u64>),
    ) {
        for view in &self.views {
            view.each(|k, v, ttl| {
                if !k.starts_with(prefix) {
                    return;
                }
                match view.try_materialize_cold(k, v) {
                    Ok(Some(back)) => f(k, Ok(&back), ttl),
                    Ok(None) => f(k, Ok(v), ttl),
                    Err(e) => f(k, Err(e), ttl),
                }
            });
        }
    }

    /// Every key under `prefix` and its TTL, nothing read back from disk.
    pub(crate) fn each_prefix_keys(&self, prefix: &[u8], mut f: impl FnMut(&[u8], Option<u64>)) {
        for view in &self.views {
            view.each(|k, _, ttl| {
                if k.starts_with(prefix) {
                    f(k, ttl);
                }
            });
        }
    }

    /// Collect the keys (+ TTLs) under `prefix`, unordered across
    /// shards.
    pub fn keys_prefix(&self, prefix: &[u8]) -> Vec<SnapshotEntry> {
        let mut out = Vec::new();
        self.each_prefix_keys(prefix, |k, ttl| {
            out.push(SnapshotEntry { key: k.to_vec(), ttl_ms: ttl });
        });
        out
    }

    /// Total entries in the view.
    pub fn len(&self) -> usize {
        let mut n = 0;
        for view in &self.views {
            view.each(|_, _, _| n += 1);
        }
        n
    }

    /// Whether the view is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Store {
    /// Freeze a consistent point-in-time [`Snapshot`] of the whole
    /// keyspace (see the module doc for the locking discipline).
    pub fn snapshot(&self) -> Snapshot {
        // Deterministic shard order (same as atomic_all_shards) — hold
        // ALL write locks across the collection so no write lands
        // between shard freezes.
        let guards: Vec<_> = self.shards.iter().map(|s| lock_write(s)).collect();
        let views = guards.iter().map(|g| g.store.collect_snapshot()).collect();
        drop(guards);
        Snapshot { views }
    }
}
