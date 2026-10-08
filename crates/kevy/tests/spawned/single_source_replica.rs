//! A replica in single-source mode (one upstream stream, one runner
//! fanning it out) on more shards than its primary: every key it holds
//! must sit on the shard its own clients' commands reach, both for the
//! keys the full sync carried and for those the stream carried after.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const KEYS: usize = 200;

struct Node {
    child: Child,
    port: u16,
}

impl Node {
    fn start(dir: &std::path::Path, shards: usize, replication: &str) -> Node {
        let port = kevy_testnet::free_port();
        let config = dir.join("kevy.toml");
        std::fs::write(&config, format!("[replication]\n{replication}")).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_kevy"))
            .args(["--port", &port.to_string(), "--threads", &shards.to_string(), "--dir"])
            .arg(dir.join("data"))
            .arg("--config")
            .arg(&config)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn kevy");
        kevy_testnet::assert_listening(port, "a replication node");
        Node { child, port }
    }

    fn line(&self, cmd: &str) -> String {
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
            let mut chunk = [0u8; 4096];
            let n = s.read(&mut chunk).unwrap();
            assert!(n > 0, "closed before the reply to {cmd}");
            buf.extend_from_slice(&chunk[..n]);
        }
        String::from_utf8_lossy(&buf).into_owned()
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

fn bulk(v: &str) -> String {
    format!("${}\r\n{v}\r\n", v.len())
}

#[test]
fn a_single_source_replica_answers_every_key_it_holds() {
    let pdir = kevy_tmpdir::TmpDir::new("single-source-primary");
    let rdir = kevy_tmpdir::TmpDir::new("single-source-replica");
    let base = kevy_testnet::free_port_block(1);
    let primary =
        Node::start(pdir.path(), 1, &format!("role = \"primary\"\nlisten_port_base = {base}\n"));
    for i in 0..KEYS {
        assert_eq!(primary.line(&format!("SET before:{i} v{i}")), "+OK\r\n");
    }
    // a replica listens for its own replicas too; left at the default,
    // client port + 10000, a test port lands in the kernel's ephemeral range
    let rbase = kevy_testnet::free_port_block(4);
    let replica = Node::start(
        rdir.path(),
        4,
        &format!(
            "role = \"replica\"\nupstream = \"127.0.0.1:{base}\"\nsingle_source = true\nlisten_port_base = {rbase}\n"
        ),
    );
    until("the full sync", || replica.line("DBSIZE") == format!(":{KEYS}\r\n"));
    for i in 0..KEYS {
        assert_eq!(primary.line(&format!("SET after:{i} w{i}")), "+OK\r\n");
    }
    until("the stream", || replica.line("DBSIZE") == format!(":{}\r\n", 2 * KEYS));
    for i in 0..KEYS {
        assert_eq!(replica.line(&format!("GET before:{i}")), bulk(&format!("v{i}")), "before:{i}");
        assert_eq!(replica.line(&format!("GET after:{i}")), bulk(&format!("w{i}")), "after:{i}");
    }
}
