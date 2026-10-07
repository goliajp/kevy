//! Embedded secondary-index API (server parity
//! minus FIELDS hydration, which exists to save wire round-trips the
//! embedded caller doesn't have — read fields with `hget` directly).
//!
//! Placement: each shard's `Inner` carries its slice of every index
//! (index-follows-key, same as the server), maintained inside
//! `commit_write` under the shard lock the write already holds — the
//! synchronous-derivation guarantee costs no extra locking. Key
//! extraction from the logged argv is EXACT (a precise multi-key
//! table, not the feed filter's fail-open heuristic): a missed update
//! would be index drift, which derived-by-construction forbids.
//!
//! Backfill: `idx_create` builds synchronously, shard by shard, each
//! under its own write lock (the hook holds the same lock, so there is
//! no race window per shard). No `Building` state embedded — create
//! returns when the index serves.

use crate::{KevyError, KevyResult};
use std::io;
use std::sync::RwLock;

use kevy_index::{
    Catalog, Cursor, IndexKind, IndexSpec, IndexValue, Segment, SegmentStats, ValType,
};

use crate::store::{Store, lock_write};

pub(crate) use crate::ops_index_sync::{each_written_key_pub, on_commit, sync_segs};

/// One page of index hits plus the cursor to resume from.
///
/// ```
/// use kevy_embedded::{Config, IndexKind, IndexPage, IndexValType, IndexValue, Store};
/// let s = Store::open(Config::default())?;
/// s.idx_create(b"by_age", b"u:", b"age", IndexValType::I64, IndexKind::Range)?;
/// for (k, age) in [(&b"u:1"[..], &b"30"[..]), (b"u:2", b"40")] {
///     s.hset(k, &[(b"age", age)])?;
/// }
/// let (lo, hi) = (IndexValue::I64(0), IndexValue::I64(99));
/// let (rows, cursor): IndexPage = s.idx_query(b"by_age", &lo, &hi, None, 1)?;
/// assert_eq!(rows, [(b"u:1".to_vec(), IndexValue::I64(30))]);
/// let (rest, _) = s.idx_query(b"by_age", &lo, &hi, cursor.as_ref(), 10)?; // resume
/// assert_eq!(rest[0].0, b"u:2");
/// # Ok::<(), kevy_embedded::KevyError>(())
/// ```
pub type IndexPage = (Vec<(Vec<u8>, IndexValue)>, Option<Cursor>);

/// One field's highlight: its name and the `(start, end)` match spans.
#[cfg(feature = "text")]
pub type FieldSpans = (Vec<u8>, Vec<(u32, u32)>);
/// A highlighted MATCH hit: key, score, and per-field [`FieldSpans`].
#[cfg(feature = "text")]
pub type HighlightedHit = (Vec<u8>, f64, Vec<FieldSpans>);

// `idx_match_with`, its clause options and the span-mapping helper live
// in a child module; the text-index specifics — declaring a multi-field
// one, and gathering the corpus statistics a global BM25 scores
// against — live in another.
#[cfg(feature = "text")]
#[path = "ops_index_highlight.rs"]
pub(crate) mod highlight;

// The clause-carrying scalar query and the
// [`ValueFilter`] predicate shape it shares with MATCH — independent of
// the `text` feature: a range index filters fine without a tokenizer.
#[path = "ops_index_claused.rs"]
pub(crate) mod claused;

// The optional query clauses both of those take; MATCH's set has its own file.
#[cfg(feature = "text")]
#[path = "ops_index_match_opts.rs"]
pub(crate) mod match_opts;
#[path = "ops_index_opts.rs"]
pub(crate) mod opts;

// The auto-declaration loop's observation face (refusal log + advice).
#[path = "ops_index_advise.rs"]
pub(crate) mod advise;

// The read-only admin surface (stats, enumeration).
#[path = "ops_index_admin.rs"]
mod admin;

#[cfg(feature = "text")]
#[path = "ops_index_text.rs"]
mod text;

// The embedded MATCH's cold seams (windowed tables' frozen buckets).
#[cfg(feature = "text")]
#[path = "ops_index_text_cold.rs"]
pub(crate) mod text_cold;

