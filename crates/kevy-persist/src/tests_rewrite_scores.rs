//! A rewritten AOF carries every sorted-set score so that it reads back
//! to the same double.

use super::*;
use crate::tests_aof::temp_aof;
use crate::tests_rewrite::apply_for_test;

#[test]
fn every_score_survives_a_rewrite_bit_for_bit() {
    let scores = [
        1e-20,
        -2.5e-7,
        0.1,
        1.0 / 3.0,
        1.5e300,
        f64::MIN_POSITIVE,
        5e-324,
        4611686018427387904.0,
        4611686018427388928.0,
        9007199254740993.0,
        -1e17,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ];
    let mut src = kevy_store::Store::new();
    let members: Vec<Vec<u8>> = (0..scores.len()).map(|i| format!("m{i}").into_bytes()).collect();
    let pairs: Vec<(f64, &[u8])> =
        scores.iter().zip(&members).map(|(s, m)| (*s, m.as_slice())).collect();
    src.zadd(b"z", &pairs).unwrap();
    let path = temp_aof("rewrite-scores");
    Aof::open(&path, Fsync::Always).unwrap().rewrite_from(&src).unwrap();
    let mut dst = kevy_store::Store::new();
    replay_aof(&path, |args| apply_for_test(&mut dst, &args)).unwrap();
    for (s, m) in scores.iter().zip(&members) {
        let got = dst.zscore(b"z", m).unwrap().expect("member replayed");
        assert_eq!(got.to_bits(), s.to_bits(), "{s:e} came back as {got:e}");
    }
    let _ = std::fs::remove_file(&path);
}
