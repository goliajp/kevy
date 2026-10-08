//! Per-field term frequencies — the side-channel that makes `IN <field…>`
//! a *field-scoped BM25* rather than a post-filter over merged scores.
//!
//! The ranking postings in [`crate::buckets`] store one term frequency
//! per (token, document): the sum of what each weighted field
//! contributed. That sum is the right thing to rank a whole document by,
//! but it cannot answer "how well does the **title** match", because the
//! title's contribution is no longer separable and the length
//! normalisation divides by the whole document.
//!
//! So this channel stores the *breakdown* the merged frequency is the sum
//! of: for every token, one impact-bucketed posting list per field that
//! holds it (the same [`Buckets`] the merged postings use), keyed by the
//! already-weighted per-field frequency and the document's length in that
//! field, plus the per-field token counts and corpus totals a field-scoped
//! length normalisation needs. Storing the weighted (not raw) frequencies
//! is what keeps the two paths from drifting — summing over every field
//! reproduces the merged posting exactly, weights as they were at index
//! time. Bucketing by impact is what lets a query scoped to one field stop
//! early the way an unscoped one does.
//!
//! It is present only on a multi-field segment: with one field the
//! per-field numbers *are* the merged ones, so a single-field index pays
//! nothing. Like [`crate::positions`], it hangs off the hot path — an
//! unscoped query never touches it.

use std::collections::HashMap;

use crate::buckets::Buckets;

/// One token's lists, by field ascending; a field without the token has
/// none.
type FieldLists = Vec<(u8, Buckets)>;

/// The per-field side-channel of a multi-field segment.
#[derive(Debug)]
pub(crate) struct FieldStats {
    /// How many fields the index declares — the stride of
    /// [`FieldStats::doc_len`].
    n: usize,
    /// token → its posting list in each field that holds it.
    lists: HashMap<Vec<u8>, FieldLists>,
    /// The token and list term of [`FieldStats::approx_bytes`], kept by
    /// delta.
    list_bytes: u64,
    /// Per-field corpus token totals, for a field-scoped average length.
    total_len: Vec<u64>,
    /// id → per-field token counts, flat with stride `n` so a document
    /// costs no allocation of its own.
    doc_len: Vec<u32>,
}

/// A token's key and map slot, as the merged postings count it.
fn token_bytes(t: &[u8]) -> u64 {
    t.len() as u64 + 48
}

/// One field's entry in a token's lists, plus 30 a posting once the list
/// holds two (the merged postings' figure for the same structure).
fn list_bytes(list: &Buckets) -> u64 {
    std::mem::size_of::<(u8, Buckets)>() as u64 + list.index_len() * 30
}

impl FieldStats {
    pub(crate) fn new(n: usize) -> Self {
        Self { n, lists: HashMap::new(), list_bytes: 0, total_len: vec![0; n], doc_len: Vec::new() }
    }

    /// Record `id`'s weighted per-field frequencies for `token`. The
    /// document's per-field lengths must already be set.
    pub(crate) fn set(&mut self, token: &[u8], id: u32, per_field: &[u32]) {
        let base = id as usize * self.n;
        let lists = match self.lists.get_mut(token) {
            Some(l) => l,
            None => {
                self.list_bytes += token_bytes(token);
                self.lists.entry(token.to_vec()).or_default()
            }
        };
        for (f, &tf) in per_field.iter().enumerate().filter(|(_, tf)| **tf > 0) {
            let dl = self.doc_len.get(base + f).copied().unwrap_or(0);
            match lists.binary_search_by_key(&(f as u8), |(g, _)| *g) {
                Ok(i) => {
                    self.list_bytes -= list_bytes(&lists[i].1);
                    lists[i].1.insert(tf, dl, id);
                    self.list_bytes += list_bytes(&lists[i].1);
                }
                Err(i) => {
                    lists.insert(i, (f as u8, Buckets::new_one(tf, dl, id)));
                    self.list_bytes += list_bytes(&lists[i].1);
                }
            }
        }
    }