/// Sort merged `(value, key)` hits, cut to `limit`, and derive the
/// resume cursor. Shared by `Store::idx_query` and the transaction twin
/// on `AtomicAllShards`, which differ only in where the segments come
/// from — the pagination has to agree exactly or a cursor taken inside
/// a transaction would not resume outside one.
pub(crate) fn merge_page(mut all: Vec<(IndexValue, Vec<u8>)>, limit: usize) -> IndexPage {
    all.sort();
    all.truncate(limit);
    let next = if all.len() == limit {
        all.last().map(|(v, k)| Cursor::new(v.clone(), k.clone()))
    } else {
        None
    };
    (all.into_iter().map(|(v, k)| (k, v)).collect(), next)
}

/// A spec from `b`, its refusal reported as the catalog's are.
pub(crate) fn built(b: kevy_index::IndexSpecBuilder) -> KevyResult<IndexSpec> {
    Ok(b.build().map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?)
}

/// Store-level index state: catalog + a version stamp the per-shard
/// segment lists sync against, and each declared path's usage cell
/// (how often each path serves, beside the log of what was refused).
#[derive(Debug, Default)]
pub(crate) struct IndexReg {
    pub(crate) catalog: RwLock<(u64, Catalog)>,
    pub(crate) usage:
        RwLock<std::collections::HashMap<Vec<u8>, std::sync::Arc<kevy_index::UsageCell>>>,
}

/// A shard's window runtime beside its segment — `()` stand-in on
/// wasm, where the cold tier compiles out.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) type WinRef<'a> = Option<&'a kevy_window::WindowRt>;
#[cfg(target_arch = "wasm32")]
pub(crate) type WinRef<'a> = Option<&'a core::convert::Infallible>;

/// Per-shard segment list, kept inside `Inner` (guarded by the shard
/// lock).
#[derive(Debug, Default)]
pub(crate) struct ShardSegs {
    pub(crate) version: u64,
    pub(crate) segs: Vec<(IndexSpec, Segment)>,
    /// Inverted segments for KIND text specs (parallel list —
    /// a spec appears in exactly one of the lists).
    #[cfg(feature = "text")]
    pub(crate) text: Vec<(IndexSpec, kevy_text::TextSegment)>,
    /// HNSW graphs for KIND ann specs.
    #[cfg(feature = "vector")]
    pub(crate) ann: Vec<(IndexSpec, kevy_vector::Hnsw)>,
    /// Aggregate segments for KIND agg specs.
    pub(crate) agg: Vec<(IndexSpec, kevy_index::AggSegment)>,
    /// Sliding-window runtimes, name-keyed — reconciled and slid by
    /// the reaper's window tick; empty under a manual reaper (nothing
    /// slides, everything stays hot, queries need no cold half).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) windows: Vec<(Vec<u8>, kevy_window::WindowRt)>,
    /// A windowed table's text indexes' cold directories, name-keyed —
    /// reconciled and fed by the same window tick (the driver's
    /// eviction batch freezes out of every same-table text index).
    #[cfg(all(feature = "text", not(target_arch = "wasm32")))]
    pub(crate) cold_text: Vec<(Vec<u8>, kevy_window::TextColdDir)>,
    /// `reserved_bytes` generation cache: set by every
    /// segment-mutating chokepoint (`on_commit` applies, list
    /// rebuilds, FLUSH resets) via [`ShardSegs::mark_stats_dirty`];
    /// an idle tick reads the cached sum instead of walking every
    /// segment's stats. Compiled with the tier backend only — on
    /// targets without it (wasm) nothing reads the cache.
    #[cfg(all(feature = "tier", not(target_arch = "wasm32")))]
    pub(crate) stats_dirty: bool,
    #[cfg(all(feature = "tier", not(target_arch = "wasm32")))]
    pub(crate) reserved_cache: u64,
    /// The store record's state between drains.
    pub(crate) drain: crate::ops_index_changes::Drain,
}

