//! A replica of a tiered primary, both real processes with tiering on:
//! the full sync carries values that were on disk on the primary, the
//! stream after it carries writes to cold values of every type, and the
//! replica's own cold values answer the same. Compared by PREFIX.DIGEST,
//! which folds every type's content.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const SHARDS: usize = 2;
const KEYS: usize = 60;
/// String and hash values large enough that the data is twice the budget
/// and more, over a budget that clears each shard's working memory (the
/// vlog keeps up to 256 KiB of samples per shard for its next dictionary,
/// the AOF its buffers): a budget below that refuses writes for good.
const STR_LEN: usize = 48_000;
const HASH_LEN: usize = 24_000;
const PREFIXES: [&str; 7] = ["s:", "h:", "l:", "st:", "z:", "x:", "a:"];

struct Node {
    child: Child,
    port: u16,
}

impl Node {
    fn start(dir: &std::path::Path, replication: &str) -> Node {
        let port = kevy_testnet::free_port();
        let config = dir.join("kevy.toml");
        std::fs::write(
            &config,
            format!("[tiering]\nbudget = \"2mb\"\n\n[replication]\n{replication}"),
        )
        .unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_kevy"))
            .args(["--port", &port.to_string(), "--threads", &SHARDS.to_string(), "--dir"])
            .arg(dir.join("data"))
            .arg("--config")
            .arg(&config)
            .env("KEVY_IO_URING", "0")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn kevy");
        kevy_testnet::assert_listening(port, "a tiered node");
        Node { child, port }
    }

    fn call(&self, args: &[&[u8]]) -> Vec<u8> {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut req = format!("*{}\r\n", args.len()).into_bytes();
        for a in args {
            req.extend_from_slice(format!("${}\r\n", a.len()).as_bytes());
            req.extend_from_slice(a);
            req.extend_from_slice(b"\r\n");
        }
        s.write_all(&req).unwrap();
        let mut buf = Vec::new();
        while reply_len(&buf).is_none() {
            let mut chunk = [0u8; 65536];
            let n = s.read(&mut chunk).unwrap();
            assert!(n > 0, "closed before the reply");
            buf.extend_from_slice(&chunk[..n]);
        }
        buf
    }

