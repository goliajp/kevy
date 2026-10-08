//! A cold value whose spill file lost its bytes: reads answer an error,
//! a transaction touching it rolls back, a reconcile names it, and INFO
//! counts it. Nothing panics.

#![cfg(all(feature = "tier", not(target_arch = "wasm32")))]

use kevy_embedded::{Config, KevyError, Store};
use kevy_store::StoreError;

fn lost_store(dir: &std::path::Path) -> Store {
    let s = Store::open(
        Config::default().with_ttl_reaper_manual().with_persist(dir).with_tier_budget(1 << 30),
    )
    .unwrap();
    s.set(b"u:lost", &[b'x'; 4096]).unwrap();
    s.set(b"u:hot", b"1").unwrap();
    assert!(s.debug_force_demote(b"u:lost"));
    truncate_files(&dir.join("tier"));
    s
}

fn truncate_files(dir: &std::path::Path) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            truncate_files(&p);
        } else {
            std::fs::OpenOptions::new().write(true).open(&p).unwrap().set_len(0).unwrap();
        }
    }
}

fn unreadable(r: Result<impl std::fmt::Debug, KevyError>) -> bool {
    matches!(r, Err(KevyError::Store(StoreError::ColdUnreadable)))
}

fn dispatch(s: &Store, argv: &[&[u8]]) -> String {
    let owned: Vec<Vec<u8>> = argv.iter().map(|a| a.to_vec()).collect();
    let mut out = Vec::new();
    s.dispatch_argv(&owned, &mut out);
    String::from_utf8_lossy(&out).into_owned()
}

#[test]
fn a_lost_cold_value_answers_an_error_and_is_counted() {
    let dir = kevy_tmpdir::TmpDir::new("tier-unreadable-read");
    let s = lost_store(dir.path());
    assert!(unreadable(s.get(b"u:lost")));
    assert_eq!(s.get(b"u:hot").unwrap().as_deref(), Some(&b"1"[..]));
    let reply = dispatch(&s, &[b"GET", b"u:lost"]);
    assert_eq!(reply, "-ERR the value could not be read back from the cold tier\r\n");
    assert_eq!(s.info().tiering.unwrap().cold_read_errors_total, 2);
    assert_eq!(s.del(&[b"u:lost".as_slice()]).unwrap(), 1, "a lost value can still be deleted");
}

#[test]
fn a_transaction_that_overwrites_a_lost_value_rolls_back() {
    let dir = kevy_tmpdir::TmpDir::new("tier-unreadable-atomic");
    let s = lost_store(dir.path());
    let r = s.atomic_all_shards(|tx| {
        tx.set(b"u:new", b"1");
        tx.set(b"u:lost", b"over");
        Ok(())
    });
    assert!(unreadable(r));
    assert_eq!(s.get(b"u:new").unwrap(), None, "the write before it rolled back");
    let r = s.atomic(|tx| {
        tx.set(b"u:new", b"1");
        tx.set(b"u:lost", b"over");
        Ok(())
    });
    assert!(unreadable(r));
    assert_eq!(s.get(b"u:new").unwrap(), None);
}

#[test]
fn a_snapshot_walk_and_a_reconcile_name_the_lost_row() {
    let dir = kevy_tmpdir::TmpDir::new("tier-unreadable-walk");
    let s = lost_store(dir.path());
    let snap = s.snapshot();
    let mut seen = Vec::new();
    assert!(unreadable(snap.try_each_prefix(b"u:", |k, _, _| seen.push(k.to_vec()))));
    assert_eq!(seen, [b"u:hot".to_vec()], "every readable value is still visited");
    assert_eq!(snap.keys_prefix(b"u:").len(), 2, "listing keys reads no value");
    let report = snap.reconcile(b"u:", &[], |_, _| Vec::new());
    assert_eq!((report.rows, report.unreadable_count), (2, 1));
    assert_eq!(report.unreadable, [b"u:lost".to_vec()]);
    assert!(!report.is_clean());
}
