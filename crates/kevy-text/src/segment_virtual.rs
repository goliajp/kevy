//! One-character CJK query terms over the hot index.
//!
//! A hot index stores the bigrams and the last character of each run, not
//! every character: storing every character would double a CJK index and
//! its write cost. Every occurrence of a character still begins exactly
//! one stored term — the bigram it opens, or the character itself at the
//! end of a run — so a one-character query term stands for the stored
//! terms it begins. Summing their frequencies per document gives the
//! character's own frequency, and the documents holding any of them are
//! the documents holding it: the same numbers a stored per-character
//! posting would give, which is what a frozen bucket holds.

use std::ops::Deref;

use super::{Buckets, IndexedField, TextSegment};
use crate::buckets::IdMap;
use crate::fields::FieldStats;
use crate::token::{Mode, analyze};
use crate::unicode::is_char_term;

/// A posting list: stored, or merged for a one-character term.
#[derive(Debug)]
pub(crate) enum ListRef<'a> {
    Stored(&'a Buckets),
    Merged(Buckets),
}

impl Deref for ListRef<'_> {
    type Target = Buckets;

    fn deref(&self) -> &Buckets {
        match self {
            ListRef::Stored(b) => b,
            ListRef::Merged(b) => b,
        }
    }
}

/// Fold `lists` into one: a document's frequency is the sum of its
/// frequencies in them. `dl` gives the length a merged posting is banded
/// by. One list is borrowed as it is.
fn merge<'a>(
    mut lists: impl Iterator<Item = &'a Buckets>,
    dl: impl Fn(u32) -> u32,
) -> Option<ListRef<'a>> {
    let first = lists.next()?;
    let Some(second) = lists.next() else {
        return Some(ListRef::Stored(first));
    };
    let mut tf: IdMap<u32> = IdMap::default();
    for list in [first, second].into_iter().chain(lists) {
        for (id, n) in list.each() {
            *tf.entry(id).or_insert(0) += n;
        }
    }
    let mut out = Buckets::default();
    for (id, n) in tf {
        out.insert(n, dl(id), id);
    }
    Some(ListRef::Merged(out))
}

impl TextSegment {
    /// The posting list a query term reads: its stored list, or for one
    /// CJK character the merge of every stored term it begins.
    pub(crate) fn list(&self, t: &[u8]) -> Option<ListRef<'_>> {
        if !is_char_term(t) {
            return self.postings.get(t).map(ListRef::Stored);
        }
        let terms = self.expand_prefix(t);
        merge(terms.iter().filter_map(|e| self.postings.get(e)), |id| self.id_dl[id as usize])
    }

    /// [`Self::list`] in each of the `want` fields that holds the term.
    pub(crate) fn field_lists<'s>(
        &'s self,
        fs: &'s FieldStats,
        t: &[u8],
        want: &[usize],
    ) -> Vec<ListRef<'s>> {
        if !is_char_term(t) {
            return want.iter().filter_map(|&f| fs.field_list(t, f)).map(ListRef::Stored).collect();
        }
        let terms = self.expand_prefix(t);
        want.iter()
            .filter_map(|&f| {
                let dl = |id: u32| fs.doc_len_in(id, &[f]);
                merge(terms.iter().filter_map(|e| fs.field_list(e, f)), dl)
            })
            .collect()
    }

    /// Every document holding `t` in one of the `want` fields, with its
    /// summed frequency over them.
    pub(crate) fn docs_in(&self, fs: &FieldStats, t: &[u8], want: &[usize]) -> Vec<(u32, u32)> {
        if !is_char_term(t) {
            return fs.docs_in(t, want);
        }
        let mut sum: IdMap<u32> = IdMap::default();
        for list in self.field_lists(fs, t, want) {
            for (id, n) in list.each() {
                *sum.entry(id).or_insert(0) += n;
            }
        }
        sum.into_iter().collect()
    }

    /// How many documents hold `t`, in the `want` fields when scoped.
    pub(crate) fn df_of(&self, t: &[u8], want: &[usize]) -> usize {
        match self.fields.as_ref() {
            Some(fs) if !want.is_empty() => {
                if is_char_term(t) {
                    self.docs_in(fs, t, want).len()
                } else {
                    fs.df_in(t, want)
                }
            }
            _ => self.list(t).map_or(0, |l| l.len()),
        }
    }
}

impl TextSegment {
    fn fields_of(&self, id: u32) -> Option<&[IndexedField]> {
        let key = self.id_key.get(id as usize)?.as_ref()?;
        Some(&self.docs.get(key.as_slice())?.2)
    }

    /// How many positions each of `id`'s fields takes, in field order.
    pub(crate) fn field_slots(&self, id: u32) -> Vec<u32> {
        self.fields_of(id)
            .map(|fields| fields.iter().map(|(t, _)| analyze(t, Mode::Index, |_| {})).collect())
            .unwrap_or_default()
    }

    /// Whether `id`'s text holds `toks` on consecutive positions (inside
    /// one of the `want` fields when scoped), read from the text itself:
    /// the check for a phrase holding a one-character CJK token, which
    /// has no stored positions.
    pub(crate) fn phrase_in_text(&self, id: u32, toks: &[Vec<u8>], want: &[usize]) -> bool {
        let Some(fields) = self.fields_of(id) else { return false };
        let mut found: Vec<(u32, Vec<u8>)> = Vec::new();
        let mut slots = Vec::with_capacity(fields.len());
        let mut base = 0u32;
        for (text, _) in fields {
            let n = analyze(text, Mode::Full, |t| {
                if toks.iter().any(|w| w.as_slice() == t.text) {
                    found.push((base + t.slot, t.text.to_vec()));
                }
            });
            slots.push(n);
            base += n;
        }
        let len = toks.len() as u32;
        found.iter().any(|(start, first)| {
            *first == toks[0]
                && toks
                    .iter()
                    .enumerate()
                    .skip(1)
                    .all(|(k, w)| found.iter().any(|(s, t)| *s == start + k as u32 && t == w))
                && (want.is_empty() || in_scope(&slots, *start, len, want))
        })
    }
}

/// Whether a phrase occupying `[start, start + len)` of a document's
/// positions lies entirely inside one of the `want` fields, given each
/// field's position count.
///
/// Positions run over the concatenated fields, so a field is a contiguous
/// range of them: a scoped phrase must fall within a single wanted field's
/// range, which also rejects a "phrase" that only reads as adjacent
/// because one field's last token abuts the next field's first.
pub(crate) fn in_scope(slots: &[u32], start: u32, len: u32, want: &[usize]) -> bool {
    let mut base = 0u32;
    for (f, &n) in slots.iter().enumerate() {
        if want.contains(&f) && start >= base && start + len <= base + n {
            return true;
        }
        base += n;
    }
    false
}
