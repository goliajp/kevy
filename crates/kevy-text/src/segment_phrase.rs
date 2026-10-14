//! What a query *means* — clause parsing plus the phrase / prefix /
//! typo / field-scoped entry points. A child module of `segment`
//! (declared via `#[path]`), so it reaches `TextSegment`'s private
//! fields and helpers. What each clause *contributes* to a score lives
//! next door in `segment_scope`.
//!
//! A phrase is an AND of its terms with an adjacency constraint: it
//! scores with the same BM25 sum an AND query would use, restricted to
//! documents where the tokens occur consecutively and in order. Without
//! positions (`WITH POSITIONS` was not set) nothing is verifiable, so a
//! phrase query returns empty rather than silently degrading to OR.

use crate::clauses::parse_clauses;
use std::collections::{HashMap, HashSet};

use super::segment_scope::Scope;
use super::{CorpusStats, QueryOpts, TextMatch, TextSegment, in_scope};
use crate::positions::{Positions, walk};
use crate::token::{Span, index_spans, normalized_lower, phrase_tokens, tokenize};
use crate::unicode::{has_bigram_char, is_char_term};

/// Whether the query is the ordinary pruned term query — no phrase, prefix,
/// typo, filter, sort, distinct or facet clause. A field scope keeps it
/// pruned: it walks the per-field lists instead of the merged ones.
///
/// Split out of `matches_query_faceted` for the 50-line rule. It reads
/// better as a name than as eight `&&`s, and the name is the thing the
/// comment underneath it used to have to say.
fn is_plain_term_query(
    phrases: &[Vec<Vec<u8>>],
    prefixes: &[Vec<u8>],
    opts: &QueryOpts,
    facets: &[crate::Facet],
) -> bool {
    phrases.is_empty()
        && prefixes.is_empty()
        && opts.typo == 0
        && opts.filter.is_empty()
        && opts.sort.is_none()
        && opts.distinct.is_none()
        && facets.is_empty()
}

impl TextSegment {
    /// BM25-ranked documents that contain `phrase`'s tokens **adjacent
    /// and in order**, best `limit` hits, score-descending.
    ///
    /// A single-token phrase is an ordinary term query (adjacency is
    /// trivial). A multi-token phrase needs the positional side-channel:
    /// on a segment created without positions it returns empty. `stats`
    /// injects global corpus statistics (the two-pass cross-shard path);
    /// `None` scores shard-local.
    pub fn phrase_matches(
        &self,
        phrase: &[u8],
        limit: usize,
        stats: Option<&CorpusStats>,
    ) -> Vec<TextMatch> {
        if limit == 0 {
            return Vec::new();
        }
        match tokenize(phrase).len() {
            0 => return Vec::new(),
            1 => return self.matches_scored(phrase, limit, stats),
            _ => {}
        }
        let toks = phrase_tokens(phrase);
        if self.positions.is_none() {
            return Vec::new();
        }
        let (n_docs, avgdl) = self.corpus_stats(stats);
        let sc = Scope { stats, n_docs, avgdl, want: &[] };
        let mut scores: HashMap<u32, f64> = HashMap::new();
        self.add_phrase(&toks, &mut scores, &sc);
        self.select_top(&scores, limit, &[], None, None)
    }

    /// BM25-ranked matches for a query `text` that may mix bare terms and
    /// double-quoted phrases (`foo "quick brown" bar`), best `limit` hits.
    ///
    /// The query is the OR of its clauses — each bare term and each
    /// phrase — scored by the summed BM25 an OR query would give, with a
    /// phrase clause contributing only to documents where its tokens are
    /// adjacent. With no quoted phrase in `text` this is byte-identical
    /// to [`TextSegment::matches_scored`] (the pruned hot path); the
    /// phrase branch trades that pruning for exactness and is what the
    /// positional side-channel exists for. `stats` injects global corpus
    /// statistics (the cross-shard path); `None` scores shard-local.
    pub fn matches_query(
        &self,
        text: &[u8],
        limit: usize,
        stats: Option<&CorpusStats>,
    ) -> Vec<TextMatch> {
        self.matches_query_typo(text, limit, stats, 0)
    }