impl ShardSegs {
    /// The window runtime for `name`, if that index is a windowed
    /// table's window access path AND a tick has reconciled it (only
    /// the reaper's window tick populates the list, so a manual-reaper
    /// or memory-only store always answers `None` — nothing slid).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn window_of(&self, name: &[u8]) -> Option<&kevy_window::WindowRt> {
        self.windows.iter().find(|(n, _)| n == name).map(|(_, w)| w)
    }

    /// Invalidate the `reserved_bytes` cache — a no-op on targets
    /// without the tier backend, so mutation chokepoints call it
    /// unconditionally.
    #[inline]
    pub(crate) fn mark_stats_dirty(&mut self) {
        #[cfg(all(feature = "tier", not(target_arch = "wasm32")))]
        {
            self.stats_dirty = true;
        }
    }
}

impl Store {
    /// `IDX.CREATE` equivalent. Builds synchronously; errors on
    /// duplicate name / cap / bad spec.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::InvalidInput` for an empty `prefix`;
    /// `KevyError::Unsupported` for a text or vector kind in a build without
    /// that feature;
    /// `KevyError::Io` of kind `InvalidInput` when the declaration is refused
    /// or an index with that name exists or the catalog is full;
    /// `KevyError::InvalidInput` when the index memory floor would exceed the
    /// tiering budget;
    /// `KevyError::Closed` after `Store::shutdown`, `KevyError::ReadOnly` on
    /// a replica, and `KevyError::Io` when recording the catalog change in
    /// the AOF fails.
    pub fn idx_create(
        &self,
        name: &[u8],
        prefix: &[u8],
        field: &[u8],
        ty: ValType,
        kind: IndexKind,
    ) -> KevyResult<()> {
        if prefix.is_empty() {
            return Err(KevyError::InvalidInput("empty prefix".into()));
        }
        #[cfg(not(feature = "text"))]
        if kind == IndexKind::Text {
            return Err(KevyError::Unsupported("text indexes need the `text` feature".into()));
        }
        #[cfg(not(feature = "vector"))]
        if kind == IndexKind::Ann {
            return Err(KevyError::Unsupported("vector indexes need the `vector` feature".into()));
        }
        let spec = built(IndexSpec::builder(name, prefix, kind, ty).with_field(field))?;
        self.catalog_change(|| self.register_spec(spec))
    }

    /// Admit `spec` and build it on every shard; the caller records the
    /// change ([`Self::catalog_change`]).
    pub(crate) fn register_spec(&self, spec: IndexSpec) -> KevyResult<()> {
        // Tiering floor refusal.
        #[cfg(all(feature = "tier", not(target_arch = "wasm32")))]
        crate::ops_index_sync::tier_floor_check(&self.shards)?;
        {
            let mut g =
                self.indexes.catalog.write().unwrap_or_else(std::sync::PoisonError::into_inner);
            let (ver, cat) = &mut *g;
            cat.create(spec).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            *ver += 1;
        }
        self.advise_clear();
        self.usage_rekey();
        // Build every shard's slice now (each under its own lock).
        for shard in self.shards.iter() {
            let mut g = lock_write(shard);
            let inner = &mut *g;
            sync_segs(&self.indexes, &mut inner.idx_segs, &mut inner.store);
        }
        Ok(())
    }

    /// Declare an ANN index (KIND ann, TYPE vector). `params.m`
    /// / `params.ef` of 0 select the defaults (16 / 200).
    ///
    /// # Errors
    ///
    /// Returns `KevyError::InvalidInput` when `params` has a zero dimension,
    /// a distance above 2, or `m` of 1;
    /// `KevyError::Io` of kind `InvalidInput` when the declaration is refused
    /// or an index with that name exists or the catalog is full;
    /// `KevyError::InvalidInput` when the index memory floor would exceed the
    /// tiering budget;
    /// `KevyError::Closed` after `Store::shutdown`, `KevyError::ReadOnly` on
    /// a replica, and `KevyError::Io` when recording the catalog change in
    /// the AOF fails.
    #[cfg(feature = "vector")]
    pub fn idx_create_ann(
        &self,
        name: &[u8],
        prefix: &[u8],
        field: &[u8],
        params: kevy_index::AnnSpec,
    ) -> KevyResult<()> {
        // M = 1 has no level distribution (1/ln 1); 0 means the default
        if params.dim == 0 || params.distance > 2 || params.m == 1 {
            return Err(KevyError::InvalidInput("bad ann parameters".into()));
        }
        let ann = params
            .with_m(if params.m == 0 { 16 } else { params.m })
            .with_ef(if params.ef == 0 { 200 } else { params.ef });
        let spec = IndexSpec::builder(name, prefix, IndexKind::Ann, ValType::Vector)
            .with_field(field)
            .with_ann(ann);
        let spec = built(spec)?;
        self.catalog_change(|| self.register_spec(spec))
    }

