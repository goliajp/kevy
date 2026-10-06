//! Point-in-time snapshot views — the freeze half of COW serialization.
//!
//! [`Store::collect_snapshot`] walks the keyspace once and shallow-clones
//! every live entry: keys and string values copy their bytes (up to 23 B inline
//! = a 24 B memcpy), collection values bump an `Arc` refcount. The pause is
//! O(n) at nanoseconds per entry — independent of collection sizes and of
//! disk speed. The returned [`SnapshotView`] is `Send`: hand it to a
//! background thread and serialize at leisure while the store keeps
//! mutating (writes copy-on-write via `Arc::make_mut`, deletions just drop
//! one strong ref — the view's data stays alive until it is dropped).
//!
//! Entries keep their deadlines as Unix milliseconds ([`SnapshotView::each_at`]);
//! [`SnapshotView::each`] turns them into the milliseconds that were left at
//! collect time. Either way the view is a consistent instant: an entry that
//! expires *after* the collect still appears.

#[cfg(not(feature = "std"))]
use crate::nostd_prelude::*;
use crate::value::Value;
use crate::{SmallBytes, Store, now_ns};

/// A frozen, `Send` view of one store's live entries at a single instant.
///
/// ```
/// use kevy_store::{SetCondition, Store};
/// let mut s = Store::new();
/// s.set(b"k", b"before".to_vec(), None, SetCondition::Always);
/// let view = s.collect_snapshot();
/// // later writes do not reach the frozen view
/// s.set(b"k", b"after".to_vec(), None, SetCondition::Always);
/// s.set(b"new", b"1".to_vec(), None, SetCondition::Always);
/// assert_eq!(view.len(), 1);
/// let mut seen = Vec::new();
/// view.each(|k, v, _| seen.push((k.to_vec(), v.type_name())));
/// assert_eq!(seen, [(b"k".to_vec(), "string")]);
/// ```
#[derive(Debug)]
pub struct SnapshotView {
    /// Each entry with its deadline in Unix ms.
    entries: Vec<(SmallBytes, Value, Option<u64>)>,
    /// The wall clock, in Unix ms, when the view was taken: what
    /// [`Self::each`]'s remaining milliseconds count from.
    taken_ms: u64,
    /// Hash field TTLs frozen with the view.
    hfttl: Vec<(SmallBytes, SmallBytes, u64)>,
    /// Row write stamps frozen with the view (only keys that have one).
    stamps: Vec<(SmallBytes, u32)>,
    /// Tiering view pinning: every vlog file that existed at
    /// collect time. A cold stub cloned into the view can only
    /// reference these, and a pinned file survives compaction until the
    /// last Arc drops — so the view's offsets stay valid for its whole
    /// life, however long the serializer thread takes.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pins: Vec<std::sync::Arc<kevy_vlog::VlogFile>>,
    /// Row-segment pins — the seg-backed stubs' serializer-thread
    /// read path, same doctrine as the vlog pins.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    seg_pins: Vec<(u32, std::sync::Arc<kevy_seg::Seg>)>,
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    seg_files: Vec<(u32, String)>,
}

// Compile-time guarantee that a view can cross to a serializer thread.
const _: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<SnapshotView>();
};

impl SnapshotView {
    /// Visit every entry as `(key, &value, ttl_ms)`, the milliseconds that
    /// were left when the view was taken — the same shape as
    /// [`Store::snapshot_each`], so serializers take either source.
    pub fn each<F: FnMut(&[u8], &Value, Option<u64>)>(&self, mut f: F) {
        for (k, v, at) in &self.entries {
            f(k.as_slice(), v, at.map(|at| at.saturating_sub(self.taken_ms)));
        }
    }

    /// Visit every entry as `(key, &value, deadline)`, the deadline in Unix
    /// ms — the same shape as [`Store::snapshot_each_at`].
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// s.set(b"k", b"v".to_vec(), None, kevy_store::SetCondition::Always);
    /// s.expire_at_unix_ms(b"k", 99_999_999_999_999);
    /// let mut seen = Vec::new();
    /// s.collect_snapshot().each_at(|_, _, at| seen.push(at));
    /// assert_eq!(seen, [Some(99_999_999_999_999)]);
    /// ```
    pub fn each_at<F: FnMut(&[u8], &Value, Option<u64>)>(&self, mut f: F) {
        for (k, v, at) in &self.entries {
            f(k.as_slice(), v, *at);
        }
    }