    /// One command's reply. A growing write refused while demotion catches
    /// up with a burst (the tiering guide's `-OOM` past budget × 1.05) is
    /// sent again, as a client of a tiered server does; nothing here
    /// expects that refusal as an answer.
    fn line(&self, cmd: &str) -> String {
        let words: Vec<&[u8]> = cmd.split(' ').map(str::as_bytes).collect();
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let reply = String::from_utf8_lossy(&self.call(&words)).into_owned();
            if !reply.starts_with("-OOM") || Instant::now() > deadline {
                return reply;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn info(&self, field: &str) -> u64 {
        let info = self.line("INFO");
        info.lines()
            .find_map(|l| l.strip_prefix(&format!("{field}:")))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or_else(|| panic!("INFO has no {field}"))
    }

    fn digests(&self) -> Vec<String> {
        PREFIXES.iter().map(|p| self.line(&format!("PREFIX.DIGEST {p}"))).collect()
    }

    /// SIGTERM, so the log is fsynced before the process exits.
    fn stop(mut self) {
        // SAFETY: kill(2) on the child this test started and still owns.
        assert_eq!(unsafe { kevy_sys::os::kill(self.child.id() as i32, 15) }, 0);
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "the node did not stop on SIGTERM");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Node {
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

fn fill(p: &Node) {
    let pad = |n: usize| "v".repeat(n);
    for i in 0..KEYS {
        assert_eq!(p.line(&format!("SET s:{i} {}", pad(STR_LEN))), "+OK\r\n");
        p.line(&format!("HSET h:{i} f1 {} f2 {i}", pad(HASH_LEN)));
        let items: Vec<String> = (0..50).map(|j| format!("item-{i}-{j}-{}", pad(40))).collect();
        p.line(&format!("RPUSH l:{i} {}", items.join(" ")));
        p.line(&format!("SADD st:{i} {}", items.join(" ")));
        let scored: Vec<String> =
            items.iter().enumerate().map(|(j, m)| format!("{j} {m}")).collect();
        p.line(&format!("ZADD z:{i} {}", scored.join(" ")));
        p.line(&format!("ARSET a:{i} 0 {}", items.join(" ")));
        for (j, item) in items.iter().enumerate().take(21).skip(1) {
            p.line(&format!("XADD x:{i} {j}-0 f {item}"));
        }
        p.line(&format!("XGROUP CREATE x:{i} g 0"));
        p.line(&format!("XREADGROUP GROUP g c COUNT 5 STREAMS x:{i} >"));
    }
}

#[test]
fn a_replica_of_a_tiered_primary_holds_what_the_primary_holds() {
    let pdir = kevy_tmpdir::TmpDir::new("tier-replica-primary");
    let rdir = kevy_tmpdir::TmpDir::new("tier-replica-replica");
    let base = kevy_testnet::free_port_block(SHARDS);
    let role = format!("role = \"primary\"\nlisten_port_base = {base}\n");
    let primary = Node::start(pdir.path(), &role);
    fill(&primary);
    // a restart empties the replication backlog, so the replica can only
    // catch up through a snapshot of the cold values
    primary.stop();
    let primary = Node::start(pdir.path(), &role);
    until("most of the primary to go cold", || primary.info("cold_keys") > (KEYS * 4) as u64);

    let rbase = kevy_testnet::free_port_block(SHARDS);
    let replica = Node::start(
        rdir.path(),
        &format!(
            "role = \"replica\"\nupstream = \"127.0.0.1:{base}\"\nlisten_port_base = {rbase}\n"
        ),
    );
    let keys = primary.line("DBSIZE");
    until("the full sync", || replica.line("DBSIZE") == keys);
    until("the replica to hold the primary's values", || replica.digests() == primary.digests());

    // writes to values that are cold on the primary reach the replica
    for i in 0..KEYS {
        primary.line(&format!("APPEND s:{i} tail"));
        primary.line(&format!("HSET h:{i} f3 new"));
        primary.line(&format!("LPUSH l:{i} head"));
        primary.line(&format!("SREM st:{i} item-{i}-3-{}", "v".repeat(40)));
        primary.line(&format!("ZINCRBY z:{i} 100 item-{i}-4-{}", "v".repeat(40)));
        primary.line(&format!("ARSET a:{i} 1000 late"));
        primary.line(&format!("XACK x:{i} g 2-0"));
        primary.line(&format!("XADD x:{i} 500-0 f late"));
    }
    until("the replica to take every write", || replica.digests() == primary.digests());
    until("the replica's own values to go cold", || replica.info("cold_keys") > (KEYS * 4) as u64);
    assert_eq!(replica.digests(), primary.digests(), "the replica's cold values answer the same");
    // expected values, not only agreement: a defect both nodes share
    // would agree with itself
    let v40 = "v".repeat(40);
    assert_eq!(replica.line("STRLEN s:7"), format!(":{}\r\n", STR_LEN + 4));
    assert_eq!(replica.line("HGET h:7 f2"), "$1\r\n7\r\n");
    assert_eq!(replica.line("HLEN h:7"), ":3\r\n");
    assert_eq!(replica.line("LLEN l:7"), ":51\r\n");
    assert_eq!(replica.line("SCARD st:7"), ":49\r\n");
    assert_eq!(replica.line(&format!("ZSCORE z:7 item-7-4-{v40}")), "$3\r\n104\r\n");
    assert_eq!(replica.line("ZCARD z:7"), ":50\r\n");
    assert_eq!(replica.line("ARCOUNT a:7"), ":51\r\n");
    assert_eq!(replica.line("ARGET a:7 1000"), "$4\r\nlate\r\n");
    assert_eq!(replica.line("XLEN x:7"), ":21\r\n");
    assert!(replica.line("XPENDING x:7 g").starts_with("*4\r\n:4\r\n"), "four left pending");
    assert_eq!(
        replica.line("LRANGE l:7 0 1"),
        format!("*2\r\n$4\r\nhead\r\n$49\r\nitem-7-0-{}\r\n", "v".repeat(40))
    );
}
