//! The pruned scoped path against the full walk it replaced.

use super::*;

fn next(s: &mut u64) -> u64 {
    *s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    *s >> 33
}

fn text(seed: &mut u64, words: usize) -> Vec<u8> {
    const VOCAB: [&str; 12] =
        ["a", "b", "c", "d", "e", "f", "g", "h", "rare", "zeta", "omega", "kappa"];
    // skewed: the first words are far commoner than the last
    let w: Vec<&str> =
        (0..words).map(|_| VOCAB[(next(seed) % 12).min(next(seed) % 12) as usize]).collect();
    w.join(" ").into_bytes()
}

/// Every query, field subset and page size: the same documents in the
/// same order with the same scores, up to float summation order, as the
/// unpruned walk over every candidate.
#[test]
fn the_scoped_walk_finds_what_the_full_walk_finds() {
    let mut seed = 21;
    let mut s = TextSegment::with_shape(SegmentShape::default().with_fields(3));
    for round in 0..3 {
        for i in 0..400u32 {
            let n0 = 1 + (next(&mut seed) % 3) as usize;
            let n2 = 1 + (next(&mut seed) % 30) as usize;
            let fields =
                [(text(&mut seed, n0), 2.0), (text(&mut seed, 5), 1.0), (text(&mut seed, n2), 1.0)];
            s.apply_fields(format!("d{i}").as_bytes(), Some(&fields));
        }
        for i in (0..400u32).filter(|i| (i + round) % 3 == 0) {
            s.apply_fields(format!("d{i}").as_bytes(), None);
        }
        compare_all(&s, &mut seed);
    }
}

fn compare_all(s: &TextSegment, seed: &mut u64) {
    let subsets: [&[usize]; 7] = [&[0], &[1], &[2], &[0, 1], &[0, 2], &[1, 2], &[0, 1, 2]];
    for _ in 0..30 {
        let words = 1 + (next(seed) % 3) as usize;
        let q = text(seed, words);
        for want in subsets {
            for limit in [1, 3, 10, 50] {
                let got = s.matches_scoped(&q, limit, None, want);
                let (n_docs, avgdl) = s.scope_stats(None, want);
                let sc = segment_scope::Scope { stats: None, n_docs, avgdl, want };
                let mut toks = crate::token::tokenize(&q);
                toks.sort();
                toks.dedup();
                let mut all = std::collections::HashMap::new();
                for t in &toks {
                    s.add_term(t, &mut all, &sc);
                }
                let want_hits = s.select_top(&all, limit, &[], None, None);
                same_page(&got, &want_hits, &q, want, limit);
            }
        }
    }
}

/// Equal scores within float noise, and equal keys wherever the scores
/// are not within that noise of each other.
fn same_page(got: &[TextMatch], want: &[TextMatch], q: &[u8], fields: &[usize], limit: usize) {
    let what = format!("{:?} in {fields:?} top {limit}", String::from_utf8_lossy(q));
    assert_eq!(got.len(), want.len(), "{what}");
    for (g, w) in got.iter().zip(want) {
        assert!(
            (g.score - w.score).abs() <= 1e-9 * w.score.abs().max(1.0),
            "{what}: {} vs {}",
            g.score,
            w.score
        );
    }
    let tied = |hits: &[TextMatch], i: usize| {
        hits.iter().filter(|h| (h.score - hits[i].score).abs() <= 1e-9).count() > 1
    };
    for i in 0..want.len() {
        if !tied(want, i) {
            assert_eq!(got[i].key, want[i].key, "{what} at {i}");
        }
    }
}

/// A document met late in one field may still win on its frequency in
/// another: the bound for documents not yet met adds every field's next
/// bucket, or the document holding the term once in each field is cut off
/// behind the longer one holding it twice in one.
#[test]
fn a_document_split_across_fields_is_not_cut_off() {
    let mut s = TextSegment::with_shape(SegmentShape::default().with_fields(2));
    // "both" holds the term twice in one field and is one token longer
    // than "split"; long filler documents make both short enough to
    // score above what one field's next bucket alone would allow
    s.apply_fields(b"both", Some(&[(b"rust rust".to_vec(), 1.0), (b"other".to_vec(), 1.0)]));
    s.apply_fields(b"split", Some(&[(b"rust".to_vec(), 1.0), (b"rust".to_vec(), 1.0)]));
    let long = vec!["filler"; 30].join(" ").into_bytes();
    for i in 0..20 {
        let filler = [(b"more".to_vec(), 1.0), (long.clone(), 1.0)];
        s.apply_fields(format!("pad{i}").as_bytes(), Some(&filler));
    }
    let hits = s.matches_query_with(b"rust", 1, QueryOpts::default().with_fields(&[0, 1]));
    assert_eq!(hits[0].key, b"split");
}
