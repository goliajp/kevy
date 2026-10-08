//! What a write does to the clients parked on its key: it serves every
//! waiter its data can satisfy, oldest first, and a write that adds
//! nothing leaves them parked with their deadlines.

use std::io::Write;

use crate::blocking::{Server, read_reply, req, wait_for_blocked};

#[test]
fn a_write_that_adds_nothing_leaves_the_waiter_parked() {
    let srv = Server::start(1);
    let mut waiter = srv.connect();
    waiter.write_all(&req(&[b"BLPOP", b"q", b"0"])).unwrap();
    wait_for_blocked(&srv, 1);
    let mut w = srv.connect();
    // LPUSHX on a missing key and ZADD XX on a missing key write nothing
    w.write_all(&req(&[b"LPUSHX", b"q", b"x"])).unwrap();
    assert_eq!(read_reply(&mut w), b":0\r\n");
    w.write_all(&req(&[b"ZADD", b"q", b"XX", b"1", b"m"])).unwrap();
    assert_eq!(read_reply(&mut w), b":0\r\n");
    wait_for_blocked(&srv, 1);
    w.write_all(&req(&[b"RPUSH", b"q", b"v"])).unwrap();
    assert_eq!(read_reply(&mut w), b":1\r\n");
    assert_eq!(read_reply(&mut waiter), b"*2\r\n$1\r\nq\r\n$1\r\nv\r\n");
}

#[test]
fn a_waiter_kept_parked_still_times_out() {
    let srv = Server::start(1);
    let mut waiter = srv.connect();
    waiter.write_all(&req(&[b"BLPOP", b"q", b"0.3"])).unwrap();
    wait_for_blocked(&srv, 1);
    let mut w = srv.connect();
    w.write_all(&req(&[b"LPUSHX", b"q", b"x"])).unwrap();
    assert_eq!(read_reply(&mut w), b":0\r\n");
    assert_eq!(read_reply(&mut waiter), b"*-1\r\n");
}

#[test]
fn one_push_of_three_serves_three_waiters_oldest_first() {
    let srv = Server::start(1);
    let mut waiters = Vec::new();
    for n in 1..=3 {
        let mut c = srv.connect();
        c.write_all(&req(&[b"BLPOP", b"q", b"0"])).unwrap();
        wait_for_blocked(&srv, n);
        waiters.push(c);
    }
    let mut w = srv.connect();
    w.write_all(&req(&[b"RPUSH", b"q", b"a", b"b", b"c"])).unwrap();
    assert_eq!(read_reply(&mut w), b":3\r\n");
    for (c, v) in waiters.iter_mut().zip([b"a", b"b", b"c"]) {
        let want = [&b"*2\r\n$1\r\nq\r\n$1\r\n"[..], v, b"\r\n"].concat();
        assert_eq!(read_reply(c), want);
    }
    w.write_all(&req(&[b"LLEN", b"q"])).unwrap();
    assert_eq!(read_reply(&mut w), b":0\r\n");
}

#[test]
fn one_xadd_serves_every_xread_waiter() {
    let srv = Server::start(1);
    let mut w = srv.connect();
    w.write_all(&req(&[b"XADD", b"s", b"1-0", b"f", b"v"])).unwrap();
    assert_eq!(read_reply(&mut w), b"$3\r\n1-0\r\n");
    let mut waiters = Vec::new();
    for n in 1..=3 {
        let mut c = srv.connect();
        c.write_all(&req(&[b"XREAD", b"BLOCK", b"0", b"STREAMS", b"s", b"$"])).unwrap();
        wait_for_blocked(&srv, n);
        waiters.push(c);
    }
    w.write_all(&req(&[b"XADD", b"s", b"2-0", b"f", b"w"])).unwrap();
    assert_eq!(read_reply(&mut w), b"$3\r\n2-0\r\n");
    let want = b"*1\r\n*2\r\n$1\r\ns\r\n*1\r\n*2\r\n$3\r\n2-0\r\n*2\r\n$1\r\nf\r\n$1\r\nw\r\n";
    for c in &mut waiters {
        assert_eq!(read_reply(c), want);
    }
}