    /// Visit the frozen row write stamps.
    pub fn each_row_stamp<F: FnMut(&[u8], u32)>(&self, mut f: F) {
        for (k, secs) in &self.stamps {
            f(k.as_slice(), *secs);
        }
    }

    /// Visit the frozen hash field TTLs.
    pub fn each_hash_ttl<F: FnMut(&[u8], &[u8], u64)>(&self, mut f: F) {
        for (k, field, d) in &self.hfttl {
            f(k.as_slice(), field.as_slice(), *d);
        }
    }

    /// Number of entries frozen in the view.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the view holds zero entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Decode a cold stub's record against the view's pinned vlog files
    /// into a fresh hot [`Value`] — the serializer-thread read path:
    /// no store access, no promotion, memory bound = this one value.
    /// `None` when `v` is hot. A stub naming an unpinned file, a failed
    /// read, or a bad decode is a process bug (the vlog is per-boot and
    /// this process pinned every file at collect time) — surfaced
    /// loudly, never healed silently.
    ///
    /// # Panics
    ///
    /// If the stub's record cannot be read from the pinned files or does
    /// not decode.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub fn materialize_cold(&self, key: &[u8], v: &Value) -> Option<Value> {
        let Value::Cold(c) = v else { return None };
        if c.is_seg() {
            let payload = self
                .seg_pins
                .iter()
                .find(|(q, _)| *q == c.seg_ix())
                .expect("segrows: view stub references a segment pinned at collect time")
                .1
                .get(key)
                .expect("segrows: pinned segment read failed — refused, not healed")
                .expect("segrows: stub points at a record the segment does not hold");
            return Some(
                crate::tier_codec::decode(c.type_tag, payload, &[])
                    .expect("segrows: cold row decode failed — process bug"),
            );
        }
        let file = self
            .pins
            .iter()
            .find(|f| f.id() == c.file_id)
            .expect("tier: view stub references a file pinned at collect time");
        let (_key, payload) = file
            .read(c.vref())
            .expect("tier: pinned vlog read failed — per-boot spill file, this is a process bug");
        Some(
            crate::tier_codec::decode(c.type_tag, payload, &[])
                .expect("tier: cold record decode failed — process bug"),
        )
    }

    /// No tier backend on this target — `Value::Cold` cannot exist.
    #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
    pub fn materialize_cold(&self, _key: &[u8], _v: &Value) -> Option<Value> {
        None
    }

    /// The frozen row segments' `(seq, file)` identities.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub fn row_seg_files(&self) -> Vec<(u32, String)> {
        self.seg_files.clone()
    }
    /// The frozen row segments' `(seq, file)` identities — always empty
    /// off std, where there are no segment files to name. The std twin
    /// above is the one that answers.
    #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
    pub fn row_seg_files(&self) -> Vec<(u32, String)> {
        Vec::new()
    }
}

impl Store {
    /// Freeze a point-in-time [`SnapshotView`] of every live entry.
    ///
    /// O(n) shallow: per entry one key clone + one [`Value`] clone (string
    /// bytes copied, collections refcount-bumped) + the deadline resolved to
    /// Unix millis. Expired-but-unreaped entries are skipped, matching
    /// [`Store::snapshot_each`].
    pub fn collect_snapshot(&self) -> SnapshotView {
        let (now, wall) = (now_ns(), crate::stream::now_unix_ns());
        let mut entries = Vec::with_capacity(self.map.len());
        for (k, e) in self.map.iter() {
            if e.is_expired_at(now) {
                continue;
            }
            let at = e.expire_at_ns.map(|d| crate::clock::deadline_unix_ms(d, now, wall));
            entries.push((k.clone(), e.value.clone(), at));
        }
        let mut hfttl = Vec::new();
        self.hash_ttl_each(|k, f, d| {
            hfttl.push((crate::SmallBytes::from_slice(k), crate::SmallBytes::from_slice(f), d));
        });
        let mut stamps = Vec::new();
        self.for_each_row_stamp(|k, secs| stamps.push((crate::SmallBytes::from_slice(k), secs)));
        SnapshotView {
            entries,
            stamps,
            // rounded as the deadlines are, so the milliseconds left never
            // come out more than the key had
            taken_ms: (wall + 500_000) / 1_000_000,
            hfttl,
            // View pinning: capture ALL current vlog file pins with
            // the view — the frozen stubs above can only reference
            // files that exist at this instant.
            #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
            pins: self.tier_pins(),
            #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
            seg_pins: self.segrow_pins(),
            #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
            seg_files: self.row_seg_files(),
        }
    }
}
