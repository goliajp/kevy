//! A resync replay over a damaged log treats transactions the way a clean
//! replay does: markers are never handed on as commands, a transaction
//! applies only once its commit arrives, and one that was open when bytes
//! were skipped is dropped and counted.

use super::*;
use crate::tests_aof::temp_aof;

fn record(log: &mut Vec<u8>, parts: &[&[u8]]) -> std::ops::Range<usize> {
    let at = log.len();
    let frame = Argv::from(parts.iter().map(|p| p.to_vec()).collect::<Vec<_>>());
    write_record_multibulk(&mut *log, &frame, &mut Vec::new()).unwrap();
    at..log.len()
}

/// A record whose checksum no longer matches its payload.
fn damaged(log: &mut Vec<u8>, parts: &[&[u8]]) {
    let r = record(log, parts);
    log[r.end - 3] ^= 0x20;
}

#[test]
fn a_resync_keeps_transactions_whole_past_the_damage() {
    let (begin, commit) = (Aof::TXN_BEGIN, Aof::TXN_COMMIT);
    let mut log = AOF2_MAGIC.to_vec();
    record(&mut log, &[b"SET", b"a", b"1"]);
    damaged(&mut log, &[b"SET", b"lost", b"1"]);
    record(&mut log, &[begin]);
    record(&mut log, &[b"SET", b"b", b"1"]);
    record(&mut log, &[b"SET", b"c", b"1"]);
    record(&mut log, &[commit]);
    record(&mut log, &[begin]);
    record(&mut log, &[b"SET", b"d", b"1"]);
    damaged(&mut log, &[commit]);
    record(&mut log, &[b"SET", b"e", b"1"]);
    let path = temp_aof("resync-txn");
    std::fs::write(&path, &log).unwrap();
    let mut keys = Vec::new();
    let report = replay_aof_resync(&path, |args| {
        assert_eq!(args[0], *b"SET", "a marker was handed on as a command");
        keys.push(args[1].to_vec());
    })
    .unwrap();
    assert_eq!(keys, [b"a".to_vec(), b"b".to_vec(), b"c".to_vec(), b"e".to_vec()]);
    assert_eq!(report.commands, 4);
    assert_eq!(report.txn_discarded, 1, "the transaction whose commit was damaged");
    assert_eq!(report.resynced_ranges.len(), 2);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_clean_replay_counts_only_the_commands_it_hands_on() {
    let mut log = AOF2_MAGIC.to_vec();
    record(&mut log, &[Aof::TXN_BEGIN]);
    record(&mut log, &[b"SET", b"a", b"1"]);
    record(&mut log, &[Aof::TXN_COMMIT]);
    record(&mut log, &[Aof::TXN_BEGIN]);
    record(&mut log, &[b"SET", b"b", b"1"]);
    let path = temp_aof("txn-count");
    std::fs::write(&path, &log).unwrap();
    let mut got = 0;
    let report = replay_aof_quiet(&path, ReplayMode::default(), |_| got += 1).unwrap();
    assert_eq!((got, report.commands, report.txn_discarded), (1, 1, 1));
    let _ = std::fs::remove_file(&path);
}
