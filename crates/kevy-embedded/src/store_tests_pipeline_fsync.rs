//! `Pipeline::commit` under `appendfsync always`: the ops leave their
//! appends unsynced and commit fsyncs each written shard once at the end.

use super::tests::tmp_dir;
use crate::Store;
use crate::config::{AppendFsync, Config};

fn always(dir: &std::path::Path) -> Store {
    Store::open(
        Config::default()
            .with_shards(4)
            .with_persist(dir)
            .with_ttl_reaper_manual()
            .with_appendfsync(AppendFsync::Always),
    )
    .unwrap()
}

fn unsynced(s: &Store, key: &[u8]) -> bool {
    s.wshard(key).aof.as_ref().unwrap().unsynced()
}

#[test]
fn a_write_in_a_deferred_scope_stays_unsynced_until_the_scope_syncs() {
    let dir = tmp_dir("pipeline-fsync-scope");
    let s = always(&dir);
    s.set(b"plain", b"1").unwrap();
    assert!(!unsynced(&s, b"plain"), "outside a scope every write fsyncs");
    {
        let _scope = crate::store_glue::DeferFsync::enter();
        s.set(b"a", b"1").unwrap();
        assert!(unsynced(&s, b"a"), "inside a scope the write leaves its fsync");
    }
    s.set(b"after", b"1").unwrap();
    assert!(!unsynced(&s, b"after"), "the scope ended: writes fsync again");
    s.sync_deferred_aof().unwrap();
    assert!(!unsynced(&s, b"a"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn commit_leaves_every_shard_synced_and_the_writes_survive_a_reopen() {
    let dir = tmp_dir("pipeline-fsync-commit");
    let keys: Vec<Vec<u8>> = (0..32).map(|i| format!("k{i}").into_bytes()).collect();
    {
        let s = always(&dir);
        let p = keys.iter().fold(s.pipeline(), |p, k| p.set(k, b"v"));
        p.commit().unwrap();
        assert!(keys.iter().all(|k| !unsynced(&s, k)));
        // a failing op still leaves the ones before it synced
        s.set(b"str", b"x").unwrap();
        let r = s.pipeline().set(b"k-before", b"v").hincrby(b"str", b"f", 1).commit();
        assert!(r.is_err());
        assert!(!unsynced(&s, b"k-before"));
    }
    let s = always(&dir);
    for k in keys.iter().chain([&b"k-before".to_vec()]) {
        assert_eq!(s.get(k).unwrap().as_deref(), Some(&b"v"[..]), "{k:?}");
    }
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}