    /// Drop `id` from `token`, removing a field's list once its last
    /// document is gone and the token once its last list is.
    pub(crate) fn remove(&mut self, token: &[u8], id: u32) {
        let Some(lists) = self.lists.get_mut(token) else { return };
        for (_, list) in lists.iter_mut() {
            if list.get(id).is_some() {
                self.list_bytes -= list_bytes(list);
                list.remove(0, 0, id);
                self.list_bytes += if list.is_empty() { 0 } else { list_bytes(list) };
            }
        }
        lists.retain(|(_, list)| !list.is_empty());
        if lists.is_empty() {
            self.lists.remove(token);
            self.list_bytes -= token_bytes(token);
        }
    }

    /// Record `id`'s per-field token counts, growing the flat table as
    /// ids are handed out and correcting the corpus totals when a slot is
    /// reused.
    pub(crate) fn set_doc_len(&mut self, id: u32, per_field: &[u32]) {
        let base = id as usize * self.n;
        if self.doc_len.len() < base + self.n {
            self.doc_len.resize(base + self.n, 0);
        }
        for f in 0..self.n {
            let old = self.doc_len[base + f];
            let new = per_field.get(f).copied().unwrap_or(0);
            self.total_len[f] = self.total_len[f] - u64::from(old) + u64::from(new);
            self.doc_len[base + f] = new;
        }
    }

    /// Forget `id`'s lengths — the withdrawal counterpart of
    /// [`FieldStats::set_doc_len`].
    pub(crate) fn clear_doc_len(&mut self, id: u32) {
        self.set_doc_len(id, &[]);
    }

    /// `token`'s posting list in field `f`.
    pub(crate) fn field_list(&self, token: &[u8], f: usize) -> Option<&Buckets> {
        let lists = self.lists.get(token)?;
        let i = lists.binary_search_by_key(&(f as u8), |(g, _)| *g).ok()?;
        Some(&lists[i].1)
    }

    /// Every document holding `token` in at least one of the `want`
    /// fields, with the summed weighted frequency **over those fields**;
    /// a document holding it in two of them appears once.
    pub(crate) fn docs_in(&self, token: &[u8], want: &[usize]) -> Vec<(u32, u32)> {
        let lists: Vec<&Buckets> = want.iter().filter_map(|&f| self.field_list(token, f)).collect();
        if let [one] = lists[..] {
            return one.each().collect();
        }
        let mut sum: HashMap<u32, u32> = HashMap::new();
        for list in lists {
            for (id, tf) in list.each() {
                *sum.entry(id).or_insert(0) += tf;
            }
        }
        sum.into_iter().collect()
    }

    /// `id`'s summed frequency of `token` over the `want` fields.
    pub(crate) fn tf_in(&self, token: &[u8], id: u32, want: &[usize]) -> u32 {
        want.iter().filter_map(|&f| self.field_list(token, f)?.get(id)).sum()
    }

    /// How many documents hold `token` in at least one of the `want`
    /// fields. One field is its list's length; several walk all but the
    /// longest list and look each document up in the longest.
    pub(crate) fn df_in(&self, token: &[u8], want: &[usize]) -> usize {
        let mut lists: Vec<&Buckets> =
            want.iter().filter_map(|&f| self.field_list(token, f)).collect();
        lists.sort_by_key(|l| std::cmp::Reverse(l.len()));
        let Some((longest, rest)) = lists.split_first() else { return 0 };
        let mut extra: std::collections::HashSet<u32> = std::collections::HashSet::new();
        for (k, list) in rest.iter().enumerate() {
            for (id, _) in list.each() {
                if longest.get(id).is_none() && !rest[..k].iter().any(|l| l.get(id).is_some()) {
                    extra.insert(id);
                }
            }
        }
        longest.len() + extra.len()
    }

    /// `id`'s length over the `want` fields — the denominator a
    /// field-scoped BM25 normalises by.
    pub(crate) fn doc_len_in(&self, id: u32, want: &[usize]) -> u32 {
        let base = id as usize * self.n;
        want.iter().map(|&f| self.doc_len.get(base + f).copied().unwrap_or(0)).sum()
    }

    /// Corpus token total over the `want` fields, for their average
    /// document length.
    pub(crate) fn total_len_in(&self, want: &[usize]) -> u64 {
        want.iter().map(|&f| self.total_len.get(f).copied().unwrap_or(0)).sum()
    }

