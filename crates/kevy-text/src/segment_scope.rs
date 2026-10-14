//! What one query clause contributes to a document's score — the
//! accumulation half of the query engine, shared by the whole-document
//! path and the field-scoped (`IN <field…>`) one. A child module of
//! `segment` (declared via `#[path]`), so it reaches `TextSegment`'s
//! private fields.
//!
//! Both paths run the *same* clause engine; only where a frequency and a
//! length come from differs. Unscoped, they come from the merged
//! postings, exactly as before this module existed. Scoped, they come
//! from the per-field channel ([`crate::fields`]): the term frequency is
//! the sum over the wanted fields only, the length is those fields'
//! length only, and the document frequency counts documents holding the
//! term *in those fields* — a real field-scoped BM25, not a filter over
//! whole-document scores.

use std::collections::HashMap;

use super::{CorpusStats, ListRef, TextSegment};
use crate::bm25::bm25_score;
use crate::dict::Terms;
use crate::unicode::{has_bigram_char, is_char_term};

/// One phrase token's lists, gathered once per clause: the whole-document
/// list and, on a scoped query, its lists in the wanted fields.
pub(crate) struct TermLists<'s> {
    pub(crate) term: Vec<u8>,
    pub(crate) whole: ListRef<'s>,
    fields: Vec<ListRef<'s>>,
    df: f64,
}

/// The context a clause accumulates against: the corpus statistics to
/// score with, and which fields the query is restricted to.
#[derive(Clone, Copy)]
pub(crate) struct Scope<'a> {
    pub(crate) stats: Option<&'a CorpusStats>,
    pub(crate) n_docs: f64,
    pub(crate) avgdl: f64,
    /// Field positions the query is restricted to (`IN`); empty = the
    /// whole document, scored from the merged postings.
    pub(crate) want: &'a [usize],
}

impl Scope<'_> {
    /// Whether this query is restricted to a subset of the fields.
    pub(crate) fn scoped(&self) -> bool {
        !self.want.is_empty()
    }

    /// `t`'s document frequency: the corpus-wide value when the query
    /// carries one (the cross-shard second pass), else this segment's own
    /// count.
    pub(crate) fn df(&self, t: &[u8], local: usize) -> f64 {
        self.stats.and_then(|s| s.df.get(t)).map(|&d| f64::from(d)).unwrap_or(local as f64)
    }
}

impl TextSegment {
    /// The corpus size and average document length to score with, over
    /// the scope's fields.
    ///
    /// Injected statistics are used as given: the first pass computed
    /// them over the same field scope, so a scoped query's `avgdl` is
    /// already the average length *of those fields*.
    pub(crate) fn scope_stats(&self, stats: Option<&CorpusStats>, want: &[usize]) -> (f64, f64) {
        if want.is_empty() || stats.is_some() {
            return self.corpus_stats(stats);
        }
        let n = self.docs.len() as f64;
        (n, self.total_len_in(want) as f64 / n)
    }

    /// Corpus token total over `fields` — the numerator of a field-scoped
    /// average document length, and what each shard reports in the first
    /// pass of a scoped cross-shard query. Empty `fields` = the whole
    /// document.
    pub fn total_len_in(&self, fields: &[usize]) -> u64 {
        match self.fields.as_ref() {
            Some(fs) if !fields.is_empty() => fs.total_len_in(fields),
            _ => self.total_len,
        }
    }

    /// Add one term's contribution with typo tolerance: the OR of every
    /// dictionary term within `budget` edits. With `budget` 0 this is
    /// exactly [`Self::add_term`], so the exact path stays untouched.
    ///
    /// A CJK term matches exactly: one changed character in a bigram is a
    /// different word, and byte edits on a three-byte script only reach
    /// code-point neighbours.
    pub(crate) fn add_typo(
        &self,
        t: &[u8],
        budget: u32,
        scores: &mut HashMap<u32, f64>,
        sc: &Scope,
    ) {
        if budget == 0 || has_bigram_char(t) {
            self.add_term(t, scores, sc);
            return;
        }
        for cand in self.expand_typo(t, budget).iter() {
            self.add_term(cand, scores, sc);
        }
    }

    /// Add one prefix clause's contribution: the OR of every expansion
    /// term (already-lowercased `pfx` matched against the stored token
    /// form). Scanning the dictionary is the cost an ordered dictionary
    /// would replace with a binary search.
    pub(crate) fn add_prefix(&self, pfx: &[u8], scores: &mut HashMap<u32, f64>, sc: &Scope) {
        for t in self.expand_prefix(pfx).iter() {
            self.add_term(t, scores, sc);
        }
    }

