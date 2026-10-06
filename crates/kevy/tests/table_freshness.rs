//! `TABLE.VERIFY name SINCE unix-ms`: the rows of a table not written
//! since a moment, from write stamps that survive a restart through the
//! clock records in the AOF.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use common::Wire;

/// Run a two-shard server with an AOF on `dir` for the length of `body`.
fn run(dir: &std::path::Path, body: impl FnOnce(&mut Wire)) {
    run_with(dir, true, body);
}

/// [`run`], with or without the AOF.
fn run_with(dir: &std::path::Path, aof: bool, body: impl FnOnce(&mut Wire)) {
    let port = kevy_testnet::free_port();
    let stop = Arc::new(AtomicBool::new(false));
    let (stop_t, dir_t) = (stop.clone(), dir.to_path_buf());
    let handle = std::thread::spawn(move || {
        let rt = kevy_rt::Runtime::builder(kevy::KevyCommands::sharded(2))
            .bind([127, 0, 0, 1], port)
            .shards(2)
            .with_data_dir(dir_t)
            .with_aof(aof);
        rt.run(stop_t).unwrap();
    });
    kevy_testnet::assert_listening(port, "the server under test");
    let sock = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    sock.set_read_timeout(Some(std::time::Duration::from_secs(8))).unwrap();
    body(&mut Wire::new(sock));
    stop.store(true, Ordering::SeqCst);
    drop(std::net::TcpStream::connect(("127.0.0.1", port)));
    handle.join().unwrap();
}

fn now_ms() -> u64 {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    u64::try_from(d.as_millis()).unwrap()
}

/// Every bulk string in a reply, in order.
fn bulks(reply: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(off) = reply[i..].iter().position(|&b| b == b'$') {
        let at = i + off + 1;
        let end = at + reply[at..].windows(2).position(|w| w == b"\r\n").unwrap();
        let len: usize = std::str::from_utf8(&reply[at..end]).unwrap().parse().unwrap();
        out.push(reply[end + 2..end + 2 + len].to_vec());
        i = end + 2 + len + 2;
    }
    out
}

/// `[rows, not_written_since, unstamped, oldest_write_ms]`.
fn freshness(c: &mut Wire, since_ms: u64) -> [u64; 4] {
    let reply = c.call(&[&b"TABLE.VERIFY"[..], b"t", b"SINCE", since_ms.to_string().as_bytes()]);
    let b = bulks(&reply);
    let val = |label: &[u8]| -> u64 {
        let i = b.iter().position(|x| x == label).unwrap_or_else(|| {
            panic!(
                "no {:?} in {:?}",
                String::from_utf8_lossy(label),
                String::from_utf8_lossy(&reply)
            )
        });
        std::str::from_utf8(&b[i + 1]).unwrap().parse().unwrap()
    };
    [val(b"rows"), val(b"not_written_since"), val(b"unstamped"), val(b"oldest_write_ms")]
}

#[test]
fn rows_not_written_since_a_moment_survive_a_restart() {
    let dir = kevy_tmpdir::unique_dir("table-fresh");
    let mut first_written = 0;
    run(&dir, |c| {
        // written before the table existed, so never stamped
        assert_eq!(c.call(&["HSET", "t:pre", "id", "0"]), b":1\r\n");
        let decl = "TABLE.DECLARE t PREFIX t: PK id COLUMN id i64 COLUMN v str";
        let parts: Vec<&str> = decl.split(' ').collect();
        assert_eq!(c.call(&parts), b"+OK\r\n");
        // the shards pick the table up at their next tick
        std::thread::sleep(std::time::Duration::from_millis(400));
        let before = now_ms();
        for i in 0..10 {
            if i == 5 {
                // a later second for half the rows: the oldest is the earlier one
                std::thread::sleep(std::time::Duration::from_millis(1_100));
            }
            let key = format!("t:{i}");
            assert_eq!(c.call(&["HSET", key.as_str(), "id", "1", "v", "x"]), b":2\r\n");
        }
        let after = now_ms();
        let [rows, old, unstamped, oldest] = freshness(c, before - 5_000);
        assert_eq!((rows, old, unstamped), (11, 0, 1));
        assert!(oldest + 1_000 >= before && oldest < before + 1_000, "oldest {oldest} vs {before}");
        assert_eq!(freshness(c, after + 2_000)[1], 10, "none written since a later moment");
        assert_eq!(freshness(c, oldest + 1_000)[1], 5, "the first half only");
        let bad = c.call(&["TABLE.VERIFY", "t", "SINCE", "soon"]);
        assert!(bad.starts_with(b"-ERR SINCE"), "{}", String::from_utf8_lossy(&bad));
        first_written = oldest;
    });
    run(&dir, |c| {
        let [rows, old, unstamped, oldest] = freshness(c, first_written - 5_000);
        assert_eq!((rows, old, unstamped), (11, 0, 1), "the replay dated every row it could");
        assert_eq!(oldest, first_written, "by the time it was written, not replayed");
    });
    drop(std::fs::remove_dir_all(&dir));
}

