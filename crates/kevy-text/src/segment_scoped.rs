//! The pruned path for a plain term query scoped to some fields
//! (`IN <field…>`): MaxScore over the per-field impact lists.
//!
//! A scoped score is BM25 of the term's frequency summed over the wanted
//! fields, normalised by the document's length over those fields, so it
//! does not split into per-field parts. Each term therefore walks its
//! wanted fields' lists together, highest-tf bucket first across all of
//! them: a document not yet met holds, in each field, at most the tf of
//! that field's next bucket, and the sum bounds its score from above. A
//! document met in any list is scored once, exactly, by looking its
//! frequency up in every wanted field. With one wanted field this is the
//! unscoped walk over that field's list.

use std::collections::{HashMap, HashSet};

use super::segment_query::kth_of;
use super::{CorpusStats, TextMatch, TextSegment};
use crate::bm25::{bm25_score, bm25_upper};
use crate::buckets::{BAND_MIN_DL, BandsView, Buckets};
use crate::fields::FieldStats;

/// One query term over the wanted fields.
struct ScopedTerm<'s> {
    lists: Vec<&'s Buckets>,
    df: f64,
    upper: f64,
}

/// Per-query constants.
struct Ctx<'a> {
    fs: &'a FieldStats,
    want: &'a [usize],
    n_docs: f64,
    avgdl: f64,
    limit: usize,
}

impl Ctx<'_> {
    /// `id`'s exact score for `term`, 0 when it holds none of it.
    fn score(&self, term: &ScopedTerm<'_>, id: u32) -> f64 {
        let tf: u32 = term.lists.iter().filter_map(|l| l.get(id)).sum();
        if tf == 0 {
            return 0.0;
        }
        let dl = f64::from(self.fs.doc_len_in(id, self.want));
        bm25_score(f64::from(tf), term.df, self.n_docs, dl, self.avgdl)
    }
}

impl TextSegment {
    /// [`TextSegment::matches_scored`] restricted to the `want` fields
    /// (sorted, deduplicated, at least one, on a multi-field segment).
    pub(crate) fn matches_scoped(
        &self,
        query: &[u8],
        limit: usize,
        stats: Option<&CorpusStats>,
        want: &[usize],
    ) -> Vec<TextMatch> {
        let Some(fs) = self.fields.as_ref() else { return Vec::new() };
        let mut tokens = crate::token::tokenize(query);
        tokens.sort();
        tokens.dedup();
        if tokens.is_empty() || self.docs.is_empty() {
            return Vec::new();
        }
        let (n_docs, avgdl) = self.scope_stats(stats, want);
        let mut terms: Vec<ScopedTerm<'_>> = tokens
            .iter()
            .filter_map(|t| {
                let lists: Vec<&Buckets> =
                    want.iter().filter_map(|&f| fs.field_list(t, f)).collect();
                if lists.is_empty() {
                    return None;
                }
                let local = fs.df_in(t, want);
                let df = stats.and_then(|s| s.df.get(t)).map_or(local as f64, |&d| f64::from(d));
                let max_tf: u32 = lists.iter().map(|l| l.max_tf()).sum();
                Some(ScopedTerm { lists, df, upper: bm25_upper(f64::from(max_tf), df, n_docs) })
            })
            .collect();
        terms.sort_by(|a, b| b.upper.total_cmp(&a.upper));
        let ctx = Ctx { fs, want, n_docs, avgdl, limit };
        let scores = accumulate(&terms, &ctx);
        self.select_top(&scores, limit, &[], None, None)
    }
}