    /// [`TextSegment::matches_query`] with a typo budget: each bare term
    /// also matches the dictionary terms within `typo` edits of it
    /// (`TYPO n`). A budget of 0 is the exact query, byte-identical.
    ///
    /// Only bare terms are fuzzed — a phrase asks for those exact tokens
    /// adjacent, and a prefix is already an inexact match, so widening
    /// either would answer a question the user did not ask.
    pub fn matches_query_typo(
        &self,
        text: &[u8],
        limit: usize,
        stats: Option<&CorpusStats>,
        typo: u32,
    ) -> Vec<TextMatch> {
        self.matches_query_with(text, limit, QueryOpts { stats, typo, ..QueryOpts::default() })
    }

    /// [`TextSegment::matches_query`] with every option a MATCH carries:
    /// injected corpus statistics, a typo budget, the field positions the
    /// query is restricted to (`IN <field…>`, empty = every field), and
    /// the non-scoring predicates it must satisfy (`FILTER`).
    ///
    /// A scoped query is a *field-scoped BM25*, not a filter over
    /// whole-document scores: frequency, length and document frequency
    /// all come from the wanted fields alone, so a match in a short title
    /// is not diluted by a long body that never mentioned the term.
    pub fn matches_query_with(&self, text: &[u8], limit: usize, opts: QueryOpts) -> Vec<TextMatch> {
        self.matches_query_faceted(text, limit, opts, &[]).hits
    }

    /// [`TextSegment::matches_query_with`], additionally counting the
    /// values of stored fields over the **whole match set**.
    ///
    /// Counted before the top-K, because a facet is about what matched
    /// and the page is only `limit` of it. `FILTER` restricts the count —
    /// a filtered-out document did not match — but `DISTINCT` does not:
    /// collapsing decides which documents are shown, not which matched.
    pub fn matches_query_faceted(
        &self,
        text: &[u8],
        limit: usize,
        opts: QueryOpts,
        facets: &[crate::Facet],
    ) -> crate::FacetedMatches {
        let empty =
            || crate::FacetedMatches { hits: Vec::new(), facets: vec![Vec::new(); facets.len()] };
        if limit == 0 {
            return empty();
        }
        let Some(want) = self.normalize_scope(opts.fields) else {
            return empty();
        };
        let (bare, phrases, prefixes) = parse_clauses(text);
        if is_plain_term_query(&phrases, &prefixes, &opts, facets) {
            let hits = if want.is_empty() {
                self.matches_scored(text, limit, opts.stats)
            } else {
                self.matches_scoped(text, limit, opts.stats, &want)
            };
            return crate::FacetedMatches { hits, facets: Vec::new() };
        }
        // A filtered or sorted query takes the full walk deliberately.
        // MaxScore
        // prunes against the k-th best score SO FAR, computed over
        // unfiltered candidates: if the unfiltered leaders are the ones
        // the predicate rejects, the qualifying documents behind them may
        // never be accumulated at all. Pruning would not merely rank them
        // wrongly — it would lose them. A sort is the same hazard read
        // the other way: the buckets are ordered by score, which under
        // SORT is not what decides the page at all.
        if self.docs.is_empty() {
            return empty();
        }
        let scores = self.accumulate_clauses(bare, &phrases, &prefixes, &want, &opts);
        crate::FacetedMatches {
            facets: facets.iter().map(|f| self.count_facet(&scores, opts.filter, *f)).collect(),
            hits: self.select_top(&scores, limit, opts.filter, opts.sort, opts.distinct),
        }
    }

