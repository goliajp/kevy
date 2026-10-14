//! A document's terms as the index stores them: weighted frequencies,
//! lengths and positions, all from one analysis of its fields.

use std::collections::HashMap;

use super::IndexedField;
use crate::token::{Mode, analyze};

/// Weighted term frequencies across a document's fields, plus its
/// unweighted length in tokens.
///
/// A weight multiplies the field's raw counts and the result is rounded
/// up rather than truncated: a term that occurs once in a weight-0.5
/// field still occurred, and rounding it to zero would delete a match
/// rather than de-emphasise it.
pub(super) fn weighted_tf(fields: &[IndexedField], mode: Mode) -> (HashMap<Vec<u8>, u32>, u32) {
    let (per_field, lens) = field_tf(fields, mode);
    (merged(per_field), total(&lens))
}

/// One document's weighted term frequencies **kept per field**, plus each
/// field's unweighted length in tokens.
///
/// This is the shape the per-field channel stores and the merged postings
/// are the sum of; deriving both from one call is what guarantees the
/// scoped and unscoped paths agree on what a field contributed.
pub(super) fn field_tf(
    fields: &[IndexedField],
    mode: Mode,
) -> (Vec<HashMap<Vec<u8>, u32>>, Vec<u32>) {
    let mut per_field = Vec::with_capacity(fields.len());
    let mut lens = Vec::with_capacity(fields.len());
    for (text, weight) in fields {
        let (mut tf, len) = tf_of(text, mode);
        lens.push(len);
        if *weight != 1.0 {
            for n in tf.values_mut() {
                *n = (f64::from(*n) * f64::from(*weight)).ceil().max(1.0) as u32;
            }
        }
        per_field.push(tf);
    }
    (per_field, lens)
}

/// Fold a per-field breakdown back into the merged frequencies the ranking
/// postings store, keeping the breakdown (the per-field channel reads it).
pub(super) fn merge_field_tf(per_field: &[HashMap<Vec<u8>, u32>]) -> HashMap<Vec<u8>, u32> {
    let mut out: HashMap<Vec<u8>, u32> = HashMap::new();
    for m in per_field {
        for (t, v) in m {
            let slot = out.entry(t.clone()).or_insert(0);
            *slot = slot.saturating_add(*v);
        }
    }
    out
}

/// [`merge_field_tf`] when nothing else needs the breakdown: the first
/// field's map takes the others in, and a single field is its own merge.
pub(super) fn merged(per_field: Vec<HashMap<Vec<u8>, u32>>) -> HashMap<Vec<u8>, u32> {
    let mut it = per_field.into_iter();
    let mut out = it.next().unwrap_or_default();
    for m in it {
        for (t, v) in m {
            let slot = out.entry(t).or_insert(0);
            *slot = slot.saturating_add(v);
        }
    }
    out
}

/// A document's length: its fields' lengths summed.
pub(super) fn total(lens: &[u32]) -> u32 {
    lens.iter().fold(0u32, |a, &b| a.saturating_add(b))
}

/// A field's term frequencies and its length: the positioned tokens only,
/// so a character stored beside the bigrams adds a term but no length.
fn tf_of(text: &[u8], mode: Mode) -> (HashMap<Vec<u8>, u32>, u32) {
    let mut tf: HashMap<Vec<u8>, u32> = HashMap::new();
    let mut len = 0u32;
    analyze(text, mode, |t| {
        len += u32::from(t.positioned);
        match tf.get_mut(t.text) {
            Some(n) => *n += 1,
            None => {
                tf.insert(t.text.to_vec(), 1);
            }
        }
    });
    (tf, len)
}

/// Each token's ascending offsets within the document's concatenated
/// fields (field order). Positions are **unweighted** physical ordinals
/// — like `dl`, they describe where the text is, not how it is scored —
/// so a weight-3 title still advances the offset one per token.
pub(super) fn token_offsets(fields: &[IndexedField], mode: Mode) -> HashMap<Vec<u8>, Vec<u32>> {
    let mut out: HashMap<Vec<u8>, Vec<u32>> = HashMap::new();
    let mut base = 0u32;
    for (text, _weight) in fields {
        base += analyze(text, mode, |t| match out.get_mut(t.text) {
            Some(offs) => offs.push(base + t.slot),
            None => {
                out.insert(t.text.to_vec(), vec![base + t.slot]);
            }
        });
    }
    out
}
