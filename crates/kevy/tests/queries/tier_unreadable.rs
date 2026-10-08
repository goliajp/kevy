//! A tiered server whose spill files lost their bytes: a read of a lost
//! cold value answers an error, whether the key lives on the connection's
//! shard or another, and so do COPY, RENAME and a read computed across
//! shards; nothing it could not read is written anywhere, INFO counts the
//! failures, and the server keeps serving.

use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::common;

const LOST: &[u8] = b"-ERR the value could not be read back from the cold tier\r\n";

fn cmd(s: &mut std::net::TcpStream, parts: &[&[u8]]) -> Vec<u8> {
    let mut v = format!("*{}\r\n", parts.len()).into_bytes();
    for p in parts {
        v.extend_from_slice(format!("${}\r\n", p.len()).as_bytes());
        v.extend_from_slice(p);
        v.extend_from_slice(b"\r\n");
    }
    s.write_all(&v).unwrap();
    let mut buf = Vec::new();
    loop {
        if let Some(n) = common::reply_len(&buf) {
            assert_eq!(n, buf.len(), "bytes past the reply");
            return buf;
        }
        let mut chunk = [0u8; 65536];
        let got = s.read(&mut chunk).unwrap();
        assert!(got > 0, "server closed mid-reply");
        buf.extend_from_slice(&chunk[..got]);
    }
}

fn gauge(s: &mut std::net::TcpStream, name: &str) -> u64 {
    let reply = String::from_utf8_lossy(&cmd(s, &[b"INFO"])).into_owned();
    reply
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{name}:")))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or_else(|| panic!("INFO has no {name}:\n{reply}"))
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

#[test]
fn lost_cold_values_answer_errors_on_every_path_and_move_nowhere() {
    let port = kevy_testnet::free_port();
    let dir = kevy_tmpdir::TmpDir::new("tier-unreadable-e2e");
    let stop = Arc::new(AtomicBool::new(false));
    let handle = {
        let (stop, dir) = (stop.clone(), dir.path().to_path_buf());
        std::thread::spawn(move || {
            kevy_rt::Runtime::builder(kevy::KevyCommands::sharded(8))
                .bind([127, 0, 0, 1], port)
                .shards(8)
                .with_data_dir(dir)
                .with_tier_budget(Some(256 * 1024))
                .run(stop)
                .unwrap();
        })
    };
    kevy_testnet::assert_listening(port, "the server under test");
    let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    c.set_read_timeout(Some(std::time::Duration::from_secs(8))).unwrap();

    let value = vec![b'v'; 8192];
    let keys: Vec<Vec<u8>> = (0..60).map(|i| format!("s:{i:02}").into_bytes()).collect();
    for k in &keys {
        assert_eq!(cmd(&mut c, &[b"SET", k, &value]), b"+OK\r\n");
    }
    common::until("keys to go cold", || gauge(&mut c, "cold_keys") > 0);
    common::at_rest("cold_keys", || gauge(&mut c, "cold_keys"));
    truncate_files(&dir.path().join("tier"));

    let lost: Vec<&Vec<u8>> = keys.iter().filter(|k| cmd(&mut c, &[b"GET", k]) == LOST).collect();
    assert!(!lost.is_empty(), "no key was cold when its spill file was cut");
    let src = lost[0].clone();

    // the targets spread over every shard: the same-shard COPY and the
    // two-step one both refuse
    for j in 0..16 {
        let dst = format!("c:{j}").into_bytes();
        assert_eq!(cmd(&mut c, &[b"COPY", &src, &dst]), LOST, "COPY to {j}");
        assert_eq!(cmd(&mut c, &[b"EXISTS", &dst]), b":0\r\n");
    }
    // a same-shard RENAME moves the stub without reading it; a
    // cross-shard one has to take the value and refuses
    let (mut at, mut refused) = (src.clone(), 0);
    for j in 0..16 {
        let dst = format!("r:{j}").into_bytes();
        let reply = cmd(&mut c, &[b"RENAME", &at, &dst]);
        if reply == b"+OK\r\n" {
            at = dst;
        } else {
            assert_eq!(reply, LOST, "RENAME to {j}");
            assert_eq!(cmd(&mut c, &[b"EXISTS", &dst]), b":0\r\n");
            refused += 1;
        }
    }
    assert!(refused > 0, "no RENAME crossed shards");
    assert_eq!(cmd(&mut c, &[b"EXISTS", &at]), b":1\r\n", "the lost key stays where it was");
    for other in [b"x:1".as_slice(), b"x:2", b"x:3", b"x:4"] {
        assert_eq!(cmd(&mut c, &[b"SET", other, b"abc"]), b"+OK\r\n");
        assert_eq!(cmd(&mut c, &[b"LCS", &at, other]), LOST);
    }

    assert!(gauge(&mut c, "cold_read_errors_total") > 0);
    assert_eq!(cmd(&mut c, &[b"DEL", &at]), b":1\r\n", "a lost value can still be deleted");
    assert_eq!(cmd(&mut c, &[b"PING"]), b"+PONG\r\n");

    stop.store(true, Ordering::SeqCst);
    let _ = std::net::TcpStream::connect(("127.0.0.1", port));
    handle.join().unwrap();
}
