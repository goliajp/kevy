//! What a script may do on a running server, against Redis's rules: no
//! command that would stop the server or block the shard, `PUBLISH`
//! reaching subscribers on every shard, and one script cache whose flush
//! and evictions every shard follows.

use crate::lua_multishard::{Server, gate};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

fn resp(parts: &[&[u8]]) -> Vec<u8> {
    let mut buf = format!("*{}\r\n", parts.len()).into_bytes();
    for p in parts {
        buf.extend_from_slice(format!("${}\r\n", p.len()).as_bytes());
        buf.extend_from_slice(p);
        buf.extend_from_slice(b"\r\n");
    }
    buf
}

/// Read until `want` has arrived (or the read times out).
fn read_until(s: &mut TcpStream, want: &[u8]) -> Vec<u8> {
    let (mut got, mut chunk) = (Vec::new(), [0u8; 4096]);
    while !got.windows(want.len()).any(|w| w == want) {
        match s.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => got.extend_from_slice(&chunk[..n]),
        }
    }
    got
}

#[test]
fn shutdown_from_a_script_is_refused_and_the_server_stays_up() {
    let _g = gate();
    for shards in [1, 4] {
        let s = Server::start(shards);
        let r = s.req(&[b"EVAL", b"return redis.call('SHUTDOWN')", b"0"]);
        assert!(r.starts_with(b"-ERR This Redis command is not allowed from script"), "{r:?}");
        assert_eq!(s.req(&[b"PING"]), b"+PONG\r\n");
    }
}

#[test]
fn blocking_commands_in_a_script_answer_at_once() {
    let _g = gate();
    let s = Server::start(4);
    for script in [
        &b"return redis.call('BLPOP', KEYS[1], 0)"[..],
        b"return redis.call('BZPOPMIN', KEYS[1], 0)",
        b"return redis.call('XREAD', 'BLOCK', 0, 'STREAMS', KEYS[1], '$')",
    ] {
        assert_eq!(s.req(&[b"EVAL", script, b"1", b"nothing-here"]), b"$-1\r\n");
    }
    s.req(&[b"RPUSH", b"jobs", b"j1"]);
    let r = s.req(&[b"EVAL", b"return redis.call('BLPOP', KEYS[1], 0)", b"1", b"jobs"]);
    assert_eq!(r, b"*2\r\n$4\r\njobs\r\n$2\r\nj1\r\n");
}

#[test]
fn a_script_publish_reaches_every_subscriber() {
    let _g = gate();
    for shards in [1, 4] {
        let s = Server::start(shards);
        let mut subs = Vec::new();
        for (cmd, chan) in [(&b"SUBSCRIBE"[..], &b"news"[..]), (b"PSUBSCRIBE", b"ne*")] {
            let mut c = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            c.write_all(&resp(&[cmd, chan])).unwrap();
            read_until(&mut c, b":1\r\n");
            subs.push(c);
        }
        // a key on every shard, so the script runs on each in turn
        for key in ["a", "b", "c", "d", "e", "f"] {
            let r = s.req(&[
                b"EVAL",
                b"return redis.call('PUBLISH', 'news', KEYS[1])",
                b"1",
                key.as_bytes(),
            ]);
            assert_eq!(r, b":2\r\n", "{shards} shards, key {key}");
            let body = format!("$1\r\n{key}\r\n");
            for c in &mut subs {
                let got = read_until(c, body.as_bytes());
                assert!(got.ends_with(body.as_bytes()), "{shards} shards, key {key}: {got:?}");
            }
        }
        assert_eq!(
            s.req(&[b"EVAL", b"return redis.call('PUBLISH', 'quiet', 'x')", b"0"]),
            b":0\r\n"
        );
    }
}

#[test]
fn script_flush_resets_the_vm_on_every_shard() {
    let _g = gate();
    let s = Server::start(4);
    let keys: Vec<String> = (0..16).map(|i| format!("k{i}")).collect();
    for k in &keys {
        s.req(&[b"EVAL", b"rawset(_G, 'seen', KEYS[1])", b"1", k.as_bytes()]);
    }
    assert_eq!(s.req(&[b"SCRIPT", b"FLUSH"]), b"+OK\r\n");
    for k in &keys {
        let r = s.req(&[b"EVAL", b"return tostring(rawget(_G, 'seen'))", b"1", k.as_bytes()]);
        assert_eq!(r, b"$3\r\nnil\r\n", "the VM behind {k} kept a global across SCRIPT FLUSH");
    }
}

#[test]
fn eval_scripts_past_500_are_evicted_least_recently_used_first() {
    let _g = gate();
    let s = Server::start(4);
    assert_eq!(s.req(&[b"SCRIPT", b"FLUSH"]), b"+OK\r\n");
    let loaded = s.req(&[b"SCRIPT", b"LOAD", b"return 'kept'"]);
    for i in 0..=500 {
        let src = format!("return {i}");
        s.req(&[b"EVAL", src.as_bytes(), b"0"]);
    }
    let first = kevy_lua::sha1::hex(&kevy_lua::sha1::sha1(b"return 0"));
    let last = kevy_lua::sha1::hex(&kevy_lua::sha1::sha1(b"return 500"));
    let r = s.req(&[b"SCRIPT", b"EXISTS", &first, &last, &loaded[5..45]]);
    assert_eq!(r, b"*3\r\n:0\r\n:1\r\n:1\r\n");
    assert_eq!(
        s.req(&[b"EVALSHA", &first, b"0"]),
        b"-NOSCRIPT No matching script. Please use EVAL.\r\n"
    );
    let stats = String::from_utf8(s.req(&[b"INFO", b"stats"])).unwrap();
    assert!(stats.contains("evicted_scripts:1\r\n"), "{stats}");
    let memory = String::from_utf8(s.req(&[b"INFO", b"memory"])).unwrap();
    assert!(memory.contains("number_of_cached_scripts:501\r\n"), "{memory}");
}
