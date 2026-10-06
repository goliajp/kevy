//! Tests for the multi-shard atomic transaction in `ops_atomic_all.rs`
//! (kevy-embedded 1.13.0).

use crate::Config;
use crate::store::Store;

fn s_with_shards(n: usize) -> Store {
    Store::open(Config::default().with_shards(n).with_ttl_reaper_manual()).unwrap()
}

// ---- multi-shard SET visibility -----------------------------------------

#[test]
fn atomic_all_sees_each_keys_writes_across_shards() {
    let s = s_with_shards(4);
    s.atomic_all_shards(|tx| {
        tx.set(b"k0", b"v0");
        tx.set(b"k1", b"v1");
        tx.set(b"k2", b"v2");
        tx.set(b"k3", b"v3");
        tx.set(b"k4", b"v4");
        tx.set(b"k5", b"v5");
        tx.set(b"k6", b"v6");
        tx.set(b"k7", b"v7");
        // Reads inside the closure see prior writes regardless of
        // which shard owns each key.
        assert_eq!(tx.get(b"k0")?, Some(b"v0".to_vec()));
        assert_eq!(tx.get(b"k7")?, Some(b"v7".to_vec()));
        Ok::<(), crate::KevyError>(())
    })
    .unwrap();
    for i in 0..8 {
        let key = format!("k{i}");
        let val = format!("v{i}");
        assert_eq!(s.get(key.as_bytes()).unwrap(), Some(val.into_bytes()));
    }
}

// ---- multi-shard read-modify-write loop ---------------------------------

#[test]
fn atomic_all_rmw_across_shards() {
    let s = s_with_shards(4);
    // Pre-seed counters in two different shards.
    s.set(b"counter:a", b"10").unwrap();
    s.set(b"counter:b", b"20").unwrap();
    s.atomic_all_shards(|tx| {
        let a = parse(&tx.get(b"counter:a")?.unwrap_or_default());
        let b = parse(&tx.get(b"counter:b")?.unwrap_or_default());
        tx.set(b"counter:a", (a + b).to_string().as_bytes());
        tx.set(b"counter:b", (b - a).to_string().as_bytes());
        Ok::<(), crate::KevyError>(())
    })
    .unwrap();
    assert_eq!(s.get(b"counter:a").unwrap(), Some(b"30".to_vec()));
    assert_eq!(s.get(b"counter:b").unwrap(), Some(b"10".to_vec()));
}

fn parse(bytes: &[u8]) -> i64 {
    std::str::from_utf8(bytes).ok().and_then(|s| s.parse().ok()).unwrap_or(0)
}

// ---- multi-shard hash + zset --------------------------------------------

#[test]
fn atomic_all_hash_and_zset_ops() {
    let s = s_with_shards(4);
    let final_score: f64 = s
        .atomic_all_shards(|tx| {
            tx.hset(b"h1", &[(b"f", b"v")])?;
            tx.hincrby(b"h2", b"n", 5)?;
            tx.zadd(b"z1", &[(1.0, b"m")])?;
            tx.zincrby(b"z1", 2.5, b"m")
        })
        .unwrap();
    assert!((final_score - 3.5).abs() < 1e-9);
    assert_eq!(s.hget(b"h1", b"f").unwrap(), Some(b"v".to_vec()));
    assert_eq!(s.hget(b"h2", b"n").unwrap(), Some(b"5".to_vec()));
    assert_eq!(s.zscore(b"z1", b"m").unwrap(), Some(3.5));
}

// ---- multi-shard error propagation --------------------------------------

#[test]
fn atomic_all_error_propagates() {
    let s = s_with_shards(2);
    s.set(b"k", b"not-an-int").unwrap();
    let r: Result<(), _> = s.atomic_all_shards(|tx| {
        tx.incr(b"k")?; // WrongType -> NotInteger
        Ok(())
    });
    assert!(r.is_err());
}

// ---- single-shard config still works ------------------------------------

#[test]
fn atomic_all_works_on_single_shard_config() {
    let s = s_with_shards(1);
    s.atomic_all_shards(|tx| {
        tx.set(b"a", b"1");
        tx.set(b"b", b"2");
        Ok::<(), crate::KevyError>(())
    })
    .unwrap();
    assert_eq!(s.get(b"a").unwrap(), Some(b"1".to_vec()));
    assert_eq!(s.get(b"b").unwrap(), Some(b"2".to_vec()));
}

#[test]
fn atomic_on_many_shards_writes_each_key_to_its_own_shard() {
    let s = Store::open(Config::default().with_shards(4)).unwrap();
    let keys: Vec<Vec<u8>> = (0..32).map(|i| format!("k{i}").into_bytes()).collect();
    s.atomic(|tx| {
        for k in &keys {
            tx.set(k, b"v");
        }
        Ok(())
    })
    .unwrap();
    // a key written into the wrong shard is not found under its own hash
    for k in &keys {
        assert_eq!(s.get(k).unwrap().as_deref(), Some(&b"v"[..]), "{k:?}");
    }
    assert_eq!(s.dbsize(), 32);
}

#[test]
fn a_rejected_transaction_takes_back_its_flagged_zadd() {
    let flags =
        kevy_store::ZaddFlags::new(kevy_store::SetCondition::Always, kevy_store::ScoreCompare::Any)
            .unwrap();
    for shards in [1, 4] {
        let s = Store::open(Config::default().with_shards(shards)).unwrap();
        s.zadd(b"z", &[(1.0, b"m".as_slice())]).unwrap();
        let out: crate::KevyResult<()> = s.atomic(|tx| {
            tx.zadd_flags(b"z", &[(5.0, b"m".as_slice()), (2.0, b"n")], flags)?;
            Err(crate::KevyError::InvalidInput("no".into()))
        });
        assert!(out.is_err());
        let out: crate::KevyResult<()> = s.atomic_all_shards(|tx| {
            tx.zadd_flags(b"z", &[(7.0, b"m".as_slice())], flags)?;
            Err(crate::KevyError::InvalidInput("no".into()))
        });
        assert!(out.is_err());
        assert_eq!(s.zscore(b"z", b"m").unwrap(), Some(1.0), "{shards} shards");
        assert_eq!(s.zscore(b"z", b"n").unwrap(), None, "{shards} shards");
    }
}
