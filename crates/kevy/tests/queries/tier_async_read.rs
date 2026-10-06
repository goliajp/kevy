//! Cold reads off the shard thread: a pipelined GET of a cold key answers
//! its value, in order with the commands after it, and on the io_uring
//! reactor the keys local to the connection's shard are read without
//! stalling it (counted by `staged_reads_total`).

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
    // each GET with an ECHO behind it in one write: the ECHO must not
    // overtake a GET waiting on its read
    let mut batch = Vec::new();
    for i in 0..80u32 {
        batch.extend(req(&[b"GET", format!("k{i}").as_bytes()]));
        batch.extend(req(&[b"ECHO", format!("after-{i}").as_bytes()]));
    }
    s.write_all(&batch).unwrap();
    let got = replies(&mut s, 160);
    for i in 0..80u32 {
        let v = value(i);
        let mut want = format!("${}\r\n", v.len()).into_bytes();
        want.extend_from_slice(&v);
        want.extend_from_slice(b"\r\n");
        assert_eq!(got[2 * i as usize], want, "GET k{i}");
        let echo = format!("after-{i}");
        assert_eq!(got[2 * i as usize + 1], format!("${}\r\n{echo}\r\n", echo.len()).into_bytes());
    }
    if cfg!(target_os = "linux") && std::env::var("KEVY_IO_URING").as_deref() != Ok("0") {
        assert!(gauge(&mut s, "staged_reads_total") > 0, "no cold read went off the shard");
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    drop(std::net::TcpStream::connect(("127.0.0.1", port)));
    handle.join().unwrap();
}
