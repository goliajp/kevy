//! The text index's cold half on one shard: the per-bucket frozen
//! segments a windowed table's out-of-window documents move into, the
//! staleness shadow (bloom + per-segment tombstones), and the
//! query-side contributions — corpus statistics for pass 1 and scored
//! hits for pass 2, both on the injected-stats scale so cold and hot
//! scores are comparable by construction.
//!
//! A tombstone is exact, not approximate: each frozen document also
//! carries a NUL-prefixed forward record (`\0` ++ row key — tokens
//! never start with NUL, so the namespaces cannot collide), and a
//! staling write reads it back to withdraw that document's n_docs,
//! total_len and per-term df from the segment's contribution. Pass-1
//! statistics therefore stay equal to a never-windowed control's
//! through rewrites, deletes and revivals. Shadows are per (row,
//! segment): a revived row that later re-freezes into a NEW segment
//! is live there while its stale entries stay dead.
//!
//! Cold text segments are derived spill (indexes rebuild on boot):
//! a restart drops the previous run's set and re-freezes.

// Best-effort removal, on paths where the file is being abandoned.
// A file that will not delete is a stray the next sweep collects,
// and refusing here would abandon the rest of the cleanup.
#![expect(clippy::let_underscore_must_use, reason = "removing what is already meant to be gone")]

use crate::ColdError;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use kevy_index::ColdBloom;
use kevy_text::TextSegment;
use kevy_text::cold::decode_fwd;

/// The manifest meta tag prefix cold text segments register under:
/// `txtcold:<index-name>:<n_docs>:<total_len>`.
const TXT_TAG: &[u8] = b"txtcold:";

/// One open cold segment with its LIVE corpus contribution — the
/// frozen numbers minus every tombstoned document's exact share.
#[derive(Debug)]
pub(super) struct ColdSeg {
    pub(super) seg: kevy_seg::Seg,
    pub(super) seq: u32,
    pub(super) n_docs: u64,
    pub(super) total_len: u64,
}

#[path = "text_compat.rs"]
mod compat;
#[path = "text_page.rs"]
mod page;
#[path = "text_query.rs"]
mod query;
pub use page::{ColdHit, ColdPage};
pub use query::ColdPageQuery;

/// What [`TextColdDir::try_cold_stats`] answers: the live frozen documents,
/// their summed length, and each asked token's live document frequency.
///
/// ```
/// let cold = kevy_window::TextColdDir::new();
/// let (n_docs, total_len, df): kevy_window::ColdStats = cold.try_cold_stats(&[b"apple".to_vec()])?;
/// assert_eq!((n_docs, total_len, df), (0, 0, vec![(b"apple".to_vec(), 0)]));
/// # Ok::<(), kevy_window::ColdError>(())
/// ```
pub type ColdStats = (u64, u64, Vec<(Vec<u8>, u32)>);

/// The frozen text segments for one windowed full-text index on one
/// shard, plus the bloom and tombstones that let a query skip or correct
/// them without opening a file.
///
/// ```
/// # use kevy_text::{CorpusStats, SegmentShape, TextSegment};
/// # let dir = kevy_tmpdir::TmpDir::new("text-cold-doc");
/// let mut ts = TextSegment::with_shape(SegmentShape::default().with_values(1));
/// for (key, text, colour) in [("d:1", "red apple", "red"), ("d:2", "green apple", "green"), ("d:3", "red fig", "red")] {
///     ts.apply_doc(key.as_bytes(), Some(&[(text.as_bytes().to_vec(), 1.0)]), &[Some(colour.as_bytes())]);
/// }
/// let mut cold = kevy_window::TextColdDir::new();
/// assert!(cold.freeze_batch(&mut ts, b"t.body", &[b"d:1".to_vec(), b"d:2".to_vec()], dir.path())?);
/// let stats = CorpusStats::new(3.0, 2.0, Default::default());
/// // pass 1: the frozen documents' share of the corpus statistics
/// let (n_docs, total_len, df) = cold.try_cold_stats(&[b"apple".to_vec()])?;
/// assert_eq!((n_docs, total_len, df), (2, 4, vec![(b"apple".to_vec(), 2)]));
///
/// // pass 2: the frozen hits, scored on the injected statistics
/// let page = cold.try_cold_page(&kevy_window::ColdPageQuery::parse(b"apple", &stats, 10))?;
/// assert_eq!(page.hits.len(), 2);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug)]
pub struct TextColdDir {
    pub(super) segs: Vec<ColdSeg>,
    seq: u32,
    cleaned: bool,
    bloom: ColdBloom,
    /// row key → segment seqs whose frozen entries for it are dead.
    pub(super) tombs: HashMap<Vec<u8>, HashSet<u32>>,
    /// term → tombstoned document count, summed across segments; the
    /// pass-1 df correction (header df is freeze-time truth).
    pub(super) df_dead: HashMap<Vec<u8>, u32>,
    /// A write found a frozen record it could not read, so the counts
    /// above may be off; every later query refuses.
    pub(super) damaged: bool,
}