/// A client blocked on `key` (BLPOP, or BZPOPMIN for a sorted set) is
/// served by `feed`, a write that gives `key` data without pushing to it.
fn served_by(shards: usize, setup: &[&[&[u8]]], block: &[&[u8]], feed: &[&[u8]], want: &[u8]) {
    let srv = Server::start(shards);
    let mut w = srv.connect();
    for cmd in setup {
        w.write_all(&req(cmd)).unwrap();
        read_reply(&mut w);
    }
    let mut waiter = srv.connect();
    waiter.write_all(&req(block)).unwrap();
    wait_for_blocked(&srv, 1);
    w.write_all(&req(feed)).unwrap();
    read_reply(&mut w);
    assert_eq!(read_reply(&mut waiter), want, "{:?}", String::from_utf8_lossy(feed[0]));
}

const POPPED_V: &[u8] = b"*2\r\n$3\r\ndst\r\n$1\r\nv\r\n";

#[test]
fn a_move_copy_rename_or_store_onto_the_key_serves_its_waiter() {
    let src: &[&[u8]] = &[b"RPUSH", b"src", b"v"];
    let blpop: &[&[u8]] = &[b"BLPOP", b"dst", b"0"];
    served_by(1, &[src], blpop, &[b"LMOVE", b"src", b"dst", b"LEFT", b"RIGHT"], POPPED_V);
    served_by(1, &[src], blpop, &[b"RPOPLPUSH", b"src", b"dst"], POPPED_V);
    served_by(1, &[src], blpop, &[b"RENAME", b"src", b"dst"], POPPED_V);
    served_by(1, &[src], blpop, &[b"COPY", b"src", b"dst"], POPPED_V);
    served_by(1, &[src], blpop, &[b"SORT", b"src", b"ALPHA", b"STORE", b"dst"], POPPED_V);
    served_by(
        1,
        &[&[b"ZADD", b"zsrc", b"1", b"m"]],
        &[b"BZPOPMIN", b"dst", b"0"],
        &[b"ZUNIONSTORE", b"dst", b"1", b"zsrc"],
        b"*3\r\n$3\r\ndst\r\n$1\r\nm\r\n$1\r\n1\r\n",
    );
    served_by(
        1,
        &[],
        &[b"BZPOPMIN", b"dst", b"0"],
        &[b"GEOADD", b"dst", b"13.361389", b"38.115556", b"m"],
        b"*3\r\n$3\r\ndst\r\n$1\r\nm\r\n$16\r\n3479099956230698\r\n",
    );
}

#[test]
fn a_move_from_another_shard_serves_the_waiter() {
    let shard = |k: &[u8]| kevy_rt::shard_of_key(k, 4, kevy_persist::Routing::KevyHash);
    let src = (0..64)
        .map(|i| format!("src{i}").into_bytes())
        .find(|k| shard(k) != shard(b"dst"))
        .expect("a source key on another shard");
    let lmove: &[&[u8]] = &[b"LMOVE", &src, b"dst", b"LEFT", b"RIGHT"];
    served_by(4, &[&[b"RPUSH", &src, b"v"]], &[b"BLPOP", b"dst", b"0"], lmove, POPPED_V);
}

#[test]
fn a_served_blmove_feeds_the_clients_waiting_on_its_destination() {
    let srv = Server::start(1);
    let mut last = srv.connect();
    last.write_all(&req(&[b"BLPOP", b"b", b"0"])).unwrap();
    wait_for_blocked(&srv, 1);
    let mut mover = srv.connect();
    mover.write_all(&req(&[b"BLMOVE", b"a", b"b", b"LEFT", b"RIGHT", b"0"])).unwrap();
    wait_for_blocked(&srv, 2);
    let mut w = srv.connect();
    w.write_all(&req(&[b"RPUSH", b"a", b"x"])).unwrap();
    assert_eq!(read_reply(&mut w), b":1\r\n");
    assert_eq!(read_reply(&mut mover), b"$1\r\nx\r\n");
    assert_eq!(read_reply(&mut last), b"*2\r\n$1\r\nb\r\n$1\r\nx\r\n");
}

#[test]
fn a_move_inside_a_script_serves_the_waiter() {
    let script: &[u8] = b"return redis.call('LMOVE', KEYS[1], KEYS[2], 'LEFT', 'RIGHT')";
    let eval: &[&[u8]] = &[b"EVAL", script, b"2", b"src", b"dst"];
    served_by(1, &[&[b"RPUSH", b"src", b"v"]], &[b"BLPOP", b"dst", b"0"], eval, POPPED_V);
}
