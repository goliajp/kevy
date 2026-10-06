//! Tests for the bonus ops in `ops_bonus.rs`
//! (kevy-embedded 1.8.0).

use crate::Config;
use crate::store::Store;

fn s() -> Store {
    Store::open(Config::default().with_ttl_reaper_manual()).unwrap()
}

// ---- setnx ---------------------------------------------------------------

#[test]
fn setnx_succeeds_on_absent_key() {
    let s = s();
    assert!(s.setnx(b"k", b"v").unwrap());
    assert_eq!(s.get(b"k").unwrap(), Some(b"v".to_vec()));
}

#[test]
fn setnx_vetoed_when_key_exists() {
    let s = s();
    s.set(b"k", b"existing").unwrap();
    assert!(!s.setnx(b"k", b"new").unwrap());
    assert_eq!(s.get(b"k").unwrap(), Some(b"existing".to_vec()));
}

// ---- incrbyfloat ---------------------------------------------------------

#[test]
fn incrbyfloat_initializes_at_zero() {
    let s = s();
    let v = s.incrbyfloat(b"k", 1.5).unwrap();
    assert!((v - 1.5).abs() < 1e-9, "got {v}");
}

#[test]
fn incrbyfloat_accumulates() {
    let s = s();
    s.incrbyfloat(b"k", 2.0).unwrap();
    let v = s.incrbyfloat(b"k", 3.5).unwrap();
    assert!((v - 5.5).abs() < 1e-9, "got {v}");
}

// the logged increment is the text the live call read, so a replay lands
// on the same long-double sums digit for digit
#[test]
fn float_increments_replay_to_the_same_text() {
    use crate::config::AppendFsync;
    let dir = crate::store::test_suites::tests::tmp_dir("float-incr-replay");
    let cfg = || {
        Config::default()
            .with_persist(&dir)
            .with_ttl_reaper_manual()
            .with_appendfsync(AppendFsync::Always)
    };
    let deltas = [0.1, 1e-17, 2.5e-17, 1e300, -1e300, 123456789.12345679, 1.0 / 3.0];
    let (k, h) = {
        let s = Store::open(cfg()).unwrap();
        for d in deltas {
            s.incrbyfloat(b"k", d).unwrap();
            s.hincrbyfloat(b"h", b"f", d).unwrap();
        }
        (s.get(b"k").unwrap(), s.hget(b"h", b"f").unwrap())
    };
    let s = Store::open(cfg()).unwrap();
    assert_eq!(s.get(b"k").unwrap(), k);
    assert_eq!(s.hget(b"h", b"f").unwrap(), h);
    // what Redis 8.10 stores for the same increments, sent as this text
    assert_eq!(k.as_deref(), Some(&b"123456789.45679012333857827"[..]));
}

// SORT … STORE with its destination on another shard than its source:
// the list lands on the destination's shard and replays from the log
#[test]
fn sort_store_across_shards_lands_and_replays() {
    use crate::config::AppendFsync;
    let dir = crate::store::test_suites::tests::tmp_dir("sort-store-shards");
    let cfg = || {
        Config::default()
            .with_shards(8)
            .with_persist(&dir)
            .with_ttl_reaper_manual()
            .with_appendfsync(AppendFsync::Always)
    };
    let shard = |k: &str| crate::store::shard_idx(k.as_bytes(), 8);
    let dst = (0..).map(|i| format!("dst{i}")).find(|k| shard(k) != shard("src")).unwrap();
    let run = |s: &Store, line: &str| {
        let argv: Vec<Vec<u8>> = line.split(' ').map(|p| p.as_bytes().to_vec()).collect();
        let mut out = Vec::new();
        s.dispatch_argv(&argv, &mut out);
        out
    };
    let want = b"*3\r\n$1\r\n3\r\n$1\r\n2\r\n$1\r\n1\r\n".to_vec();
    {
        let s = Store::open(cfg()).unwrap();
        run(&s, "RPUSH src 3 1 2");
        run(&s, &format!("SET {dst} old"));
        assert_eq!(run(&s, &format!("SORT src DESC STORE {dst}")), b":3\r\n");
        assert_eq!(run(&s, &format!("LRANGE {dst} 0 -1")), want);
        assert_eq!(run(&s, &format!("SORT src LIMIT 9 1 STORE gone{dst}")), b":0\r\n");
    }
    let s = Store::open(cfg()).unwrap();
    assert_eq!(run(&s, &format!("LRANGE {dst} 0 -1")), want);
}