impl Default for TextColdDir {
    fn default() -> Self {
        Self::new()
    }
}

impl TextColdDir {
    /// An empty directory: no segments, a fresh bloom, no tombstones.
    ///
    /// ```
    /// let cold = kevy_window::TextColdDir::new();
    /// assert!(!cold.has_cold());
    /// assert_eq!(cold.try_cold_stats(&[b"apple".to_vec()])?, (0, 0, vec![(b"apple".to_vec(), 0)]));
    /// # Ok::<(), kevy_window::ColdError>(())
    /// ```
    pub fn new() -> Self {
        Self {
            segs: Vec::new(),
            seq: 0,
            cleaned: false,
            bloom: ColdBloom::new(4096),
            tombs: HashMap::new(),
            df_dead: HashMap::new(),
            damaged: false,
        }
    }

    /// Whether any segment has been sealed. `false` lets a query stay
    /// entirely in the live index.
    ///
    /// ```
    /// # use kevy_text::TextSegment;
    /// # let dir = kevy_tmpdir::TmpDir::new("text-cold-doc");
    /// let mut ts = TextSegment::new();
    /// ts.apply(b"d:1", Some(b"red apple"));
    /// let mut cold = kevy_window::TextColdDir::new();
    /// assert!(!cold.has_cold());
    /// assert!(cold.freeze_batch(&mut ts, b"t.body", &[b"d:1".to_vec()], dir.path())?);
    /// assert!(cold.has_cold());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn has_cold(&self) -> bool {
        !self.segs.is_empty()
    }

    /// The write path saw this row change: shadow its frozen entries
    /// and withdraw its statistics, exactly, in every segment that
    /// holds it (its forward record says which, and what to subtract).
    ///
    /// ```
    /// # use kevy_text::{CorpusStats, SegmentShape, TextSegment};
    /// # let dir = kevy_tmpdir::TmpDir::new("text-cold-doc");
    /// let mut ts = TextSegment::with_shape(SegmentShape::default().with_values(1));
    /// for (key, text, colour) in [("d:1", "red apple", "red"), ("d:2", "green apple", "green"), ("d:3", "red fig", "red")] {
    ///     ts.apply_doc(key.as_bytes(), Some(&[(text.as_bytes().to_vec(), 1.0)]), &[Some(colour.as_bytes())]);
    /// }
    /// let mut cold = kevy_window::TextColdDir::new();
    /// assert!(cold.freeze_batch(&mut ts, b"t.body", &[b"d:1".to_vec(), b"d:2".to_vec()], dir.path())?);
    /// assert_eq!(cold.try_cold_stats(&[b"apple".to_vec()])?.0, 2);
    ///
    /// // d:1 is rewritten: its frozen document stops counting, exactly
    /// cold.on_row_write(b"d:1");
    /// assert_eq!(cold.try_cold_stats(&[b"apple".to_vec()])?, (1, 2, vec![(b"apple".to_vec(), 1)]));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn on_row_write(&mut self, row_key: &[u8]) {
        if !self.bloom.contains(row_key) {
            return;
        }
        let mut fwd_key = vec![0u8];
        fwd_key.extend_from_slice(row_key);
        let mut damaged = false;
        for cs in &mut self.segs {
            let shadowed = self.tombs.get(row_key).is_some_and(|s| s.contains(&cs.seq));
            if shadowed {
                continue;
            }
            // a write cannot fail over derived spill; it marks the
            // directory, and queries refuse rather than miscount
            let rec = match cs.seg.get(&fwd_key).map(|p| p.map(|p| decode_fwd(&p))) {
                Ok(None) => continue,
                Ok(Some(Some(rec))) => rec,
                Ok(Some(None)) | Err(_) => {
                    damaged = true;
                    continue;
                }
            };
            cs.n_docs = cs.n_docs.saturating_sub(1);
            cs.total_len = cs.total_len.saturating_sub(u64::from(rec.dl));
            for t in rec.terms {
                *self.df_dead.entry(t).or_insert(0) += 1;
            }
            self.tombs.entry(row_key.to_vec()).or_default().insert(cs.seq);
        }
        self.damaged |= damaged;
    }

    /// Freeze `keys` out of the hot text segment into one sealed
    /// bucket segment. Failure leaves the hot segment SHRUNK but the
    /// batch unfrozen on disk — acceptable for derived spill (the
    /// entries are rebuildable from rows), reported to the caller.
    ///
    /// ```
    /// # use kevy_text::TextSegment;
    /// # let dir = kevy_tmpdir::TmpDir::new("text-cold-doc");
    /// let mut ts = TextSegment::new();
    /// ts.apply(b"d:1", Some(b"red apple"));
    /// ts.apply(b"d:2", Some(b"red fig"));
    /// let mut cold = kevy_window::TextColdDir::new();
    /// assert!(cold.freeze_batch(&mut ts, b"t.body", &[b"d:1".to_vec()], dir.path())?);
    /// // the frozen document left the hot segment
    /// assert_eq!(ts.matches(b"red", 10).len(), 1);
    ///
    /// // keys the hot segment does not hold freeze nothing
    /// assert!(!cold.freeze_batch(&mut ts, b"t.body", &[b"d:9".to_vec()], dir.path())?);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`ColdError::Io`] when the segment directory cannot be created,
    /// [`ColdError::Seg`] when removing stale segments, writing the new
    /// segment or recording it in the manifest fails, and
    /// [`ColdError::Reopen`] when the segment just written does not reopen.
    pub fn freeze_batch(
        &mut self,
        ts: &mut TextSegment,
        index_name: &[u8],
        keys: &[Vec<u8>],
        segs_dir: &Path,
    ) -> Result<bool, ColdError> {
        if !self.cleaned {
            clean_stale(index_name, segs_dir)?;
            self.cleaned = true;
        }
        let Some(bucket) = ts.freeze_docs(keys) else { return Ok(false) };
        std::fs::create_dir_all(segs_dir).map_err(ColdError::Io)?;
        let file = format!("txt-{}-{}.seg", hex_stem(index_name), self.seq);
        let seq = self.seq;
        self.seq += 1;
        let path = segs_dir.join(&file);
        let seg_meta = write_seg_file(&path, &bucket).inspect_err(|_| {
            let _ = std::fs::remove_file(&path);
        })?;
        let mut m = kevy_seg::Manifest::open(segs_dir)?;
        let mut meta = TXT_TAG.to_vec();
        meta.extend_from_slice(index_name);
        meta.extend_from_slice(format!(":{}:{}", bucket.n_docs, bucket.total_len).as_bytes());
        m.add(kevy_seg::ManifestEntry::new(file.clone(), seg_meta).with_meta(meta))?;
        let seg = kevy_seg::Seg::open(&path)
            .map_err(|source| ColdError::Reopen { file: file.clone(), source })?;
        self.segs.push(ColdSeg { seg, seq, n_docs: bucket.n_docs, total_len: bucket.total_len });
        for k in keys {
            self.bloom.insert(k);
        }
        Ok(true)
    }
}

