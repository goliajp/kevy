//! Every operation against a `BTreeMap` reference, over index patterns
//! that stress chunk edges, chunk creation and removal, and the top of the
//! index space.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::SparseArray;
use crate::dir::Pos;

/// xorshift64*: deterministic, no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

const TOP: u64 = u64::MAX - 1;

/// Whether two chunk bodies share one copy-on-write box.
fn same_shared<V>(a: &crate::body::Body<V>, b: &crate::body::Body<V>) -> bool {
    use crate::body::Body::Many;
    matches!((a, b), (Many(x), Many(y)) if alloc::sync::Arc::ptr_eq(x, y))
}

/// `a.range(lo, hi)` collected, cut one item past everything `a` holds: a
/// walk that cannot stop fails the comparison instead of filling memory.
fn read<V: Copy>(a: &SparseArray<V>, lo: u64, hi: u64) -> Vec<(u64, V)> {
    a.range(lo, hi).take(a.count() as usize + 1).map(|(i, v)| (i, *v)).collect()
}

/// [`read`], descending.
fn read_rev<V: Copy>(a: &SparseArray<V>, lo: u64, hi: u64) -> Vec<(u64, V)> {
    a.range(lo, hi).rev().take(a.count() as usize + 1).map(|(i, v)| (i, *v)).collect()
}

/// An index from one of the patterns.
fn index(r: &mut Rng, pattern: u64) -> u64 {
    match pattern {
        0 => r.below(700),
        1 => (r.below(40) * 256).wrapping_add(r.below(5)).wrapping_sub(2).min(TOP),
        2 => r.below(u64::MAX),
        3 => TOP - r.below(600),
        _ => r.below(3) * 1_000_000_007 + r.below(300),
    }
}

fn check<V: Copy + PartialEq + core::fmt::Debug>(a: &SparseArray<V>, m: &BTreeMap<u64, V>) {
    assert_eq!(a.count(), m.len() as u64);
    assert_eq!(a.len(), m.keys().next_back().map_or(0, |k| k + 1));
    assert_eq!(read(a, 0, TOP), m.iter().map(|(k, v)| (*k, *v)).collect::<Vec<_>>());
    let blocks =
        a.dir.checked().iter().filter(|c| matches!(c.body, crate::body::Body::Many(_))).count();
    assert_eq!(a.blocks(), blocks, "the block count");
}

/// `lo..=hi` read from both ends at once, in a random interleaving.
fn interleaved(a: &SparseArray<u64>, lo: u64, hi: u64, r: &mut Rng) -> Vec<(u64, u64)> {
    let mut it = a.range(lo, hi);
    let (mut front, mut back) = (Vec::new(), Vec::new());
    for _ in 0..=a.count() {
        let item = if r.below(2) == 0 {
            it.next().map(|x| (0, x))
        } else {
            it.next_back().map(|x| (1, x))
        };
        match item {
            Some((0, (i, v))) => front.push((i, *v)),
            Some((_, (i, v))) => back.push((i, *v)),
            None => {
                assert_eq!(it.next(), None, "fused");
                front.extend(back.into_iter().rev());
                return front;
            }
        }
    }
    panic!("a walk over {} values did not stop", a.count());
}

#[test]
fn matches_a_btreemap_under_random_operations() {
    for seed in 1..=40u64 {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let pattern = seed % 5;
        let (mut a, mut m) = (SparseArray::new(), BTreeMap::new());
        for step in 0..3000u64 {
            let i = index(&mut r, pattern);
            match r.below(10) {
                0..=4 => assert_eq!(a.insert(i, step), m.insert(i, step)),
                5..=6 => assert_eq!(a.remove(i), m.remove(&i)),
                7 => assert_eq!(a.get(i), m.get(&i)),
                8 => {
                    let j = index(&mut r, pattern);
                    let want: Vec<_> =
                        m.range(i.min(j)..=i.max(j)).map(|(k, v)| (*k, *v)).collect();
                    assert_eq!(interleaved(&a, i.min(j), i.max(j), &mut r), want);
                    let single = usize::from(i == j && m.contains_key(&i));
                    assert_eq!(read(&a, i.max(j), i.min(j)).len(), single, "reversed bounds");
                }
                _ => {
                    let j = i.saturating_add(r.below(1500)).min(TOP);
                    let gone: Vec<u64> = m.range(i..=j).map(|(k, _)| *k).collect();
                    m.retain(|k, _| !(i..=j).contains(k));
                    assert_eq!(a.remove_range(i, j), gone.len() as u64);
                }
            }
            if step % 97 == 0 {
                check(&a, &m);
            }
        }
        check(&a, &m);
    }
}

