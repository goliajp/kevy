//! A cold value whose spill file lost its bytes: every read answers
//! `ColdUnreadable`, counts it, and leaves the key where it was.

#![allow(clippy::unwrap_used, clippy::panic)]

use crate::value::Value;
use crate::{RenameOutcome, SetCondition, Store, StoreError, SyncColdRead};

fn tiered(d: &kevy_tmpdir::TmpDir) -> Store {
    let mut s = Store::new();
    s.enable_tiering(d.path(), 1 << 30).unwrap();
    s
}

/// Cut every file under `dir` to nothing, as a lost disk would.
fn truncate_spill_files(dir: &std::path::Path) {
    let mut cut = 0;
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_file() {
            std::fs::OpenOptions::new().write(true).open(&p).unwrap().set_len(0).unwrap();
            cut += 1;
        } else if p.is_dir() {
            truncate_spill_files(&p);
            cut += 1;
        }
    }
    assert!(cut > 0, "no spill file under {}", dir.display());
}

fn is_cold(s: &Store, key: &[u8]) -> bool {
    matches!(s.map.get(key).map(|e| &e.value), Some(Value::Cold(_)))
}

fn lost_string(name: &str) -> (Store, kevy_tmpdir::TmpDir) {
    let d = kevy_tmpdir::TmpDir::new(name);
    let mut s = tiered(&d);
    s.set(b"k", vec![b'v'; 4096], None, SetCondition::Always);
    assert!(s.debug_force_demote(b"k"));
    truncate_spill_files(d.path());
    (s, d)
}

#[test]
fn a_read_of_a_lost_cold_value_answers_an_error_and_counts_it() {
    let (mut s, _d) = lost_string("unreadable-get");
    assert_eq!(s.get(b"k").map(|v| v.map(|c| c.len())), Err(StoreError::ColdUnreadable));
    assert_eq!(s.get(b"k").map(|v| v.map(|c| c.len())), Err(StoreError::ColdUnreadable));
    assert_eq!(s.tier_stats().cold_read_errors_total, 2);
    assert!(is_cold(&s, b"k"), "the stub stays for a later repair or delete");
    assert_eq!(s.del(&[b"k".as_slice()]), 1, "a lost value can still be deleted");
}

#[test]
fn take_and_clone_of_a_lost_value_leave_the_key_alone() {
    let (mut s, _d) = lost_string("unreadable-move");
    assert!(s.try_clone_with_deadline(b"k").is_err());
    assert!(s.try_take_with_deadline(b"k").is_err());
    assert!(s.try_clone_with_ttl(b"k").is_err());
    assert!(s.try_take_with_ttl(b"k").is_err());
    assert!(is_cold(&s, b"k"));
    // a value-log stub moves without its value being read
    assert_eq!(s.try_rename(b"k", b"dst"), Ok(RenameOutcome::Renamed));
    assert!(is_cold(&s, b"dst"));
}

#[test]
fn materializing_a_lost_value_reports_it_from_the_store_and_a_snapshot() {
    let (s, _d) = lost_string("unreadable-materialize");
    let stub = s.map.get(b"k".as_slice()).map(|e| e.value.clone()).unwrap();
    assert!(matches!(s.try_materialize_cold(b"k", &stub), Err(StoreError::ColdUnreadable)));
    let view = s.collect_snapshot();
    let mut seen = 0;
    view.each(|k, v, _| {
        assert!(matches!(view.try_materialize_cold(k, v), Err(StoreError::ColdUnreadable)));
        seen += 1;
    });
    assert_eq!(seen, 1);
}

#[test]
fn a_row_peek_answers_the_lost_row_with_an_error_and_the_hot_row_with_its_fields() {
    let d = kevy_tmpdir::TmpDir::new("unreadable-peek");
    let mut s = tiered(&d);
    let pad = vec![b'x'; 4096];
    for key in [b"cold".as_slice(), b"hot".as_slice()] {
        s.hset(key, &[(b"n".as_slice(), b"7".as_slice()), (b"pad".as_slice(), &pad)]).unwrap();
    }
    assert!(s.debug_force_demote(b"cold"));
    truncate_spill_files(d.path());
    let fields: &[&[u8]] = &[b"n"];
    assert_eq!(s.peek_hash_fields(b"cold", fields), Err(StoreError::ColdUnreadable));
    let rows = s.peek_hash_rows(&[b"cold", b"hot"], fields, &mut SyncColdRead);
    assert_eq!(rows[0], Err(StoreError::ColdUnreadable));
    assert_eq!(rows[1], Ok(Some(vec![Some(b"7".to_vec())])));
    assert_eq!(s.tier_stats().cold_read_errors_total, 2);
}

#[test]
fn a_row_whose_segment_was_lost_answers_an_error() {
    let d = kevy_tmpdir::TmpDir::new("unreadable-seg");
    let mut s = Store::new();
    s.enable_seg_rows(d.path()).unwrap();
    s.hset(b"user:1", &[(b"name".as_slice(), b"ada".as_slice())]).unwrap();
    let sealed = s.seal_rows_to_seg(b"user", &[b"user:1".to_vec()]).unwrap().expect("sealed");
    assert_eq!(s.commit_row_eviction(&sealed), 1);
    truncate_spill_files(d.path());
    assert_eq!(s.hgetall(b"user:1"), Err(StoreError::ColdUnreadable));
    assert_eq!(
        s.peek_hash_fields(b"user:1", &[b"name".as_slice()]),
        Err(StoreError::ColdUnreadable)
    );
    // a segment row is keyed inside its segment, so moving it reads it
    assert_eq!(s.try_rename(b"user:1", b"user:2"), Err(StoreError::ColdUnreadable));
    assert_eq!(s.try_rename_nx(b"user:1", b"user:2"), Err(StoreError::ColdUnreadable));
    assert!(s.key_exists(b"user:1") && !s.key_exists(b"user:2"));
}