/// MaxScore over the terms, rarest first: walk while a document met only
/// in the remaining terms could still reach the top `limit`, then credit
/// the remaining terms to the documents already met.
fn accumulate(terms: &[ScopedTerm<'_>], ctx: &Ctx<'_>) -> HashMap<u32, f64> {
    let mut tail = vec![0.0; terms.len() + 1];
    for i in (0..terms.len()).rev() {
        tail[i] = tail[i + 1] + terms[i].upper;
    }
    let mut scores: HashMap<u32, f64> = HashMap::new();
    let mut walked = 0;
    for (i, term) in terms.iter().enumerate() {
        if i > 0 && scores.len() >= ctx.limit && tail[i] < kth_of(&scores, ctx.limit) {
            break;
        }
        walked = i + 1;
        let seen = walk_term(term, tail[i + 1], terms.len() == 1, ctx, &mut scores);
        credit(term, &seen, ctx, &mut scores);
    }
    for term in &terms[walked..] {
        credit(term, &HashSet::new(), ctx, &mut scores);
    }
    scores
}

/// The next bucket of each wanted field's list: (tf, bands).
type Cursor<'s> = std::iter::Peekable<std::vec::IntoIter<(u32, BandsView<'s>)>>;

/// Walk one term's lists bucket by bucket, highest tf across the fields
/// first, scoring each document met for the first time. Stops once a
/// document not yet met could not reach the floor even with everything
/// later terms add. Returns the documents met.
fn walk_term(
    term: &ScopedTerm<'_>,
    tail_next: f64,
    single: bool,
    ctx: &Ctx<'_>,
    scores: &mut HashMap<u32, f64>,
) -> HashSet<u32> {
    let mut cursors: Vec<Cursor<'_>> =
        term.lists.iter().map(|l| l.tf_groups().into_iter().peekable()).collect();
    let mut seen = HashSet::new();
    loop {
        let next: Vec<u32> =
            cursors.iter_mut().map(|c| c.peek().map_or(0, |(tf, _)| *tf)).collect();
        let Some(f) = (0..next.len()).filter(|&f| next[f] > 0).max_by_key(|&f| next[f]) else {
            break;
        };
        let rest: u32 = next.iter().sum::<u32>() - next[f];
        if scores.len() >= ctx.limit {
            let bound = bm25_upper(f64::from(next[f] + rest), term.df, ctx.n_docs);
            if bound + tail_next < kth_of(scores, ctx.limit) {
                break;
            }
        }
        let (tf, bands) = cursors[f].next().expect("peeked");
        walk_bucket(term, tf + rest, &bands, single, ctx, scores, &mut seen);
    }
    seen
}

/// One bucket's documents, dl band ascending. On a one-term query a band
/// whose shortest length cannot reach the floor ends the bucket: a
/// document's length over the wanted fields is at least its length in
/// this one, and its frequency at most `tf_cap`.
fn walk_bucket(
    term: &ScopedTerm<'_>,
    tf_cap: u32,
    bands: &BandsView<'_>,
    single: bool,
    ctx: &Ctx<'_>,
    scores: &mut HashMap<u32, f64>,
    seen: &mut HashSet<u32>,
) {
    for (b, band) in bands.iter() {
        if single && scores.len() >= ctx.limit {
            let dl = f64::from(BAND_MIN_DL[b as usize]);
            let bound = bm25_score(f64::from(tf_cap), term.df, ctx.n_docs, dl, ctx.avgdl);
            if bound < kth_of(scores, ctx.limit) {
                break;
            }
        }
        for &id in band {
            if seen.insert(id) {
                *scores.entry(id).or_insert(0.0) += ctx.score(term, id);
            }
        }
    }
}

/// `term`'s contribution to every document already accumulated and not
/// met in its own walk.
fn credit(
    term: &ScopedTerm<'_>,
    seen: &HashSet<u32>,
    ctx: &Ctx<'_>,
    scores: &mut HashMap<u32, f64>,
) {
    let ids: Vec<u32> = scores.keys().copied().filter(|id| !seen.contains(id)).collect();
    for id in ids {
        let s = ctx.score(term, id);
        if s > 0.0 {
            *scores.get_mut(&id).expect("listed from the map") += s;
        }
    }
}
