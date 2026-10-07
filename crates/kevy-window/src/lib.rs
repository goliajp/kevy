//! The sliding-window runtime for scalar indexes — shared by the
//! server and the embedded store (one implementation, so the two
//! faces cannot drift): boundary maintenance, the eviction slide,
//! and the cold half of range/count.
//!
//! Cold segments are derived spill, not truth (the rows stay hot; the
//! index is rebuilt from them on boot) — so a failed slide simply
//! leaves the tree untouched (the batch is read before it is cut),
//! and a restart drops the segment set and re-slides.
//!
//! ```
//! use kevy_index::{IndexValue, Segment, ValType, WindowShape, WindowSpec};
//! # let dir = kevy_tmpdir::TmpDir::new("window-doc");
//! // keep the last 100 units of `ts` hot, evicting in buckets of 50
//! let mut w = kevy_window::WindowRt::new(WindowSpec::new("ts", 100, 50), WindowShape::PlainI64);
//! let mut seg = Segment::new();
//! for ts in [10, 20, 300] {
//!     seg.apply(format!("r:{ts}").as_bytes(), None, Some(IndexValue::I64(ts)));
//! }
//! assert!(w.slide(b"t.ts", &mut seg, dir.path())?);
//!
//! // the two old entries left the tree and are answered from the cold side
//! let (lo, hi) = (IndexValue::I64(0), IndexValue::I64(1_000));
//! assert_eq!(seg.count(&lo, &hi), 1);
//! assert_eq!(w.cold_count(ValType::I64, &lo, &hi)?, 2);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

//! Every public item here is documented and the lint holds it.
// Best-effort removal, on paths where the file is being abandoned.
// A file that will not delete is a stray the next sweep collects,
// and refusing here would abandon the rest of the cleanup.
#![expect(clippy::let_underscore_must_use, reason = "removing what is already meant to be gone")]
#![warn(missing_docs)]
use std::collections::HashMap;
use std::path::Path;

mod cold_read;
mod error;
mod seal;
#[path = "text.rs"]
mod text;

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
#[cfg(test)]
#[path = "tests_cold.rs"]
mod tests_cold;
pub use error::ColdError;
pub use text::{ColdHit, ColdPage, ColdPageQuery, ColdStats, TextColdDir};

const _: () = {
    const fn send_sync<T: Send + Sync>() {}
    send_sync::<WindowRt>();
    send_sync::<TextColdDir>();
    send_sync::<ColdHit>();
    send_sync::<ColdPage>();
    send_sync::<ColdError>();
};

use kevy_index::{
    ColdBloom, ValType, WindowAudit, WindowShape, WindowSpec, decode_seg_key, window_bound,
};