/// Write one bucket to disk: forward records first (`\0`-prefixed row
/// keys sort before every token), then the term postings — the
/// builder's ascending-key contract holds across the seam.
fn write_seg_file(
    path: &Path,
    bucket: &kevy_text::cold::FrozenBucket,
) -> Result<kevy_seg::SegMeta, ColdError> {
    let mut b = kevy_seg::SegBuilder::create(path)?;
    for (row_key, payload) in &bucket.fwd {
        let mut k = vec![0u8];
        k.extend_from_slice(row_key);
        b.push(&k, payload)?;
    }
    for (term, payload) in &bucket.terms {
        b.push(term, payload)?;
    }
    Ok(b.finish()?)
}

/// Drop a previous run's cold text segments for `index_name` (derived
/// spill: the rebuilt hot index holds everything again).
fn clean_stale(index_name: &[u8], segs_dir: &Path) -> Result<(), ColdError> {
    if !segs_dir.exists() {
        return Ok(());
    }
    let mut m = kevy_seg::Manifest::open(segs_dir)?;
    let mut tag = TXT_TAG.to_vec();
    tag.extend_from_slice(index_name);
    tag.push(b':');
    let stale: Vec<String> =
        m.live().filter(|e| e.meta.starts_with(&tag)).map(|e| e.file.clone()).collect();
    for f in stale {
        m.drop_seg(&f)?;
        let _ = std::fs::remove_file(segs_dir.join(&f));
    }
    Ok(())
}

fn hex_stem(name: &[u8]) -> String {
    name.iter().map(|b| format!("{b:02x}")).collect()
}
