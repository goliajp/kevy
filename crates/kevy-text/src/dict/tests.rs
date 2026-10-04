use std::collections::BTreeSet;

use super::*;
use crate::edit::edit_within;

fn next(s: &mut u64) -> u64 {
    *s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    *s >> 33
}

fn words(seed: &mut u64, n: usize, alphabet: &[u8]) -> Vec<Vec<u8>> {
    (0..n)
        .map(|_| {
            let len = (next(seed) % 7) as usize;
            (0..len).map(|_| alphabet[(next(seed) as usize) % alphabet.len()]).collect()
        })
        .collect()
}

/// A dictionary holding `ws` (some twice) across several runs and a
/// pending tail, and the distinct terms it should answer for.
fn filled(ws: &[Vec<u8>]) -> (Runs, Vec<Vec<u8>>) {
    let mut d = Dict::default();
    // settled in batches, so the terms spread over several runs
    for (k, w) in ws.iter().chain(ws.iter().step_by(7)).enumerate() {
        d.insert(w);
        if k % 32 == 31 {
            d.runs().settle();
        }
    }
    let mut d = d.0.into_inner().expect("not poisoned");
    d.settle();
    for run in &d.runs {
        assert!(
            (1..run.len()).all(|i| run.term(i - 1) < run.term(i)),
            "a run holds a term twice or out of order"
        );
    }
    let all: BTreeSet<Vec<u8>> = ws.iter().cloned().collect();
    (d, all.into_iter().collect())
}

/// The seeking walk over every run finds exactly what checking every
/// term finds.
#[test]
fn within_matches_checking_every_term() {
    let mut seed = 3;
    for alphabet in [&b"ab"[..], b"abcd", &[0x00, 0x01, 0xfe, 0xff]] {
        for n in [5, 31, 32, 33, 300] {
            let (d, all) = filled(&words(&mut seed, n, alphabet));
            for q in words(&mut seed, 8, alphabet) {
                for budget in 0..=2 {
                    let want: Vec<&[u8]> = all
                        .iter()
                        .map(Vec::as_slice)
                        .filter(|t| edit_within(&q, t, budget).is_some())
                        .collect();
                    assert_eq!(d.within(&q, budget), want, "{q:?} budget {budget} n {n}");
                }
            }
        }
    }
}

#[test]
fn prefixed_matches_checking_every_term() {
    let mut seed = 5;
    for alphabet in [&b"abc"[..], &[0x00, 0x7f, 0xff]] {
        let (d, all) = filled(&words(&mut seed, 400, alphabet));
        for p in words(&mut seed, 20, alphabet) {
            let want: Vec<&[u8]> =
                all.iter().map(Vec::as_slice).filter(|t| t.starts_with(&p)).collect();
            assert_eq!(d.prefixed(&p), want, "{p:?}");
        }
    }
}

/// Runs halve in size down the list, so a term is copied O(log n)
/// times; every insert is still stored.
#[test]
fn runs_stay_geometric() {
    let mut d = Dict::default();
    for i in 0..10_000u32 {
        d.insert(&i.to_be_bytes());
        let d = d.runs();
        d.settle();
        for pair in d.runs.windows(2) {
            assert!(pair[0].len() > 2 * pair[1].len(), "{} then {}", pair[0].len(), pair[1].len());
        }
    }
    let d = d.runs();
    let held: usize = d.runs.iter().map(Run::len).sum::<usize>() + d.pending.len();
    assert_eq!(held, 10_000);
    assert!(d.runs.len() <= 10);
}

#[test]
fn a_rebuild_holds_exactly_what_it_is_given() {
    let mut d = Dict::default();
    for w in [&b"rust"[..], b"rusty", b"trust"] {
        d.insert(w);
    }
    for _ in 0..=DEAD_FLOOR {
        d.remove();
    }
    assert!(d.wants_rebuild());
    d.rebuild([&b"rusty"[..]].into_iter());
    assert!(!d.wants_rebuild());
    assert_eq!(d.prefixed(b"", |_| true).iter().collect::<Vec<_>>(), [&b"rusty"[..]]);
    assert_eq!(d.within(b"rust", 1, |_| true).iter().collect::<Vec<_>>(), [&b"rusty"[..]]);
}

#[test]
fn the_successor_carries_past_ff() {
    assert_eq!(successor(b"ab"), Some(b"ac".to_vec()));
    assert_eq!(successor(&[b'a', 0xff, 0xff]), Some(b"b".to_vec()));
    assert_eq!(successor(&[0xff]), None);
}

/// Terms of every length up to 40 bytes, merged many times over: those
/// that move as a fixed 16-byte step and those too long or too close to
/// unread bytes for one.
#[test]
fn merging_keeps_terms_of_every_length_intact() {
    let mut seed = 17;
    let ws: Vec<Vec<u8>> = (0..3000)
        .map(|_| {
            let len = (next(&mut seed) % 41) as usize;
            (0..len).map(|_| b'a' + (next(&mut seed) % 3) as u8).collect()
        })
        .collect();
    let (d, all) = filled(&ws);
    let want: Vec<&[u8]> = all.iter().map(Vec::as_slice).collect();
    assert_eq!(d.prefixed(b""), want);
    assert!(d.runs.len() > 1);
}

/// A reader settles whatever was appended, down to a single term.
#[test]
fn one_appended_term_is_found() {
    let mut d = Dict::default();
    d.insert(b"rust");
    assert_eq!(d.prefixed(b"ru", |_| true).iter().collect::<Vec<_>>(), [&b"rust"[..]]);
    d.insert(b"rusty");
    assert_eq!(d.within(b"rusty", 0, |_| true).iter().collect::<Vec<_>>(), [&b"rusty"[..]]);
}

/// A rebuild waits until the withdrawn are most of what is stored.
#[test]
fn a_few_withdrawals_do_not_rebuild() {
    let mut d = Dict::default();
    for i in 0..100u32 {
        d.insert(&i.to_be_bytes());
    }
    for _ in 0..40 {
        d.remove();
    }
    assert!(!d.wants_rebuild());
    for _ in 0..11 {
        d.remove();
    }
    assert!(d.wants_rebuild());
}