    /// Every clause's BM25 contribution, accumulated over the whole
    /// candidate set — the un-pruned walk the phrase, prefix, typo,
    /// field-scoped, filtered and sorted paths all share.
    fn accumulate_clauses(
        &self,
        bare: Vec<Vec<u8>>,
        phrases: &[Vec<Vec<u8>>],
        prefixes: &[Vec<u8>],
        want: &[usize],
        opts: &QueryOpts,
    ) -> HashMap<u32, f64> {
        let (n_docs, avgdl) = self.scope_stats(opts.stats, want);
        let sc = Scope { stats: opts.stats, n_docs, avgdl, want };
        let mut terms = bare;
        terms.sort();
        terms.dedup();
        let mut scores: HashMap<u32, f64> = HashMap::new();
        for t in &terms {
            self.add_typo(t, opts.typo, &mut scores, &sc);
        }
        for phrase in phrases {
            self.add_phrase(phrase, &mut scores, &sc);
        }
        for pfx in prefixes {
            self.add_prefix(pfx, &mut scores, &sc);
        }
        scores
    }

    /// BM25-ranked documents holding any indexed term that begins with
    /// `prefix` — a search-as-you-type `prefix*` query, scored as the OR
    /// of its expansion terms, best `limit` hits.
    ///
    /// `prefix` is normalized and lowercased first, as document text is,
    /// so it matches the stored token form. The expansion
    /// reads the prefix's range of the ordered term dictionary.
    pub fn matches_prefix(
        &self,
        prefix: &[u8],
        limit: usize,
        stats: Option<&CorpusStats>,
    ) -> Vec<TextMatch> {
        if limit == 0 || prefix.is_empty() || self.docs.is_empty() {
            return Vec::new();
        }
        let pfx = normalized_lower(prefix);
        let (n_docs, avgdl) = self.corpus_stats(stats);
        let sc = Scope { stats, n_docs, avgdl, want: &[] };
        let mut scores: HashMap<u32, f64> = HashMap::new();
        self.add_prefix(&pfx, &mut scores, &sc);
        self.select_top(&scores, limit, &[], None, None)
    }

    /// The terms whose document frequency a cross-shard query aggregates
    /// for global BM25: the bare tokens, every phrase's tokens, and every
    /// expansion of a `word*` prefix (expanded against THIS shard's
    /// dictionary, since which terms share the prefix is shard-local).
    /// Deduplicated. For a query with no prefix this is exactly the
    /// tokenized query, so pass 1 is unchanged.
    pub fn query_df_terms(&self, text: &[u8]) -> Vec<Vec<u8>> {
        self.query_df_terms_typo(text, 0)
    }

    /// [`TextSegment::query_df_terms`] with a typo budget, so a fuzzed
    /// term's neighbours get their df aggregated globally too.
    pub fn query_df_terms_typo(&self, text: &[u8], typo: u32) -> Vec<Vec<u8>> {
        let (bare, phrases, prefixes) = parse_clauses(text);
        let mut terms: Vec<Vec<u8>> = Vec::new();
        for t in &bare {
            if typo == 0 || has_bigram_char(t) {
                terms.push(t.clone());
            } else {
                terms.extend(self.expand_typo(t, typo).iter().map(<[u8]>::to_vec));
            }
        }
        for phrase in &phrases {
            terms.extend(phrase.iter().cloned());
        }
        for pfx in &prefixes {
            terms.extend(self.expand_prefix(pfx).iter().map(<[u8]>::to_vec));
        }
        terms.sort();
        terms.dedup();
        terms
    }

    /// The document frequency this shard contributes for each of a
    /// query's terms, over the query's field scope.
    ///
    /// Unscoped this is the ordinary posting-list length. Scoped it is
    /// the number of documents holding the term *in the wanted fields* —
    /// counted by the same walk that would score them, because summing
    /// stored per-field counts would count a document twice when it holds
    /// the term in two of the fields.
    pub fn query_df_in(&self, text: &[u8], opts: QueryOpts) -> Vec<(Vec<u8>, u32)> {
        let want = self.normalize_scope(opts.fields).unwrap_or_default();
        self.query_df_terms_typo(text, opts.typo)
            .into_iter()
            .map(|t| {
                let df = self.df_of(&t, &want);
                (t, df as u32)
            })
            .collect()
    }