    /// `IDX.DROP` equivalent; `false` if absent. Refused on a replica
    /// and after [`Store::shutdown`], like every write.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after `Store::shutdown`, `KevyError::ReadOnly` on
    /// a replica, and `KevyError::Io` when recording the catalog change in
    /// the AOF fails.
    pub fn idx_drop(&self, name: &[u8]) -> KevyResult<bool> {
        self.catalog_change(|| Ok(self.drop_index(name)))
    }

    /// Drop the index named `name` from the catalog; the caller records
    /// the change.
    pub(crate) fn drop_index(&self, name: &[u8]) -> bool {
        let hit = {
            let mut g =
                self.indexes.catalog.write().unwrap_or_else(std::sync::PoisonError::into_inner);
            let (ver, cat) = &mut *g;
            let hit = cat.drop_index(name);
            if hit {
                *ver += 1;
            }
            hit
        };
        if hit {
            self.advise_clear();
            self.usage_rekey();
        }
        hit
    }

    /// `MATCH` — BM25-ranked hits merged across shards, scored against
    /// **global** corpus statistics so a hit's rank does not depend on
    /// which shard it landed on (see docs/text-search.md).
    ///
    /// Two query-time passes: the first sums each shard's `n_docs`,
    /// `total_len` and per-query-token `df` into one [`kevy_text::CorpusStats`]; the
    /// second scores every shard against it. Only the query's tokens'
    /// df is aggregated, not a whole-corpus table — the query narrows it.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::NotFound` when there is no text index `name`,
    /// `KevyError::InvalidInput` for a prefix query against a windowed index
    /// with cold buckets, and `KevyError::Io` when a cold bucket is damaged.
    #[cfg(feature = "text")]
    pub fn idx_match(
        &self,
        name: &[u8],
        query: &[u8],
        limit: usize,
    ) -> KevyResult<Vec<(Vec<u8>, f64)>> {
        Ok(self
            .idx_match_with(name, query, limit, crate::MatchOpts::default())?
            .into_iter()
            .map(|(key, score, _)| (key, score))
            .collect())
    }

    /// Declare an aggregate index (KIND agg — write-time GROUP
    /// BY). `ty` must be numeric.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::InvalidInput` when `ty` is not numeric or
    /// `group_by` is empty;
    /// `KevyError::Io` of kind `InvalidInput` when the declaration is refused
    /// or an index with that name exists or the catalog is full;
    /// `KevyError::InvalidInput` when the index memory floor would exceed the
    /// tiering budget;
    /// `KevyError::Closed` after `Store::shutdown`, `KevyError::ReadOnly` on
    /// a replica, and `KevyError::Io` when recording the catalog change in
    /// the AOF fails.
    pub fn idx_create_agg(
        &self,
        name: &[u8],
        prefix: &[u8],
        field: &[u8],
        ty: ValType,
        group_by: &[u8],
    ) -> KevyResult<()> {
        if !matches!(ty, ValType::I64 | ValType::F64) || group_by.is_empty() {
            return Err(KevyError::InvalidInput("agg requires numeric type + group field".into()));
        }
        let spec = IndexSpec::builder(name, prefix, IndexKind::Agg, ty)
            .with_field(field)
            .with_group_by(group_by);
        let spec = built(spec)?;
        self.catalog_change(|| self.register_spec(spec))
    }