#[test]
fn a_clone_shares_until_written_and_never_sees_the_writes() {
    let mut a = SparseArray::new();
    for i in (0..2000).step_by(3) {
        a.insert(i, i);
    }
    let frozen = a.clone();
    let before = read(&frozen, 0, TOP);
    a.insert(4, 99);
    a.remove(3);
    a.remove_range(500, 1200);
    a.insert(TOP, 1);
    // 1282 and 1283 hold nothing: removing them must not copy chunk 5
    assert_eq!(a.remove_range(256 * 5 + 2, 256 * 5 + 3), 0);
    assert_eq!(read(&frozen, 0, TOP), before);
    let theirs = frozen.dir.checked();
    let shared = a
        .dir
        .checked()
        .into_iter()
        .filter(|c| theirs.iter().any(|f| same_shared(&f.body, &c.body)));
    // chunk 0 written, chunks 1 and 4 trimmed, the top chunk new; 5, 6, 7 untouched
    assert_eq!(shared.count(), 3, "only the written chunks were copied");
    assert_eq!(a.chunks(), 7);
}

#[test]
fn the_ends_of_the_index_space() {
    let mut a = SparseArray::new();
    assert_eq!((a.len(), a.count(), read(&a, 0, TOP).len()), (0, 0, 0));
    a.insert(TOP, 'z');
    a.insert(0, 'a');
    assert_eq!(a.len(), u64::MAX);
    assert_eq!(read_rev(&a, 0, u64::MAX), [(TOP, 'z'), (0, 'a')]);
    assert_eq!(read(&a, TOP, TOP), [(TOP, 'z')]);
    assert_eq!(a.remove_range(1, u64::MAX), 1);
    assert_eq!(a.len(), 1);
    assert_eq!(a.remove_range(0, 0), 1);
    assert!(a.is_empty() && a.chunks() == 0);
}

#[test]
#[should_panic(expected = "outside the array")]
fn u64_max_is_not_an_index() {
    SparseArray::new().insert(u64::MAX, ());
}

#[test]
fn a_dense_array_finds_chunks_by_position() {
    let mut a = SparseArray::new();
    for i in 0..100_000u64 {
        a.insert(i, i);
    }
    assert_eq!(a.chunks(), 100_000 / 256 + 1);
    assert!((0..100_000).step_by(7).all(|i| a.get(i) == Some(&i)));
    assert_eq!(a.dir.leaves(), 2, "filled in order: full leaves");
    assert_eq!(a.dir.find(300), Ok(Pos(1, 44)), "the guess");
    a.remove_range(0, 255);
    assert_eq!(a.dir.find(200), Ok(Pos(0, 199)), "a gap at the front shifts the guess");
    a.remove_range(256 * 50, 256 * 51 - 1);
    assert_eq!(
        a.dir.find(200),
        Ok(Pos(0, 198)),
        "a hole makes the guess miss; the search finds it"
    );
    assert_eq!(a.dir.find(50), Err(Pos(0, 49)));
    assert_eq!(a.dir.find(1 << 40), Err(Pos(1, 135)), "past the end: the last leaf");
}

#[test]
fn scattered_chunks_split_and_merge_leaves() {
    let mut r = Rng(7);
    let mut a = SparseArray::new();
    let keys: Vec<u64> = (0..20_000).map(|_| r.below(TOP)).collect();
    for &k in &keys {
        a.insert(k, k);
    }
    let leaves = a.dir.leaves();
    assert!(
        a.chunks() == keys.len() && (20_000 / 256..=20_000 / 128 + 2).contains(&leaves),
        "{leaves} leaves"
    );
    a.dir.checked();
    for &k in keys.iter().step_by(10) {
        a.remove(k);
    }
    a.dir.checked();
    for (n, &k) in keys.iter().enumerate().filter(|(n, _)| n % 10 != 0) {
        assert_eq!(a.remove(k), Some(k), "#{n}");
        if n % 1000 == 1 {
            a.dir.checked();
        }
    }
    assert!(a.is_empty() && a.dir.leaves() == 0);
}

#[test]
fn removing_a_span_merges_the_leaves_at_its_edges() {
    let mut a = SparseArray::new();
    for i in 0..256 * 256 * 4 {
        a.insert(i, ());
    }
    assert_eq!(a.dir.leaves(), 4);
    // ten chunks stay at the left of leaf 0 and ten at the right of leaf 3
    let removed = a.remove_range(256 * 10, 256 * (256 * 3 + 246) - 1);
    assert_eq!(removed, 256 * (256 * 3 + 236));
    assert_eq!(a.dir.leaves(), 1, "two edge leaves under a quarter full merge");
    assert_eq!(read(&a, 0, TOP).len(), 256 * 20);
    a.dir.checked();
}

/// An array of `chunks` chunks filled in index order, one value each.
fn in_order(chunks: u64, step: u64) -> SparseArray<()> {
    let mut a = SparseArray::new();
    for c in 0..chunks {
        a.insert(c * step * 256, ());
    }
    a
}

