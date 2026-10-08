//! Cold reads off the shard thread: a pipelined GET of a cold key answers
//! its value, in order with the commands after it, and on io_uring (or
//! on reader threads, given a spare core) every cold key, whether the
//! connection's shard owns it or another shard does, is read without
//! stalling its shard (counted by `staged_reads_total`).

use std::io::{Read, Write};

use super::common;

fn req(parts: &[&[u8]]) -> Vec<u8> {
    let mut v = format!("*{}\r\n", parts.len()).into_bytes();
    for p in parts {
        v.extend_from_slice(format!("${}\r\n", p.len()).as_bytes());
        v.extend_from_slice(p);
        v.extend_from_slice(b"\r\n");
    }
    v
}

/// `n` complete replies off `s`.
fn replies(s: &mut std::net::TcpStream, n: usize) -> Vec<Vec<u8>> {
    let mut buf = Vec::new();
    let mut out = Vec::new();
    while out.len() < n {
        while let Some(len) = common::reply_len(&buf) {
            out.push(buf.drain(..len).collect());
            if out.len() == n {
                assert!(buf.is_empty(), "bytes past the last reply");
                return out;
            }
        }
        let mut chunk = [0u8; 65536];
        let got = s.read(&mut chunk).unwrap();
        assert!(got > 0, "server closed mid-reply");
        buf.extend_from_slice(&chunk[..got]);
    }
    out
}

fn bulk(v: &[u8]) -> Vec<u8> {
    let mut b = format!("${}\r\n", v.len()).into_bytes();
    b.extend_from_slice(v);
    b.extend_from_slice(b"\r\n");
    b
}

fn gauge(s: &mut std::net::TcpStream, name: &str) -> u64 {
    s.write_all(&req(&[b"INFO"])).unwrap();
    let reply = String::from_utf8_lossy(&replies(s, 1)[0]).into_owned();
    reply
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{name}:")))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or_else(|| panic!("INFO has no {name}:\n{reply}"))
}

#[test]
fn pipelined_reads_of_cold_keys_answer_in_order() {
    let port = kevy_testnet::free_port();
    let dir = kevy_tmpdir::TmpDir::new("tier-async-read");
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (stop_t, dir_t) = (stop.clone(), dir.path().to_path_buf());
    let handle = std::thread::spawn(move || {
        let rt = kevy_rt::Runtime::builder(kevy::KevyCommands::sharded(4))
            .bind([127, 0, 0, 1], port)
            .shards(4)
            .with_data_dir(dir_t)
            .with_tier_budget(Some(256 * 1024));
        rt.run(stop_t).unwrap();
    });
    kevy_testnet::assert_listening(port, "the tiered server");
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(std::time::Duration::from_secs(8))).unwrap();
    let value = |i: u32| format!("{i:04}").repeat(2048).into_bytes();
    for i in 0..80u32 {
        s.write_all(&req(&[b"SET", format!("k{i}").as_bytes(), &value(i)])).unwrap();
        assert_eq!(replies(&mut s, 1)[0], b"+OK\r\n");
    }
    common::until("values to go cold", || gauge(&mut s, "cold_keys") >= 40);
    let cold_before = gauge(&mut s, "cold_keys");
    // each GET with an ECHO behind it in one write: the ECHO must not
    // overtake a GET waiting on its read
    let mut batch = Vec::new();
    for i in 0..40u32 {
        batch.extend(req(&[b"GET", format!("k{i}").as_bytes()]));
        batch.extend(req(&[b"ECHO", format!("after-{i}").as_bytes()]));
    }
    s.write_all(&batch).unwrap();
    let got = replies(&mut s, 80);
    for i in 0..40u32 {
        assert_eq!(got[2 * i as usize], bulk(&value(i)), "GET k{i}");
        let echo = format!("after-{i}");
        assert_eq!(got[2 * i as usize + 1], bulk(echo.as_bytes()));
    }
    // a write behind a read waiting on its record: the read answers the
    // old value and the commands after it see the write
    let mut batch = Vec::new();
    for i in 40..80u32 {
        let k = format!("k{i}");
        batch.extend(req(&[b"GET", k.as_bytes()]));
        if i % 2 == 0 {
            batch.extend(req(&[b"SET", k.as_bytes(), b"new"]));
        } else {
            batch.extend(req(&[b"DEL", k.as_bytes()]));
        }
        batch.extend(req(&[b"GET", k.as_bytes()]));
    }
    s.write_all(&batch).unwrap();
    let got = replies(&mut s, 120);
    for i in 40..80u32 {
        let at = 3 * (i - 40) as usize;
        assert_eq!(got[at], bulk(&value(i)), "GET k{i} before the write");
        let (wrote, after): (&[u8], Vec<u8>) =
            if i % 2 == 0 { (b"+OK\r\n", bulk(b"new")) } else { (b":1\r\n", b"$-1\r\n".to_vec()) };
        assert_eq!(got[at + 1], wrote, "write of k{i}");
        assert_eq!(got[at + 2], after, "GET k{i} after the write");
    }
    // every cold key was read once, local or forwarded, each off the
    // shard that owns it (each shard publishes its count on its tick):
    // on io_uring, or on reader threads when a core is left over for them
    let uring = cfg!(target_os = "linux") && std::env::var("KEVY_IO_URING").as_deref() != Ok("0");
    let spare = std::thread::available_parallelism().is_ok_and(|n| n.get() > 4);
    if uring || spare {
        common::until("every cold read counted as staged", || {
            gauge(&mut s, "staged_reads_total") >= cold_before
        });
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    drop(std::net::TcpStream::connect(("127.0.0.1", port)));
    handle.join().unwrap();
}