    /// The field positions a query is really scoped to, or `None` when
    /// the scope cannot match anything in this segment.
    ///
    /// A single-field segment keeps no per-field channel because it needs
    /// none: scoping to its only field *is* the unscoped query, and
    /// scoping to any other position matches nothing.
    fn normalize_scope(&self, want: &[usize]) -> Option<Vec<usize>> {
        let mut w = want.to_vec();
        w.sort_unstable();
        w.dedup();
        if w.is_empty() {
            return Some(Vec::new());
        }
        if self.fields.is_none() {
            return (w == [0]).then(Vec::new);
        }
        Some(w)
    }

    /// Add one phrase clause's contribution: for every document whose
    /// positions place the phrase adjacently, the BM25 sum of its tokens.
    /// A segment without positions can verify nothing, so the clause
    /// contributes to no document.
    fn add_phrase(&self, toks: &[Vec<u8>], scores: &mut HashMap<u32, f64>, sc: &Scope) {
        let Some(pos) = self.positions.as_ref() else { return };
        let Some(lists) = self.term_lists(&distinct_tokens(toks), sc) else { return };
        // a one-character CJK token has no positions of its own: the
        // document's text says where the character is
        let by_text = toks.iter().any(|t| is_char_term(t));
        for id in self.phrase_candidates(&lists) {
            let hit = if by_text {
                self.phrase_in_text(id, toks, sc.want)
            } else {
                self.phrase_hit(pos, toks, id, sc)
            };
            if hit {
                *scores.entry(id).or_insert(0.0) += self.clause_score(&lists, id, sc);
            }
        }
    }

    /// Whether `id` contains the phrase — and, when the query is scoped,
    /// contains it *inside* one of the wanted fields rather than
    /// somewhere else in the document.
    fn phrase_hit(&self, pos: &Positions, toks: &[Vec<u8>], id: u32, sc: &Scope) -> bool {
        // Unscoped only needs "does it occur", which is answerable without
        // materialising where.
        if !sc.scoped() {
            return phrase_occurs(pos, toks, id);
        }
        let starts = phrase_starts(pos, toks, id);
        let len = toks.len() as u32;
        let slots = self.field_slots(id);
        starts.iter().any(|&s| in_scope(&slots, s, len, sc.want))
    }
}

impl TextSegment {
    /// Byte spans in `key`'s stored fields where `query` matched: a bare
    /// term highlights every occurrence, a phrase only its adjacent runs.
    /// Returns `(field_index, spans)` for each field with a match, each
    /// span list sorted and de-duplicated. Empty when `key` is not
    /// indexed.
    ///
    /// It re-analyses the winning document's own text — the fields are
    /// stored for re-indexing already — so it needs no positional
    /// side-channel: highlighting a handful of hits is cheap.
    pub fn highlight_spans(&self, key: &[u8], query: &[u8]) -> Vec<(usize, Vec<(usize, usize)>)> {
        let Some((_, _, fields)) = self.docs.get(key) else {
            return Vec::new();
        };
        let (bare, phrases, prefixes) = parse_clauses(query);
        let terms: HashSet<&[u8]> = bare.iter().map(Vec::as_slice).collect();
        let mut out = Vec::new();
        for (fi, (text, _weight)) in fields.iter().enumerate() {
            let mut spans = field_spans(&index_spans(text), &terms, &phrases, &prefixes);
            if !spans.is_empty() {
                spans.sort_unstable();
                spans.dedup();
                out.push((fi, spans));
            }
        }
        out
    }
}