    /// Add one bare term's BM25 contribution to every document that holds
    /// it — a full-list walk (no MaxScore pruning), used only on the
    /// phrase path where a phrase clause could otherwise boost a document
    /// pruning would have dropped.
    pub(crate) fn add_term(&self, t: &[u8], scores: &mut HashMap<u32, f64>, sc: &Scope) {
        if sc.scoped() {
            self.add_term_scoped(t, scores, sc);
            return;
        }
        let Some(list) = self.list(t) else { return };
        let df = sc.df(t, list.len());
        for (tf, bands) in list.tf_groups() {
            for (_b, band) in bands.iter() {
                for &id in band {
                    let dl = f64::from(self.id_dl[id as usize]);
                    *scores.entry(id).or_insert(0.0) +=
                        bm25_score(f64::from(tf), df, sc.n_docs, dl, sc.avgdl);
                }
            }
        }
    }

    /// The field-scoped counterpart: walk the per-field channel, keeping
    /// documents that hold `t` in one of the wanted fields and scoring
    /// each by those fields' frequency and length alone.
    fn add_term_scoped(&self, t: &[u8], scores: &mut HashMap<u32, f64>, sc: &Scope) {
        let Some(fs) = self.fields.as_ref() else { return };
        let docs = self.docs_in(fs, t, sc.want);
        let df = sc.df(t, docs.len());
        for (id, tf) in docs {
            let dl = f64::from(fs.doc_len_in(id, sc.want));
            *scores.entry(id).or_insert(0.0) +=
                bm25_score(f64::from(tf), df, sc.n_docs, dl, sc.avgdl);
        }
    }

    /// A phrase's distinct tokens with their lists, or `None` when one is
    /// absent (the phrase then matches nothing).
    pub(crate) fn term_lists(
        &self,
        distinct: &[Vec<u8>],
        sc: &Scope,
    ) -> Option<Vec<TermLists<'_>>> {
        let fs = self.fields.as_ref().filter(|_| sc.scoped());
        distinct
            .iter()
            .map(|t| {
                let whole = self.list(t)?;
                let (fields, local) = match fs {
                    Some(fs) => (self.field_lists(fs, t, sc.want), self.df_of(t, sc.want)),
                    None => (Vec::new(), whole.len()),
                };
                Some(TermLists { term: t.clone(), whole, fields, df: sc.df(t, local) })
            })
            .collect()
    }

    /// One document's summed BM25 over a phrase's distinct tokens — what
    /// an AND query over them would score it, and so what a phrase
    /// occurrence is worth.
    pub(crate) fn clause_score(&self, lists: &[TermLists<'_>], id: u32, sc: &Scope) -> f64 {
        let dl = match self.fields.as_ref() {
            Some(fs) if sc.scoped() => fs.doc_len_in(id, sc.want),
            _ => self.id_dl[id as usize],
        };
        let mut score = 0.0;
        for l in lists {
            let tf = if sc.scoped() {
                l.fields.iter().filter_map(|f| f.get(id)).sum()
            } else {
                l.whole.get(id).unwrap_or(0)
            };
            if tf > 0 {
                score += bm25_score(f64::from(tf), l.df, sc.n_docs, f64::from(dl), sc.avgdl);
            }
        }
        score
    }

    /// The dictionary terms beginning with `pfx` (already lowercased),
    /// sorted for a deterministic ranking tiebreak.
    pub(crate) fn expand_prefix(&self, pfx: &[u8]) -> Terms {
        self.dict.prefixed(pfx, |t| self.postings.contains_key(t))
    }

    /// The dictionary terms within `budget` edits of `t` — the typo
    /// tolerance expansion, including `t` itself when it is indexed.
    /// Sorted for a deterministic ranking tiebreak.
    pub(crate) fn expand_typo(&self, t: &[u8], budget: u32) -> Terms {
        self.dict.within(t, budget, |c| self.postings.contains_key(c))
    }

    /// The candidate documents for a phrase: those holding its rarest
    /// token. A stored token's positions name them; when every token is
    /// one CJK character, the shortest merged list does.
    pub(crate) fn phrase_candidates(&self, lists: &[TermLists<'_>]) -> Vec<u32> {
        let stored = lists.iter().filter(|l| !is_char_term(&l.term)).min_by_key(|l| l.whole.len());
        match (stored, self.positions.as_ref()) {
            (Some(l), Some(pos)) => pos.ids(&l.term),
            _ => lists
                .iter()
                .min_by_key(|l| l.whole.len())
                .map(|l| l.whole.each().map(|(id, _)| id).collect())
                .unwrap_or_default(),
        }
    }
}
