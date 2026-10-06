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
