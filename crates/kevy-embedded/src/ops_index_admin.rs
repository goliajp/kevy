//! The read-only index admin surface (stats and enumeration). A
//! `#[path]` child of `ops_index.rs`.

use kevy_index::{IndexKind, IndexSpec};

use crate::KevyResult;
use crate::ops_index::SegmentStats;
use crate::store::Store;

impl Store {
    /// Summed segment stats (entries / bytes / coerce failures /
    /// unique-fence duplicates).
    ///
    /// # Errors
    ///
    /// Returns `KevyError::NotFound` when no shard has a range or unique
    /// index named `name`.
    pub fn idx_stats(&self, name: &[u8]) -> KevyResult<SegmentStats> {
        let mut sum = SegmentStats::default();
        self.for_each_segment(name, |seg| {
            let s = seg.stats();
            sum.entries += s.entries;
            sum.approx_bytes += s.approx_bytes;
            sum.coerce_failures += s.coerce_failures;
            sum.duplicates += s.duplicates;
        })?;
        Ok(sum)
    }

    /// Declared indexes (name, prefix, kind), declaration order.
    pub fn idx_list(&self) -> Vec<(Vec<u8>, Vec<u8>, IndexKind)> {
        let g = self.indexes.catalog.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        g.1.iter().map(|(s, _)| (s.name().to_vec(), s.prefix().to_vec(), s.kind())).collect()
    }

    /// The declaration of the index named `name`, as the catalog holds it.
    pub fn idx_spec(&self, name: &[u8]) -> Option<IndexSpec> {
        let g = self.indexes.catalog.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        g.1.get(name).map(|(s, _)| s.clone())
    }
}
