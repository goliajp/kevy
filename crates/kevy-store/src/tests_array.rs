//! Array memory accounting: after any run of writes the charge equals that
//! of the same items and cursor loaded fresh, and deleting the key gives
//! every byte back but the table's own.

use crate::Store;

/// xorshift64*: deterministic, no dependency.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) % n
    }
}

/// A value inline in its slot or on the heap, by `r`.
fn value(r: &mut Rng) -> Vec<u8> {
    vec![b'v'; if r.below(2) == 0 { 3 } else { 40 + r.below(60) as usize }]
}

/// The same array loaded into an empty store.
fn reloaded(st: &mut Store) -> Store {
    let a = st.array(b"a").unwrap().expect("an array");
    let mut scratch = Vec::new();
    let items = a
        .range(0, crate::ARRAY_MAX_INDEX)
        .map(|(i, v)| (i, crate::array_text(v, &mut scratch).to_vec()))
        .collect();
    let mut fresh = Store::new();
    fresh.load_array(b"a".to_vec(), items, a.cursor(), None);
    fresh
}

#[test]
fn the_charge_is_what_the_items_cost_after_any_writes() {
    for seed in 1..=8u64 {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut st = Store::new();
        for _ in 0..400 {
            let i = r.below(2000);
            match r.below(6) {
                0 => {
                    let vals: Vec<Vec<u8>> = (0..1 + r.below(5)).map(|_| value(&mut r)).collect();
                    let refs: Vec<&[u8]> = vals.iter().map(Vec::as_slice).collect();
                    st.arset(b"a", i, &refs).unwrap();
                }
                1 => {
                    let v = value(&mut r);
                    st.armset(b"a", &[(i, v.as_slice()), (i * 3, v.as_slice())]).unwrap();
                }
                2 => {
                    st.ardel(b"a", &[i, i + 1]).unwrap();
                }
                3 => {
                    st.ardelrange(b"a", &[(i, i + r.below(400))]).unwrap();
                }
                4 => {
                    let v = value(&mut r);
                    st.arring(b"a", 1 + r.below(300), &[v.as_slice()]).unwrap();
                }
                _ => {
                    let v = value(&mut r);
                    st.arinsert(b"a", &[v.as_slice()]).unwrap();
                }
            }
            if st.array(b"a").unwrap().is_some() {
                assert_eq!(st.used_memory(), reloaded(&mut st).used_memory(), "seed {seed}");
            } else {
                // the table keeps its slots, and its charge
                let table = st.map.footprint() as u64;
                assert_eq!(st.used_memory(), table, "seed {seed}: an emptied array frees all");
            }
        }
        st.del(&[b"a".as_slice()]);
        assert_eq!(st.used_memory(), st.map.footprint() as u64, "seed {seed}");
    }
}