// ---- decr / decrby -------------------------------------------------------

#[test]
fn decr_initializes_negative_one() {
    let s = s();
    assert_eq!(s.decr(b"k").unwrap(), -1);
    assert_eq!(s.decr(b"k").unwrap(), -2);
}

#[test]
fn decrby_arbitrary_delta() {
    let s = s();
    assert_eq!(s.decrby(b"k", 5).unwrap(), -5);
    assert_eq!(s.decrby(b"k", -3).unwrap(), -2);
}

// ---- strlen + append -----------------------------------------------------

#[test]
fn strlen_basic_and_absent() {
    let s = s();
    assert_eq!(s.strlen(b"absent").unwrap(), 0);
    s.set(b"k", b"hello").unwrap();
    assert_eq!(s.strlen(b"k").unwrap(), 5);
}

#[test]
fn append_extends_and_returns_new_length() {
    let s = s();
    let n = s.append(b"k", b"abc").unwrap();
    assert_eq!(n, 3);
    let n = s.append(b"k", b"def").unwrap();
    assert_eq!(n, 6);
    assert_eq!(s.get(b"k").unwrap(), Some(b"abcdef".to_vec()));
}

// ---- hsetnx --------------------------------------------------------------

#[test]
fn hsetnx_succeeds_on_absent_field() {
    let s = s();
    assert!(s.hsetnx(b"h", b"f", b"v").unwrap());
    assert_eq!(s.hget(b"h", b"f").unwrap(), Some(b"v".to_vec()));
}

#[test]
fn hsetnx_vetoed_when_field_exists() {
    let s = s();
    s.hset(b"h", &[(b"f", b"existing")]).unwrap();
    assert!(!s.hsetnx(b"h", b"f", b"new").unwrap());
    assert_eq!(s.hget(b"h", b"f").unwrap(), Some(b"existing".to_vec()));
}

// ---- ttl_secs ------------------------------------------------------------

#[test]
fn ttl_secs_no_ttl_returns_negative_one() {
    let s = s();
    s.set(b"k", b"v").unwrap();
    assert_eq!(s.ttl_secs(b"k"), -1);
}

#[test]
fn ttl_secs_absent_returns_negative_two() {
    let s = s();
    assert_eq!(s.ttl_secs(b"absent"), -2);
}

#[test]
fn ttl_secs_after_pexpire() {
    let s = s();
    s.set(b"k", b"v").unwrap();
    s.pexpire(b"k", 30_000).unwrap();
    let t = s.ttl_secs(b"k");
    assert!((1..=30).contains(&t), "expected 1..=30s, got {t}");
}

#[test]
fn ttl_secs_rounds_to_the_nearest_second_as_redis_does() {
    let s = s();
    s.set(b"k", b"v").unwrap();
    s.pexpire(b"k", 1_700).unwrap();
    assert_eq!(s.ttl_secs(b"k"), 2);
    s.pexpire(b"k", 1_300).unwrap();
    assert_eq!(s.ttl_secs(b"k"), 1);
}

#[test]
fn bitop_without_a_source_is_refused() {
    let s = s();
    s.set(b"dst", b"keep").unwrap();
    assert!(s.bitop(kevy_store::BitOp::And, b"dst", &[]).is_err());
    assert_eq!(s.get(b"dst").unwrap().as_deref(), Some(&b"keep"[..]));
}
