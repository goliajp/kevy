//! The cold text reads with the signatures 7.0 shipped, kept until 8.0.

use super::{ColdPage, ColdPageQuery, ColdStats, TextColdDir};

impl TextColdDir {
    /// [`Self::try_cold_stats`] with the signature 7.0 shipped: a bucket
    /// that cannot be read counts as empty here. Kept until 8.0.
    ///
    /// ```
    /// let cold = kevy_window::TextColdDir::new();
    /// #[allow(deprecated)]
    /// let (n_docs, _, df) = cold.cold_stats(&[b"apple".to_vec()]);
    /// assert_eq!((n_docs, df), (0, vec![(b"apple".to_vec(), 0)]));
    /// ```
    #[deprecated(
        since = "7.6.0",
        note = "a damaged bucket reads as empty here; use try_cold_stats"
    )]
    pub fn cold_stats(&self, tokens: &[Vec<u8>]) -> ColdStats {
        self.try_cold_stats(tokens)
            .unwrap_or_else(|_| (0, 0, tokens.iter().map(|t| (t.clone(), 0)).collect()))
    }

    /// [`Self::try_cold_page`] with the signature 7.0 shipped: a bucket
    /// that cannot be read gives an empty page here. Kept until 8.0.
    ///
    /// ```
    /// let cold = kevy_window::TextColdDir::new();
    /// let stats = kevy_text::CorpusStats::default();
    /// #[allow(deprecated)]
    /// let page = cold.cold_page(&kevy_window::ColdPageQuery::parse(b"apple", &stats, 10));
    /// assert!(page.hits.is_empty());
    /// ```
    #[deprecated(
        since = "7.6.0",
        note = "a damaged bucket reads as an empty page here; use try_cold_page"
    )]
    pub fn cold_page(&self, q: &ColdPageQuery) -> ColdPage {
        self.try_cold_page(q).unwrap_or_default()
    }
}
