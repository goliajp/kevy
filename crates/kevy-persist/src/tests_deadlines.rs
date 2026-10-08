//! A key's deadline, written out by a snapshot or an AOF rewrite and read
//! back, lands on the millisecond it had — deadlines past what nanoseconds
//! since the epoch hold (about 2554) and up to `i64::MAX` milliseconds
//! included. Each round is repeated: carried as the milliseconds left,
//! rounded down and added to a later now, a deadline moved by one about
//! half the time.

use super::*;
use crate::tests_rewrite::apply_for_test;

const DEADLINES: [u64; 4] =
    [4_102_444_800_123, 4_102_444_800_999, 99_999_999_999_999, i64::MAX as u64];

fn store_with_deadlines() -> Store {
    let mut s = Store::new();
    for (i, at) in DEADLINES.iter().enumerate() {
        let key = format!("k{i}");
        s.set(key.as_bytes(), b"v".to_vec(), None, kevy_store::SetCondition::Always);
        assert!(s.expire_at_unix_ms(key.as_bytes(), *at));
    }
    s
}

fn assert_kept(s: &mut Store, how: &str) {
    for (i, at) in DEADLINES.iter().enumerate() {
        let key = format!("k{i}");
        assert_eq!(s.pexpire_time(key.as_bytes()), *at as i64, "{key} after {how}");
    }
}

#[test]
fn a_snapshot_keeps_each_deadline_to_the_millisecond() {
    for _ in 0..20 {
        let path = crate::tests::temp_file("deadline-snap");
        let src = store_with_deadlines();
        save_snapshot(&src, &path).unwrap();
        let mut dst = Store::new();
        load_snapshot(&mut dst, &path).unwrap();
        assert_kept(&mut dst, "a snapshot");
        let view = src.collect_snapshot();
        let path2 = crate::tests::temp_file("deadline-view");
        save_snapshot(&view, &path2).unwrap();
        let mut dst = Store::new();
        load_snapshot(&mut dst, &path2).unwrap();
        assert_kept(&mut dst, "a snapshot of a view");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&path2);
    }
}

#[test]
fn an_aof_rewrite_keeps_each_deadline_to_the_millisecond() {
    for _ in 0..20 {
        let path = crate::tests_aof::temp_aof("deadline-aof");
        let src = store_with_deadlines();
        let mut aof = Aof::open(&path, Fsync::Always).unwrap();
        aof.rewrite_from(&src).unwrap();
        drop(aof);
        let mut dst = Store::new();
        replay_aof(&path, |args| apply_for_test(&mut dst, &args)).unwrap();
        assert_kept(&mut dst, "an AOF rewrite");
        let _ = std::fs::remove_file(&path);
    }
}