    /// One group's merged stats across shards.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::NotFound` when there is no aggregate index
    /// `name`.
    pub fn idx_group(&self, name: &[u8], group: &[u8]) -> KevyResult<kevy_index::GroupStats> {
        let mut merged = kevy_index::GroupStats::default();
        let mut found = false;
        for shard in self.shards.iter() {
            let mut g = lock_write(shard);
            let inner = &mut *g;
            sync_segs(&self.indexes, &mut inner.idx_segs, &mut inner.store);
            if let Some((_, a)) = inner.idx_segs.agg.iter().find(|(s, _)| s.name() == name) {
                found = true;
                merged.merge(&a.group(group));
            }
        }
        if !found {
            return Err(KevyError::NotFound("no such aggregate index".into()));
        }
        Ok(merged)
    }

    /// Top groups merged + ranked across shards.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::NotFound` when there is no aggregate index
    /// `name`.
    pub fn idx_groups(
        &self,
        name: &[u8],
        by: kevy_index::AggBy,
        limit: usize,
    ) -> KevyResult<Vec<(Vec<u8>, kevy_index::GroupStats)>> {
        let limit = limit.clamp(1, 1000);
        // HashMap merge (same O(rows×groups) trap the server reduce
        // had — hashing keeps it linear).
        let mut merged: std::collections::HashMap<Vec<u8>, kevy_index::GroupStats> =
            std::collections::HashMap::new();
        let mut found = false;
        for shard in self.shards.iter() {
            let mut g = lock_write(shard);
            let inner = &mut *g;
            sync_segs(&self.indexes, &mut inner.idx_segs, &mut inner.store);
            if let Some((_, a)) = inner.idx_segs.agg.iter().find(|(s, _)| s.name() == name) {
                found = true;
                for (gk, st) in a.all_groups() {
                    match merged.get_mut(&gk) {
                        Some(m) => m.merge(&st),
                        None => {
                            merged.insert(gk, st);
                        }
                    }
                }
            }
        }
        if !found {
            return Err(KevyError::NotFound("no such aggregate index".into()));
        }
        let mut ranked: Vec<(Vec<u8>, kevy_index::GroupStats)> = merged.into_iter().collect();
        kevy_index::sort_groups(&mut ranked, by);
        ranked.truncate(limit);
        Ok(ranked)
    }

    /// `KNN` — nearest neighbors merged ascending across shards.
    /// `ef` = query beam width (0 = engine default; recall knob).
    ///
    /// # Errors
    ///
    /// Returns `KevyError::NotFound` when there is no vector index `name`.
    #[cfg(feature = "vector")]
    pub fn idx_knn(
        &self,
        name: &[u8],
        query: &[f32],
        k: usize,
        ef: usize,
    ) -> KevyResult<Vec<(Vec<u8>, f32)>> {
        let k = k.clamp(1, 1000);
        let mut all: Vec<(Vec<u8>, f32)> = Vec::new();
        let mut found = false;
        for shard in self.shards.iter() {
            let mut g = lock_write(shard);
            let inner = &mut *g;
            sync_segs(&self.indexes, &mut inner.idx_segs, &mut inner.store);
            if let Some((_, graph)) = inner.idx_segs.ann.iter().find(|(s, _)| s.name() == name) {
                found = true;
                all.extend(graph.knn(query, k, ef));
            }
        }
        if !found {
            return Err(KevyError::NotFound("no such vector index".into()));
        }
        all.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        all.truncate(k);
        Ok(all)
    }

    fn for_each_segment(&self, name: &[u8], mut f: impl FnMut(&Segment)) -> KevyResult<()> {
        let mut found = false;
        for shard in self.shards.iter() {
            let mut g = lock_write(shard);
            let inner = &mut *g;
            sync_segs(&self.indexes, &mut inner.idx_segs, &mut inner.store);
            if let Some((_, seg)) = inner.idx_segs.segs.iter().find(|(s, _)| s.name() == name) {
                found = true;
                f(seg);
            }
        }
        if found { Ok(()) } else { Err(KevyError::NotFound("no such index".into())) }
    }
}