#[test]
fn a_chunk_between_two_full_leaves_splits_the_earlier_one() {
    let mut a = in_order(768, 2);
    assert_eq!(a.dir.leaf_sizes(), [256, 256, 256]);
    // chunk 511 sorts after leaf 0's last (510) and before leaf 1's first (512)
    a.insert(511 * 256, ());
    a.dir.checked();
    assert_eq!(a.dir.leaf_sizes(), [128, 129, 256, 256]);
}

#[test]
fn an_emptied_leaf_merges_with_the_one_before() {
    let mut a = in_order(512, 1);
    for c in 150..256 {
        a.remove(c * 256);
    }
    for c in 256 + 63..512 {
        a.remove(c * 256);
        a.dir.checked();
    }
    assert_eq!(a.dir.leaf_sizes(), [213]);
}

#[test]
fn leaves_that_would_overflow_stay_apart() {
    let mut a = in_order(300, 1);
    assert_eq!(a.dir.leaf_sizes(), [256, 44]);
    a.remove(0);
    a.dir.checked();
    assert_eq!(a.dir.leaf_sizes(), [255, 44]);
}

#[test]
fn a_trimmed_edge_leaf_merges_with_its_outer_neighbour() {
    // left: leaf 0 shrunk to 100, then leaf 1 trimmed to 10 and leaf 2 dropped
    let mut a = in_order(1024, 1);
    for c in 100..256 {
        a.remove(c * 256);
    }
    a.remove_range(266 * 256, 768 * 256 - 1);
    a.dir.checked();
    assert_eq!(a.dir.leaf_sizes(), [110, 256]);
    // right: leaf 3 shrunk to 100, then leaf 1 dropped and leaf 2 trimmed to 10
    let mut a = in_order(1024, 1);
    for c in 768..924 {
        a.remove(c * 256);
    }
    a.remove_range(256 * 256, 758 * 256 - 1);
    a.dir.checked();
    assert_eq!(a.dir.leaf_sizes(), [256, 110]);
}

#[test]
fn a_random_fill_that_closes_every_gap_is_repacked_into_full_leaves() {
    let mut r = Rng(11);
    let mut order: Vec<u64> = (0..1100).collect();
    for i in (1..order.len()).rev() {
        order.swap(i, r.below(i as u64 + 1) as usize);
    }
    let mut a = SparseArray::new();
    for (n, &c) in order.iter().enumerate() {
        a.insert(c * 256 + 7, c);
        if n + 1 < order.len() {
            assert!(a.dir.leaves() <= 1100 / 128 + 2);
        }
    }
    a.dir.checked();
    assert_eq!(a.dir.leaf_sizes(), [256, 256, 256, 256, 76], "the last insert closed the last gap");
    assert_eq!(a.dir.find(700), Ok(Pos(2, 188)), "found where the number puts it");
    assert!((0..1100).all(|c| a.get(c * 256 + 7) == Some(&c)));
    // a gap stops the repack: leaves split by later inserts stay split
    let mut b = in_order(600, 2);
    b.insert(301 * 256, ());
    b.dir.checked();
    assert_ne!(b.dir.leaf_sizes()[0], 256);
}

#[test]
fn full_leaves_are_not_rebuilt() {
    let mut a = in_order(1024, 1);
    let before = a.dir.leaf_addr(0);
    // appends keep the chunks contiguous and run the check every few inserts
    for c in 1024..1040 {
        a.insert(c * 256, ());
    }
    assert_eq!(a.dir.leaf_sizes(), [256, 256, 256, 256, 16]);
    assert_eq!(a.dir.leaf_addr(0), before, "already full: left as it was");
}

#[test]
fn runs_hold_the_range_values_chunk_by_chunk() {
    for seed in 1..=20u64 {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let pattern = seed % 5;
        let mut a = SparseArray::new();
        for step in 0..1500u64 {
            a.insert(index(&mut r, pattern), step);
            if step % 7 == 0 {
                a.remove(index(&mut r, pattern));
            }
        }
        for _ in 0..200 {
            let (i, j) = (index(&mut r, pattern), index(&mut r, pattern));
            let (lo, hi) = (i.min(j), i.max(j));
            let want: Vec<u64> = read(&a, lo, hi).into_iter().map(|(_, v)| v).collect();
            let runs: Vec<&[u64]> = a.runs(lo, hi).collect();
            assert!(runs.iter().all(|r| !r.is_empty()), "no empty run");
            assert_eq!(runs.concat(), want);
            let back: Vec<u64> =
                a.runs(lo, hi).rev().flat_map(|r| r.iter().rev().copied()).collect();
            let want_back: Vec<u64> = read_rev(&a, lo, hi).into_iter().map(|(_, v)| v).collect();
            assert_eq!(back, want_back);
            assert_eq!(a.runs(hi, lo).count(), usize::from(lo == hi && a.get(lo).is_some()));
        }
    }
}
