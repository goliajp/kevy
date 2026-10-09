//! A tiered server restarted on another shard count: the values that were
//! on disk when it stopped come back whole on the new layout, and go cold
//! again there. Compared with the digest taken before the first stop and
//! with values written down here.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const KEYS: usize = 60;
/// String and hash values large enough that the data is twice the budget
/// and more, over a budget that clears each shard's working memory (the
/// vlog keeps up to 256 KiB of samples per shard for its next dictionary,
/// the AOF its buffers): a budget below that refuses writes for good.
const STR_LEN: usize = 48_000;
const HASH_LEN: usize = 24_000;
const PREFIXES: [&str; 6] = ["s:", "h:", "l:", "st:", "z:", "a:"];

struct Server {
    child: Child,
    port: u16,
}

impl Server {
    fn start(dir: &std::path::Path, shards: usize) -> Server {
        let port = kevy_testnet::free_port();
        let child = Command::new(env!("CARGO_BIN_EXE_kevy"))
            .args(["--port", &port.to_string(), "--threads", &shards.to_string(), "--dir"])
            .arg(dir)
            .env("KEVY_TIER_BUDGET", "3mb")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn kevy");
        kevy_testnet::assert_listening(port, "a tiered server");
        Server { child, port }
    }

    /// One command's reply. A growing write refused while demotion catches
    /// up with a burst (the tiering guide's `-OOM` past budget × 1.05) is
    /// sent again, as a client of a tiered server does; nothing here
    /// expects that refusal as an answer.
    fn line(&self, cmd: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let reply = self.line_once(cmd);
            if !reply.starts_with("-OOM") || Instant::now() > deadline {
                return reply;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn line_once(&self, cmd: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let words: Vec<&str> = cmd.split(' ').collect();
        let mut req = format!("*{}\r\n", words.len());
        for w in &words {
            req.push_str(&format!("${}\r\n{w}\r\n", w.len()));
        }
        s.write_all(req.as_bytes()).unwrap();
        let mut buf = Vec::new();
        while reply_len(&buf).is_none() {
            let mut chunk = [0u8; 65536];
            let n = s.read(&mut chunk).unwrap();
            assert!(n > 0, "closed before the reply to {cmd}");
            buf.extend_from_slice(&chunk[..n]);
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    fn cold_keys(&self) -> u64 {
        let info = self.line("INFO");
        info.lines()
            .find_map(|l| l.strip_prefix("cold_keys:"))
            .and_then(|v| v.trim().parse().ok())
            .expect("INFO has cold_keys")
    }

    fn digests(&self) -> Vec<String> {
        PREFIXES.iter().map(|p| self.line(&format!("PREFIX.DIGEST {p}"))).collect()
    }

    /// `SHUTDOWN`, then wait for the process to go.
    fn stop(mut self) {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        let _ = s.write_all(b"*1\r\n$8\r\nSHUTDOWN\r\n");
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "the server did not shut down");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The length of the first whole RESP2 reply in `b`, if it has arrived.
fn reply_len(b: &[u8]) -> Option<usize> {
    let line_end = b.windows(2).position(|w| w == b"\r\n")?;
    let head = std::str::from_utf8(&b[1..line_end]).ok()?;
    match b.first()? {
        b'+' | b'-' | b':' => Some(line_end + 2),
        b'$' => {
            let n: i64 = head.parse().ok()?;
            let len = if n < 0 { line_end + 2 } else { line_end + 2 + n as usize + 2 };
            (b.len() >= len).then_some(len)
        }
        b'*' => {
            let n: i64 = head.parse().ok()?;
            let mut at = line_end + 2;
            for _ in 0..n.max(0) {
                at += reply_len(&b[at..])?;
            }
            Some(at)
        }
        _ => None,
    }
}

fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ok() {
        assert!(Instant::now() < deadline, "{what} never happened");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A member about as large, per collection, as the string and hash
/// values: demotion then takes keys of every type, not only the largest,
/// so "most values cold" holds on any shard count.
fn item(i: usize, j: usize) -> String {
    format!("item-{i}-{j}-{}", "v".repeat(400))
}

fn bulk(v: &str) -> String {
    format!("${}\r\n{v}\r\n", v.len())
}

/// Values written down, checked key by key.
fn check(s: &Server) {
    for i in [0, 17, 59] {
        assert_eq!(s.line(&format!("STRLEN s:{i}")), format!(":{STR_LEN}\r\n"));
        assert_eq!(s.line(&format!("HGET h:{i} f2")), bulk(&i.to_string()));
        assert_eq!(s.line(&format!("LINDEX l:{i} 49")), bulk(&item(i, 49)));
        assert_eq!(s.line(&format!("SISMEMBER st:{i} {}", item(i, 30))), ":1\r\n");
        assert_eq!(s.line(&format!("ZSCORE z:{i} {}", item(i, 12))), "$2\r\n12\r\n");
        assert_eq!(s.line(&format!("ARGET a:{i} 3")), bulk(&item(i, 3)));
    }
}

#[test]
fn a_tiered_server_restarts_whole_on_another_shard_count() {
    let dir = kevy_tmpdir::TmpDir::new("tier-reshard");
    let s = Server::start(dir.path(), 4);
    for i in 0..KEYS {
        assert_eq!(s.line(&format!("SET s:{i} {}", "v".repeat(STR_LEN))), "+OK\r\n");
        s.line(&format!("HSET h:{i} f1 {} f2 {i}", "v".repeat(HASH_LEN)));
        let items: Vec<String> = (0..50).map(|j| item(i, j)).collect();
        s.line(&format!("RPUSH l:{i} {}", items.join(" ")));
        s.line(&format!("SADD st:{i} {}", items.join(" ")));
        let scored: Vec<String> =
            items.iter().enumerate().map(|(j, m)| format!("{j} {m}")).collect();
        s.line(&format!("ZADD z:{i} {}", scored.join(" ")));
        s.line(&format!("ARSET a:{i} 0 {}", items.join(" ")));
    }
    until("most values to go cold", || s.cold_keys() > (KEYS * 3) as u64);
    let digests = s.digests();
    check(&s);
    s.stop();

    for shards in [2, 4] {
        let s = Server::start(dir.path(), shards);
        assert_eq!(s.line("DBSIZE"), format!(":{}\r\n", KEYS * 6), "{shards} shards");
        assert_eq!(s.digests(), digests, "{shards} shards");
        check(&s);
        until("values to go cold again", || s.cold_keys() > (KEYS * 3) as u64);
        assert_eq!(s.digests(), digests, "{shards} shards, cold again");
        check(&s);
        s.stop();
    }
}