/// One index's window state on one shard.
///
/// ```
/// # use kevy_index::{IndexValue, Segment, ValType, WindowShape, WindowSpec};
/// # let dir = kevy_tmpdir::TmpDir::new("window-doc");
/// let mut w = kevy_window::WindowRt::new(WindowSpec::new("ts", 100, 50), WindowShape::PlainI64);
/// let mut seg = Segment::new();
/// for ts in [10, 20, 300] {
///     seg.apply(format!("r:{ts}").as_bytes(), None, Some(IndexValue::I64(ts)));
/// }
/// assert!(w.slide(b"t.ts", &mut seg, dir.path())?);
/// assert_eq!(w.boundary(), 200);
/// let cold = w.cold_hits(ValType::I64, &IndexValue::I64(0), &IndexValue::I64(1_000), None, 10)?;
/// let keys: Vec<&[u8]> = cold.iter().map(|(k, _)| k.as_slice()).collect();
/// assert_eq!(keys, [&b"r:10"[..], b"r:20"]);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug)]
pub struct WindowRt {
    /// The declared window — column, span and bucket — as the catalog
    /// recorded it. Fixed for the life of the index; everything else here
    /// is state that moves under it.
    spec: WindowSpec,
    /// Which tree shape the boundary lives in — a plain i64 index or
    /// a composite the window column leads (see [`WindowShape`]).
    shape: WindowShape,
    /// Current boundary (bucket-aligned): entries with value < w are
    /// cold. `i64::MIN` = nothing evicted yet.
    w: i64,
    /// Segment file name counter.
    seq: u64,
    /// Sealed segments with the sequence number each was built under —
    /// the number a tombstone is compared against.
    cold: Vec<(u64, kevy_seg::Seg)>,
    /// Rows that MAY have cold entries — consulted before spending a
    /// tombstone on a write.
    bloom: ColdBloom,
    /// Rows whose cold entries are shadowed, each recorded with the
    /// sequence number the shadow reaches: entries in segments sealed
    /// BEFORE it are hidden, entries sealed after it are not.
    ///
    /// A flat set was wrong and lost rows for it. The set is fed by a
    /// bloom, so a write can tombstone a row that has no cold entry at
    /// all; when that row later slid, the stale shadow hid the live
    /// entry it had just been given, permanently. Recording how far
    /// the shadow reaches costs one `u64` and makes it exact — the
    /// same property `text.rs` states for its own tombstones.
    ///
    /// A row earns one by being rewritten, deleted, or revived after
    /// eviction. Memory-only: replayed writes re-earn them through the
    /// same bloom on the rebuilt state.
    tombs: HashMap<Vec<u8>, u64>,
    /// Ticks that cost exactly one comparison (the idle-convergence
    /// gate counter).
    idle_ticks: u64,
    /// Whether this boot's stale derived segments (a previous run's
    /// spill for this index) were dropped yet. Done lazily on the
    /// first slide: they are unreachable (the boundary restarts at
    /// MIN) and their manifest entries would collide with this run's
    /// file names.
    cleaned: bool,
}

impl WindowRt {
    /// An empty window state: boundary at `i64::MIN` so the first row
    /// admitted sets it, no cold segments, and a fresh bloom. Nothing is
    /// read from disk here — a restart rebuilds by replaying, not by
    /// trusting a persisted boundary.
    ///
    /// ```
    /// use kevy_index::{WindowShape, WindowSpec};
    /// let w = kevy_window::WindowRt::new(WindowSpec::new("ts", 100, 50), WindowShape::PlainI64);
    /// assert_eq!(w.boundary(), i64::MIN);
    /// assert!(!w.has_cold());
    /// ```
    pub fn new(spec: WindowSpec, shape: WindowShape) -> Self {
        Self {
            spec,
            shape,
            w: i64::MIN,
            seq: 0,
            cold: Vec::new(),
            bloom: ColdBloom::new(4096),
            tombs: HashMap::new(),
            idle_ticks: 0,
            cleaned: false,
        }
    }

    /// The declared window — column, span and bucket — as the catalog
    /// recorded it. Fixed for the life of this state: a changed
    /// declaration is a new `WindowRt`.
    ///
    /// ```
    /// use kevy_index::{WindowShape, WindowSpec};
    /// let w = kevy_window::WindowRt::new(WindowSpec::new("ts", 100, 10), WindowShape::PlainI64);
    /// assert_eq!(w.spec().span, 100);
    /// ```
    pub fn spec(&self) -> &WindowSpec {
        &self.spec
    }

    /// Which tree shape the boundary lives in — a plain i64 index or a
    /// composite the window column leads.
    ///
    /// ```
    /// use kevy_index::{WindowShape, WindowSpec};
    /// let w = kevy_window::WindowRt::new(WindowSpec::new("ts", 100, 10), WindowShape::PlainI64);
    /// assert_eq!(w.shape(), WindowShape::PlainI64);
    /// ```
    pub fn shape(&self) -> WindowShape {
        self.shape
    }

