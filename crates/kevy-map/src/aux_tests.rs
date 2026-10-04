//! The side lane against a model: every live entry's word is the one last
//! written for its key, through inserts, removals, regrowth and clones.

use std::collections::HashMap;

use crate::KevyMap;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn check(m: &KevyMap<u64, u64>, model: &HashMap<u64, u64>) {
    assert_eq!(m.len(), model.len());
    for (k, want) in model {
        let slot = m.find_slot(k).expect("live key has a slot");
        assert_eq!(m.aux(slot), Some(*want), "key {k}");
    }
}

#[test]
fn every_word_follows_its_key_through_inserts_removes_and_growth() {
    let mut r = Rng(0x9e37_79b9);
    let mut m: KevyMap<u64, u64> = KevyMap::new();
    m.enable_aux();
    let mut model: HashMap<u64, u64> = HashMap::new();
    for step in 0..60_000u64 {
        let k = r.below(4_000);
        match r.below(4) {
            0 | 1 => {
                // a new key starts at zero; an overwrite keeps its word
                if m.insert(k, step).is_none() {
                    model.insert(k, 0);
                }
            }
            2 => {
                if m.remove(&k).is_some() {
                    model.remove(&k);
                }
            }
            _ => {
                if let Some(slot) = m.find_slot(&k) {
                    *m.aux_mut(slot).expect("kept") = step;
                    model.insert(k, step);
                }
            }
        }
        if step % 5_000 == 0 {
            check(&m, &model);
        }
    }
    check(&m, &model);
    check(&m.clone(), &model);
}

#[test]
fn a_reused_slot_does_not_inherit_the_word_of_the_key_before_it() {
    let mut m: KevyMap<u64, ()> = KevyMap::new();
    m.enable_aux();
    m.insert(1, ());
    let slot = m.find_slot(&1).unwrap();
    *m.aux_mut(slot).unwrap() = 99;
    m.remove(&1);
    assert_eq!(m.aux(slot), None, "an emptied slot has no word");
    m.insert(1, ());
    let again = m.find_slot(&1).unwrap();
    assert_eq!(m.aux(again), Some(0));
}

#[test]
fn without_a_lane_there_are_no_words_and_no_bytes() {
    let mut m: KevyMap<u64, u64> = KevyMap::new();
    for i in 0..100 {
        m.insert(i, i);
    }
    let slot = m.find_slot(&5).unwrap();
    assert_eq!((m.aux(slot), m.aux_mut(slot).is_some()), (None, false));
    let bare = m.footprint();
    m.enable_aux();
    let words = crate::aux::Lanes { words: Some(Default::default()), stamps: None };
    assert_eq!(m.footprint(), bare + words.footprint(m.capacity()));
    assert_eq!(m.aux(slot), Some(0));
}

#[test]
fn an_occupied_entry_reads_and_writes_its_word_in_one_probe() {
    use crate::RawEntryMut;
    let mut m: KevyMap<u64, u64> = KevyMap::new();
    m.enable_aux();
    m.insert(3, 30);
    match m.raw_entry_mut(&3) {
        RawEntryMut::Occupied(mut o) => {
            assert_eq!(o.aux(), Some(0));
            let (v, w) = o.value_and_aux_mut();
            *v += 1;
            *w.unwrap() = 7;
            assert_eq!(o.aux(), Some(7));
        }
        RawEntryMut::Vacant(_) => panic!("3 is there"),
    }
    let slot = m.find_slot(&3).unwrap();
    let (k, v, w) = m.slot_mut_aux(slot).unwrap();
    assert_eq!((*k, *v, w.copied()), (3, 31, Some(7)));
}

/// Words and stamps are kept apart, both move with their entry, both
/// start at zero for a new entry, and both are counted.
#[test]
fn stamps_and_words_live_side_by_side() {
    let mut m: KevyMap<u64, u64> = KevyMap::new();
    m.insert(1, 10);
    let bare = m.footprint();
    assert!(m.enable_stamps());
    assert!(!m.enable_stamps(), "a second call keeps the lane");
    assert_eq!(m.aux(m.find_slot(&1).unwrap()), None, "no words were asked for");
    m.enable_aux();
    let words_and_stamps =
        crate::aux::Lanes { words: Some(Default::default()), stamps: Some(Default::default()) };
    assert_eq!(m.footprint(), bare + words_and_stamps.footprint(m.capacity()));
    let slot = m.find_slot(&1).unwrap();
    *m.stamp_mut(slot).unwrap() = 7;
    *m.aux_mut(slot).unwrap() = 70;
    for k in 2..500 {
        m.insert(k, k);
        let s = m.find_slot(&k).unwrap();
        *m.stamp_mut(s).unwrap() = k as u32;
    }
    for k in 2..500 {
        assert_eq!(m.stamp(m.find_slot(&k).unwrap()), Some(k as u32));
    }
    let slot = m.find_slot(&1).unwrap();
    assert_eq!((m.stamp(slot), m.aux(slot)), (Some(7), Some(70)));
    m.remove(&1);
    assert_eq!(m.stamp(slot), None, "an emptied slot has no stamp");
    m.insert(1, 11);
    assert_eq!(m.stamp(m.find_slot(&1).unwrap()), Some(0));
}