/// Highlight spans within one field's tokens: every bare-term token, every
/// token matching a query prefix, plus the tokens of each phrase
/// occurrence (consecutive positions, in order — the match the index
/// makes, so a character sharing its bigram's position counts there).
pub(crate) fn field_spans(
    toks: &[Span],
    terms: &HashSet<&[u8]>,
    phrases: &[Vec<Vec<u8>>],
    prefixes: &[Vec<u8>],
) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    for t in toks {
        let tok = t.token.as_slice();
        if terms.contains(tok) || prefixes.iter().any(|p| tok.starts_with(p.as_slice())) {
            spans.push((t.start, t.end));
        }
    }
    for phrase in phrases {
        for (i, first) in toks.iter().enumerate() {
            if first.token != phrase[0] {
                continue;
            }
            let mut hit = vec![(first.start, first.end)];
            let mut from = i;
            for (k, want) in phrase.iter().enumerate().skip(1) {
                match at_position(toks, from, first.pos + k as u32, want) {
                    Some(j) => {
                        hit.push((toks[j].start, toks[j].end));
                        from = j;
                    }
                    None => break,
                }
            }
            if hit.len() == phrase.len() {
                spans.extend(hit);
            }
        }
    }
    spans
}

/// The index, at or after `from`, of the token `want` at position `pos`.
/// Tokens come in position order, so the scan stops past `pos`.
fn at_position(toks: &[Span], from: usize, pos: u32, want: &[u8]) -> Option<usize> {
    toks[from..]
        .iter()
        .take_while(|t| t.pos <= pos)
        .position(|t| t.pos == pos && t.token == want)
        .map(|j| from + j)
}

/// The phrase's distinct tokens (dedup for scoring — a repeated word
/// must not be counted twice in the BM25 sum).
pub(crate) fn distinct_tokens(toks: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut d = toks.to_vec();
    d.sort();
    d.dedup();
    d
}

/// Whether `id`'s positions place `toks` consecutively and in order at
/// least once — the same question [`phrase_starts`] answers, without
/// building any of the answer.
///
/// Allocation-free on purpose: `Positions::get` decodes a blob into a
/// fresh `Vec` once per candidate document per token, and walking the
/// bytes in place removes that. Worth a measured 6.2% of phrase p95.
///
/// The claim this comment used to make — that a profile put 87% of query
/// time in the allocator — was wrong. That profile had caught the shard
/// tearing down, where freeing a million positional blobs does dominate.
/// The real query profile puts the whole phrase check at a few percent.
///
/// Re-walking a later token's blob per candidate start looks quadratic
/// and is not, in the shape that matters: a blob holds ONE document's
/// occurrences of ONE token, which is almost always one or two. The scan
/// short-circuits on the first occurrence found.
fn phrase_occurs(pos: &Positions, toks: &[Vec<u8>], id: u32) -> bool {
    let Some(first) = pos.blob(&toks[0], id) else {
        return false;
    };
    walk(first).any(|start| {
        toks.iter()
            .enumerate()
            .skip(1)
            .all(|(i, t)| pos.blob(t, id).is_some_and(|b| walk(b).any(|p| p == start + i as u32)))
    })
}

/// Where in `id`'s token stream `toks` occur consecutively and in order.
/// Shift each token's offsets left by its phrase index and intersect: a
/// surviving offset is where one occurrence begins. Empty = no
/// occurrence, which is also what a scoped query filters further.
fn phrase_starts(pos: &Positions, toks: &[Vec<u8>], id: u32) -> HashSet<u32> {
    let Some(first) = pos.get(&toks[0], id) else {
        return HashSet::new();
    };
    let mut starts: HashSet<u32> = first.into_iter().collect();
    for (i, t) in toks.iter().enumerate().skip(1) {
        let Some(offs) = pos.get(t, id) else {
            return HashSet::new();
        };
        let shifted: HashSet<u32> = offs.iter().filter_map(|&p| p.checked_sub(i as u32)).collect();
        starts.retain(|s| shifted.contains(s));
        if starts.is_empty() {
            return starts;
        }
    }
    starts
}