    /// Slide ticks that cost exactly one comparison because nothing had
    /// moved past the boundary — the counter the idle-convergence gate
    /// reads.
    ///
    /// ```
    /// use kevy_index::{WindowShape, WindowSpec};
    /// let w = kevy_window::WindowRt::new(WindowSpec::new("ts", 100, 10), WindowShape::PlainI64);
    /// assert_eq!(w.idle_ticks(), 0);
    /// ```
    pub fn idle_ticks(&self) -> u64 {
        self.idle_ticks
    }

    /// Whether any rows have been frozen out of the live tree. A query
    /// that answers `false` here can skip the cold merge entirely, which
    /// is the common case and the reason this is a field check rather
    /// than a directory scan.
    ///
    /// ```
    /// # use kevy_index::{IndexValue, Segment, WindowShape, WindowSpec};
    /// # let dir = kevy_tmpdir::TmpDir::new("window-doc");
    /// let mut w = kevy_window::WindowRt::new(WindowSpec::new("ts", 100, 50), WindowShape::PlainI64);
    /// let mut seg = Segment::new();
    /// seg.apply(b"r:10", None, Some(IndexValue::I64(10)));
    /// assert!(!w.slide(b"t.ts", &mut seg, dir.path())?); // nothing is out of the window yet
    /// assert!(!w.has_cold());
    ///
    /// seg.apply(b"r:300", None, Some(IndexValue::I64(300)));
    /// assert!(w.slide(b"t.ts", &mut seg, dir.path())?);
    /// assert!(w.has_cold());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn has_cold(&self) -> bool {
        !self.cold.is_empty()
    }

    /// The current eviction boundary: entries with window value below
    /// this are cold. `i64::MIN` = nothing has evicted yet. Read by
    /// the window-narrowing observation (a query's `lower - boundary`
    /// margin), never interpreted beyond ordering.
    ///
    /// ```
    /// # use kevy_index::{IndexValue, Segment, ValType, WindowShape, WindowSpec};
    /// # let dir = kevy_tmpdir::TmpDir::new("window-doc");
    /// let mut w = kevy_window::WindowRt::new(WindowSpec::new("ts", 100, 50), WindowShape::PlainI64);
    /// let mut seg = Segment::new();
    /// for ts in [10, 20, 300] {
    ///     seg.apply(format!("r:{ts}").as_bytes(), None, Some(IndexValue::I64(ts)));
    /// }
    /// assert!(w.slide(b"t.ts", &mut seg, dir.path())?);
    /// // max 300, minus the span of 100, floored to the bucket of 50
    /// assert_eq!(w.boundary(), 200);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn boundary(&self) -> i64 {
        self.w
    }

    /// Is this row's entry in the segment sealed as `seq` shadowed?
    /// A shadow reaches only backwards: it was recorded to hide what
    /// existed when the row changed, and cannot hide what the row was
    /// given afterwards.
    fn shadowed(&self, row: &[u8], seq: u64) -> bool {
        self.tombs.get(row).is_some_and(|&reach| seq < reach)
    }

    /// The write path saw `row_key` change: shadow whatever cold entry
    /// it may have RIGHT NOW. A bloom false positive spends one stray
    /// map entry that shadows nothing, which is the point: the reach
    /// is the current sequence, and anything this row is given later
    /// is sealed above it.
    ///
    /// ```
    /// # use kevy_index::{IndexValue, Segment, ValType, WindowShape, WindowSpec};
    /// # let dir = kevy_tmpdir::TmpDir::new("window-doc");
    /// let mut w = kevy_window::WindowRt::new(WindowSpec::new("ts", 100, 50), WindowShape::PlainI64);
    /// let mut seg = Segment::new();
    /// for ts in [10, 20, 300] {
    ///     seg.apply(format!("r:{ts}").as_bytes(), None, Some(IndexValue::I64(ts)));
    /// }
    /// assert!(w.slide(b"t.ts", &mut seg, dir.path())?);
    /// let all = (IndexValue::I64(0), IndexValue::I64(1_000));
    /// assert_eq!(w.cold_count(ValType::I64, &all.0, &all.1)?, 2);
    ///
    /// // r:10 is rewritten: its cold entry is stale and drops out of cold reads
    /// w.on_row_write(b"r:10");
    /// assert_eq!(w.cold_count(ValType::I64, &all.0, &all.1)?, 1);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn on_row_write(&mut self, row_key: &[u8]) {
        if self.bloom.contains(row_key) {
            self.tombs.insert(row_key.to_vec(), self.seq);
        }
    }

    /// What an audit needs from the cold side: the boundary, the tree
    /// shape, and how many entries are actually down there. `None`
    /// until something has slid, and also when a cold segment cannot be
    /// read: the audit then has no cold side to reconcile, so every row
    /// below the boundary reports as missing — the damage shows, it does
    /// not pass as healthy.
    ///
    /// The count is over each segment's OWN extent rather than a value
    /// range, because the caller wants "everything cold" and building
    /// an unbounded upper bound differs per tree shape — a segment
    /// already knows its own first and last key.
    ///
    /// ```
    /// # use kevy_index::{IndexValue, Segment, ValType, WindowShape, WindowSpec};
    /// # let dir = kevy_tmpdir::TmpDir::new("window-doc");
    /// let mut w = kevy_window::WindowRt::new(WindowSpec::new("ts", 100, 50), WindowShape::PlainI64);
    /// let mut seg = Segment::new();
    /// for ts in [10, 20, 300] {
    ///     seg.apply(format!("r:{ts}").as_bytes(), None, Some(IndexValue::I64(ts)));
    /// }
    /// assert!(w.slide(b"t.ts", &mut seg, dir.path())?);
    /// let a = w.audit(ValType::I64).expect("something has slid");
    /// assert_eq!((a.boundary, a.shape, a.cold_live), (200, WindowShape::PlainI64, 2));
    ///
    /// let fresh = kevy_window::WindowRt::new(WindowSpec::new("ts", 100, 50), WindowShape::PlainI64);
    /// assert!(fresh.audit(ValType::I64).is_none());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn audit(&self, ty: ValType) -> Option<WindowAudit> {
        if self.w == i64::MIN {
            return None;
        }
        let mut cold_live = 0u64;
        for (seq, seg) in &self.cold {
            let (lo, hi) = (seg.meta().min_key.clone(), seg.meta().max_key.clone());
            if self.tombs.is_empty() {
                cold_live += seg.count_range(&lo, &hi).ok()?;
                continue;
            }
            // Tombstones are bloom-gated, so a stray one can name a row
            // with no cold entry at all. Counting records minus tombs
            // would under-report and the audit would invent a hole, so
            // the live entries are counted directly.
            for r in seg.range(&lo, &hi) {
                let (k, _) = r.ok()?;
                let (_, row) = decode_seg_key(ty, &k)?;
                if !self.shadowed(&row, *seq) {
                    cold_live += 1;
                }
            }
        }
        Some(WindowAudit::new(self.w, self.shape, cold_live))
    }

    /// The row keys that would evict if the boundary advanced now —
    /// the row-eviction half reads this BEFORE [`Self::slide`] cuts
    /// the index, so a failed row eviction leaves both layers hot and
    /// the next tick retries the whole batch. No state changes.
    ///
    /// ```
    /// use kevy_index::{IndexValue, Segment, WindowShape, WindowSpec};
    /// let w = kevy_window::WindowRt::new(WindowSpec::new("ts", 100, 50), WindowShape::PlainI64);
    /// let mut seg = Segment::new();
    /// for ts in [10, 20, 300] {
    ///     seg.apply(format!("r:{ts}").as_bytes(), None, Some(IndexValue::I64(ts)));
    /// }
    /// assert_eq!(w.pending_rows(&seg), Some(vec![b"r:10".to_vec(), b"r:20".to_vec()]));
    ///
    /// seg.remove(b"r:300", &IndexValue::I64(300)); // now everything is inside the window
    /// assert_eq!(w.pending_rows(&seg), None);
    /// ```
    pub fn pending_rows(&self, seg: &kevy_index::Segment) -> Option<Vec<Vec<u8>>> {
        let max = seg.max_value()?.window_value(self.shape)?;
        let target = bucket_floor(max.saturating_sub(self.spec.span), self.spec.bucket);
        if target <= self.w {
            return None;
        }
        let bound = window_bound(target, self.shape);
        let mut below = seg.scan_below(&bound);
        let mut rows: Vec<Vec<u8>> = Vec::new();
        while let Some((_, k)) = below.next_entry() {
            rows.push(k.to_vec());
        }
        (!rows.is_empty()).then_some(rows)
    }

    /// Advance the boundary and evict the out-of-window tree prefix
    /// into a segment. One comparison when there is nothing to do.
    /// Build-then-cut: an I/O failure leaves the tree untouched and
    /// the boundary unmoved — the next tick retries.
    ///
    /// ```
    /// use kevy_index::{IndexValue, Segment, WindowShape, WindowSpec};
    /// # let dir = kevy_tmpdir::TmpDir::new("window-doc");
    /// let mut w = kevy_window::WindowRt::new(WindowSpec::new("ts", 100, 50), WindowShape::PlainI64);
    /// let mut seg = Segment::new();
    /// for ts in [10, 20, 300] {
    ///     seg.apply(format!("r:{ts}").as_bytes(), None, Some(IndexValue::I64(ts)));
    /// }
    /// assert!(w.slide(b"t.ts", &mut seg, dir.path())?);
    /// assert_eq!(seg.stats().entries, 1); // only r:300 stays in the tree
    ///
    /// // a second tick with nothing new is one comparison and moves nothing
    /// assert!(!w.slide(b"t.ts", &mut seg, dir.path())?);
    /// assert_eq!(w.idle_ticks(), 1);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`ColdError::Io`] when the segment directory cannot be created,
    /// [`ColdError::Seg`] when removing stale segments, writing the new
    /// segment or recording it in the manifest fails, and
    /// [`ColdError::Reopen`] when the segment just written does not reopen.
    pub fn slide(
        &mut self,
        index_name: &[u8],
        seg: &mut kevy_index::Segment,
        segs_dir: &Path,
    ) -> Result<bool, ColdError> {
        let Some(max) = seg.max_value().and_then(|v| v.window_value(self.shape)) else {
            self.idle_ticks += 1;
            return Ok(false);
        };
        let target = bucket_floor(max.saturating_sub(self.spec.span), self.spec.bucket);
        if target <= self.w {
            self.idle_ticks += 1;
            return Ok(false);
        }
        let bound = window_bound(target, self.shape);
        if seg.scan_below(&bound).next_entry().is_none() {
            self.w = target;
            return Ok(false);
        }
        if !self.cleaned {
            seal::clean_stale_derived(index_name, segs_dir)?;
            self.cleaned = true;
        }
        let file = self.build_segment(index_name, seg, &bound, segs_dir)?;
        let batch = seg.split_off_below(&bound);
        for (_, k) in &batch {
            self.bloom.insert(k);
        }
        // `seq` was consumed by `build_segment`, so this file's own
        // number is one below the counter it left behind.
        self.cold.push((
            self.seq - 1,
            kevy_seg::Seg::open(segs_dir.join(&file))
                .map_err(|source| ColdError::Reopen { file: file.clone(), source })?,
        ));
        self.probe(index_name, batch.len());
        self.w = target;
        Ok(true)
    }
}

/// The window boundary advances in whole buckets (floor).
fn bucket_floor(v: i64, bucket: i64) -> i64 {
    v - v.rem_euclid(bucket)
}