/// Declare the table, let the shards pick it up, write ten rows; the
/// oldest stamp.
fn declare_and_write(c: &mut Wire) -> u64 {
    let decl = "TABLE.DECLARE t PREFIX t: PK id COLUMN id i64 COLUMN v str";
    let parts: Vec<&str> = decl.split(' ').collect();
    assert_eq!(c.call(&parts), b"+OK\r\n");
    std::thread::sleep(std::time::Duration::from_millis(400));
    let before = now_ms();
    for i in 0..10 {
        let key = format!("t:{i}");
        assert_eq!(c.call(&["HSET", key.as_str(), "id", "1"]), b":1\r\n");
    }
    let [rows, _, unstamped, oldest] = freshness(c, before);
    assert_eq!((rows, unstamped), (10, 0));
    oldest
}

/// A rewritten log ends with the rows' stamps, so a restart from it keeps
/// them.
#[test]
fn a_rewritten_log_keeps_the_stamps() {
    let dir = kevy_tmpdir::unique_dir("table-fresh-rw");
    let mut oldest = 0;
    run(&dir, |c| {
        oldest = declare_and_write(c);
        assert_eq!(
            c.call(&["BGREWRITEAOF"]),
            b"+Background append only file rewriting started\r\n"
        );
        let stamped = |i: usize| {
            let aof = std::fs::read(dir.join(format!("aof-{i}.aof"))).unwrap_or_default();
            aof.windows(16).any(|w| w == b"XINTERNAL.STAMPS")
        };
        common::until("both shards' logs rewritten with stamps", || stamped(0) && stamped(1));
    });
    run(&dir, |c| {
        let [rows, old, unstamped, back] = freshness(c, oldest);
        assert_eq!((rows, old, unstamped, back), (10, 0, 0, oldest));
    });
    drop(std::fs::remove_dir_all(&dir));
}

/// A snapshot carries the stamps: a server without an AOF restarts from
/// it with every row dated as before.
#[test]
fn a_snapshot_keeps_the_stamps() {
    let dir = kevy_tmpdir::unique_dir("table-fresh-snap");
    let mut oldest = 0;
    run_with(&dir, false, |c| {
        oldest = declare_and_write(c);
        assert_eq!(c.call(&["SAVE"]), b"+OK\r\n");
    });
    run_with(&dir, false, |c| {
        let [rows, old, unstamped, back] = freshness(c, oldest);
        assert_eq!((rows, old, unstamped, back), (10, 0, 0, oldest));
    });
    drop(std::fs::remove_dir_all(&dir));
}

/// `freshness` against `node`, once it holds all ten rows.
fn caught_up(node: &common::node::Node, since: u64) -> [u64; 4] {
    let mut c = node.wire();
    let mut last = [0; 4];
    common::until("the replica to hold every row", || {
        let since = since.to_string();
        // the catalog may not have reached it yet
        if c.call(&["TABLE.VERIFY", "t", "SINCE", since.as_str()]).starts_with(b"-") {
            return false;
        }
        last = freshness(&mut c, since.parse().unwrap());
        last[0] == 10
    });
    last
}

/// A replica dates the rows by the primary's clock records on the
/// stream, so it reports what the primary does.
#[test]
fn a_replica_dates_rows_as_its_primary_does() {
    let (pdir, rdir) = (kevy_tmpdir::TmpDir::new("fresh-p"), kevy_tmpdir::TmpDir::new("fresh-r"));
    let primary = common::node::Node::primary(2, &pdir);
    let replica = common::node::Node::replica(&primary, 2, &rdir);
    let mut p = primary.wire();
    assert_eq!(p.call(&["SET", "probe", "1"]), b"+OK\r\n");
    let mut r = replica.wire();
    common::until("the replica to catch up", || r.call(&["GET", "probe"]) == b"$1\r\n1\r\n");
    let oldest = declare_and_write(&mut p);
    let on_primary = freshness(&mut p, oldest);
    assert_eq!(caught_up(&replica, oldest), on_primary);
    replica.stop();
    primary.stop();
}

/// A replica that joins later takes the stamps in its full sync.
#[test]
fn a_full_sync_carries_the_stamps() {
    let (pdir, rdir) = (kevy_tmpdir::TmpDir::new("fresh-p2"), kevy_tmpdir::TmpDir::new("fresh-r2"));
    let primary = common::node::Node::primary(2, &pdir);
    let mut p = primary.wire();
    let oldest = declare_and_write(&mut p);
    let on_primary = freshness(&mut p, oldest);
    let replica = common::node::Node::replica(&primary, 2, &rdir);
    assert_eq!(caught_up(&replica, oldest), on_primary);
    replica.stop();
    primary.stop();
}