    /// `id`'s per-field lengths, for turning a concatenated token offset
    /// into "which field is this in" (field-scoped phrase queries).
    pub(crate) fn doc_lens(&self, id: u32) -> Vec<u32> {
        let base = id as usize * self.n;
        (0..self.n).map(|f| self.doc_len.get(base + f).copied().unwrap_or(0)).collect()
    }

    /// How many fields the segment indexes.
    pub(crate) fn arity(&self) -> usize {
        self.n
    }

    /// Approximate heap bytes — the per-field term of the memory formula.
    /// O(1): the list term is kept by delta and the flat tables charge by
    /// capacity.
    pub(crate) fn approx_bytes(&self) -> u64 {
        self.list_bytes
            + (self.doc_len.capacity() as u64) * 4
            + (self.total_len.capacity() as u64) * 8
    }

    /// The walking reference for the invariant test.
    #[cfg(test)]
    pub(crate) fn recompute_bytes(&self) -> u64 {
        let lists: u64 = self
            .lists
            .iter()
            .map(|(t, ls)| token_bytes(t) + ls.iter().map(|(_, l)| list_bytes(l)).sum::<u64>())
            .sum();
        lists + (self.doc_len.capacity() as u64) * 4 + (self.total_len.capacity() as u64) * 8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_walk_sums_only_wanted_fields() {
        let mut fs = FieldStats::new(3);
        // doc 1: token in fields 0 and 2; doc 2: field 1 only.
        fs.set(b"rust", 1, &[3, 0, 1]);
        fs.set(b"rust", 2, &[0, 5, 0]);

        let mut all = fs.docs_in(b"rust", &[0, 1, 2]);
        all.sort_unstable();
        assert_eq!(all, vec![(1, 4), (2, 5)], "every field = the merged tf");

        assert_eq!(fs.docs_in(b"rust", &[0]), vec![(1, 3)], "doc 2 has none in f0");
        assert_eq!(fs.docs_in(b"rust", &[1]), vec![(2, 5)]);
        let mut both = fs.docs_in(b"rust", &[0, 2]);
        both.sort_unstable();
        assert_eq!(both, vec![(1, 4)], "one document, counted once");
        assert!(fs.docs_in(b"absent", &[0]).is_empty());
    }

    /// The per-field entry the sizing in docs/text-search.md counts.
    #[test]
    fn a_field_entry_is_the_documented_size() {
        assert_eq!(std::mem::size_of::<(u8, Buckets)>(), 24);
    }

    #[test]
    fn lengths_track_reuse_of_an_id_slot() {
        let mut fs = FieldStats::new(2);
        fs.set_doc_len(0, &[10, 4]);
        fs.set_doc_len(1, &[2, 2]);
        assert_eq!(fs.total_len_in(&[0, 1]), 18);
        assert_eq!(fs.doc_len_in(0, &[0]), 10);
        assert_eq!(fs.doc_len_in(0, &[1]), 4);
        assert_eq!(fs.doc_lens(1), vec![2, 2]);

        // The id is freed and handed to a shorter document.
        fs.clear_doc_len(0);
        assert_eq!(fs.total_len_in(&[0, 1]), 4, "totals drop with the document");
        fs.set_doc_len(0, &[1, 1]);
        assert_eq!(fs.total_len_in(&[0, 1]), 6, "no double counting on reuse");
    }

    #[test]
    fn removing_the_last_document_drops_the_token() {
        let mut fs = FieldStats::new(2);
        fs.set(b"a", 1, &[1, 0]);
        fs.set(b"a", 2, &[0, 1]);
        fs.remove(b"a", 1);
        assert_eq!(fs.docs_in(b"a", &[0, 1]), vec![(2, 1)]);
        assert_eq!(fs.approx_bytes(), fs.recompute_bytes());
        fs.remove(b"a", 2);
        assert!(fs.docs_in(b"a", &[0, 1]).is_empty());
        assert!(!fs.lists.contains_key(&b"a"[..]), "empty token dropped");
    }
}
