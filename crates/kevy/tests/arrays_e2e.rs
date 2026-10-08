//! Arrays across a restart (from the log, from a rewritten log, from a
//! snapshot) and to a replica (on the stream, and in a full sync): every
//! value at its index, the insert cursor and the deadline come back.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use common::Wire;

/// Run a two-shard server on `dir`, with or without an AOF, for the
/// length of `body`.
fn run(dir: &std::path::Path, aof: bool, body: impl FnOnce(&mut Wire)) {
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

/// Arrays on both shards, with values past one rewrite frame, an index
/// above `i64::MAX`, a moved cursor and a deadline.
fn write(c: &mut Wire) {
    let vals: Vec<String> = (0..150).map(|i| format!("v{i}")).collect();
    let mut set = vec!["ARSET", "big", "10"];
    set.extend(vals.iter().map(String::as_str));
    assert_eq!(c.call(&set), b":150\r\n");
    assert_eq!(c.call(&["ARMSET", "far", "3", "x", "9223372036854775813", "y"]), b":2\r\n");
    assert_eq!(c.call(&["ARSEEK", "far", "18446744073709551615"]), b":1\r\n");
    assert_eq!(c.call(&["ARRING", "ring", "3", "a", "b", "c", "d"]), b":0\r\n");
    assert_eq!(c.call(&["PEXPIRE", "ring", "3600000"]), b":1\r\n");
}

/// What `write` left, as the commands that read it answer.
fn read(c: &mut Wire) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for key in ["big", "far", "ring"] {
        out.push(c.call(&["ARSCAN", key, "0", "18446744073709551614"]));
        out.push(c.call(&["ARNEXT", key]));
        out.push(c.call(&["ARINFO", key]));
    }
    let ttl = c.call(&["PTTL", "ring"]);
    out.push(vec![u8::from(ttl.starts_with(b":") && ttl != b":-1\r\n")]);
    out
}

#[test]
fn arrays_survive_a_restart_from_the_log() {
    let dir = kevy_tmpdir::unique_dir("arrays-aof");
    let mut before = Vec::new();
    run(&dir, true, |c| {
        write(c);
        before = read(c);
    });
    run(&dir, true, |c| assert_eq!(read(c), before));
    drop(std::fs::remove_dir_all(&dir));
}

#[test]
fn arrays_survive_a_rewritten_log() {
    let dir = kevy_tmpdir::unique_dir("arrays-rw");
    let mut before = Vec::new();
    run(&dir, true, |c| {
        write(c);
        before = read(c);
        assert_eq!(
            c.call(&["BGREWRITEAOF"]),
            b"+Background append only file rewriting started\r\n"
        );
        let has = |aof: &[u8], verb: &[u8]| aof.windows(verb.len()).any(|w| w == verb);
        let logs =
            || [0, 1].map(|i| std::fs::read(dir.join(format!("aof-{i}.aof"))).unwrap_or_default());
        common::until("both logs rewritten to ARMSET", || {
            let logs = logs();
            logs.iter().all(|l| !has(l, b"ARSET") && !has(l, b"ARRING"))
                && logs.iter().any(|l| has(l, b"ARMSET"))
        });
    });
    run(&dir, true, |c| assert_eq!(read(c), before));
    drop(std::fs::remove_dir_all(&dir));
}

#[test]
fn arrays_survive_a_snapshot() {
    let dir = kevy_tmpdir::unique_dir("arrays-snap");
    let mut before = Vec::new();
    run(&dir, false, |c| {
        write(c);
        before = read(c);
        assert_eq!(c.call(&["SAVE"]), b"+OK\r\n");
    });
    run(&dir, false, |c| assert_eq!(read(c), before));
    drop(std::fs::remove_dir_all(&dir));
}

#[test]
fn a_replica_holds_the_arrays_on_the_stream_and_after_a_full_sync() {
    let (pdir, rdir, ldir) = (
        kevy_tmpdir::TmpDir::new("arrays-p"),
        kevy_tmpdir::TmpDir::new("arrays-r"),
        kevy_tmpdir::TmpDir::new("arrays-l"),
    );
    let primary = common::node::Node::primary(2, &pdir);
    let streamed = common::node::Node::replica(&primary, 2, &rdir);
    let mut p = primary.wire();
    assert_eq!(p.call(&["SET", "probe", "1"]), b"+OK\r\n");
    let mut r = streamed.wire();
    common::until("the replica to connect", || r.call(&["GET", "probe"]) == b"$1\r\n1\r\n");
    write(&mut p);
    let on_primary = read(&mut p);
    common::until("the stream to arrive", || read(&mut r) == on_primary);
    let late = common::node::Node::replica(&primary, 2, &ldir);
    let mut l = late.wire();
    common::until("the full sync", || read(&mut l) == on_primary);
    late.stop();
    streamed.stop();
    primary.stop();
}
