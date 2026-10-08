//! SAVE, BGSAVE and BGREWRITEAOF share a shard's one persist worker and
//! answer as Redis does in each state. Two commands written in one
//! segment run in one reactor batch, before any completion is taken, so
//! the second always meets the first's job still in flight.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::common;

static START_GATE: Mutex<()> = Mutex::new(());

const SAVE_RUNNING: &[u8] = b"-ERR Background save already in progress\r\n";
const BGSAVE_STARTED: &[u8] = b"+Background saving started\r\n";
const BGSAVE_SCHEDULED: &[u8] = b"+Background saving scheduled\r\n";
const REWRITE_STARTED: &[u8] = b"+Background append only file rewriting started\r\n";
const REWRITE_SCHEDULED: &[u8] = b"+Background append only file rewriting scheduled\r\n";
const REWRITE_RUNNING: &[u8] =
    b"-ERR Background append only file rewriting already in progress\r\n";

struct Server {
    port: u16,
    dir: std::path::PathBuf,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    fn start(nshards: usize) -> Self {
        let _gate = START_GATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let port = kevy_testnet::free_port();
        let dir = kevy_tmpdir::unique_dir("save-queue");
        let stop = Arc::new(AtomicBool::new(false));
        let (stop_t, dir_t) = (stop.clone(), dir.clone());
        let handle = std::thread::spawn(move || {
            let rt = kevy_rt::Runtime::builder(kevy::KevyCommands::sharded(nshards))
                .bind([127, 0, 0, 1], port)
                .shards(nshards)
                .with_data_dir(dir_t);
            rt.run(stop_t).unwrap();
        });
        kevy_testnet::assert_listening(port, "the server under test");
        let s = Self { port, dir, stop, handle: Some(handle) };
        let mut c = s.connect();
        let values: Vec<String> = (0..2000).map(|i| format!("v{i}")).collect();
        for chunk in values.chunks(500) {
            let mut cmd = vec!["RPUSH".to_string(), "l".to_string()];
            cmd.extend(chunk.iter().cloned());
            send(&mut c, &[cmd.iter().map(String::as_str).collect()]);
            reply(&mut c, &mut Vec::new());
        }
        s
    }

    fn connect(&self) -> std::net::TcpStream {
        let s = std::net::TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
        s
    }

    fn info(&self) -> String {
        let mut c = self.connect();
        send(&mut c, &[vec!["INFO", "persistence"]]);
        String::from_utf8_lossy(&reply(&mut c, &mut Vec::new())).into_owned()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Every command in `cmds` in one write.
fn send(c: &mut std::net::TcpStream, cmds: &[Vec<&str>]) {
    let mut out = Vec::new();
    for parts in cmds {
        out.extend_from_slice(format!("*{}\r\n", parts.len()).as_bytes());
        for p in parts {
            out.extend_from_slice(format!("${}\r\n{p}\r\n", p.len()).as_bytes());
        }
    }
    c.write_all(&out).unwrap();
}

fn reply(c: &mut std::net::TcpStream, buf: &mut Vec<u8>) -> Vec<u8> {
    loop {
        if let Some(n) = common::reply_len(buf) {
            return buf.drain(..n).collect();
        }
        let mut chunk = [0u8; 4096];
        let n = c.read(&mut chunk).unwrap();
        assert!(n > 0, "closed mid-reply");
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// The replies to `cmds`, sent in one write.
fn pipelined(s: &Server, cmds: &[Vec<&str>]) -> Vec<Vec<u8>> {
    let mut c = s.connect();
    send(&mut c, cmds);
    let mut buf = Vec::new();
    cmds.iter().map(|_| reply(&mut c, &mut buf)).collect()
}

fn rewrites(s: &Server) -> u64 {
    let info = s.info();
    let n = info.lines().find_map(|l| l.strip_prefix("aof_rewrites_total:"));
    n.expect("INFO persistence has aof_rewrites_total").trim().parse().unwrap()
}

#[test]
fn a_save_while_one_runs_is_refused() {
    let s = Server::start(1);
    let got = pipelined(&s, &[vec!["BGSAVE"], vec!["BGSAVE"], vec!["SAVE"]]);
    assert_eq!(got, [BGSAVE_STARTED, SAVE_RUNNING, SAVE_RUNNING]);
}

#[test]
fn a_rewrite_waits_behind_a_running_save() {
    let s = Server::start(1);
    let before = rewrites(&s);
    let got = pipelined(&s, &[vec!["BGSAVE"], vec!["BGREWRITEAOF"]]);
    assert_eq!(got, [BGSAVE_STARTED, REWRITE_SCHEDULED]);
    common::until("the queued rewrite", || rewrites(&s) > before);
}

#[test]
fn a_bgsave_while_a_rewrite_runs_is_refused_unless_scheduled() {
    let s = Server::start(1);
    let dump = s.dir.join("dump-0.rdb");
    let got = pipelined(
        &s,
        &[vec!["BGREWRITEAOF"], vec!["BGREWRITEAOF"], vec!["BGSAVE"], vec!["BGSAVE", "SCHEDULE"]],
    );
    let refused: &[u8] = b"-ERR Another child process is active (AOF?): can't BGSAVE right now. \
Use BGSAVE SCHEDULE in order to schedule a BGSAVE whenever possible.\r\n";
    assert_eq!(got, [REWRITE_STARTED, REWRITE_RUNNING, refused, BGSAVE_SCHEDULED]);
    common::until("the scheduled snapshot", || dump.exists());
}

#[test]
fn a_save_behind_a_rewrite_answers_once_its_snapshot_is_on_disk() {
    let s = Server::start(1);
    let dump = s.dir.join("dump-0.rdb");
    assert!(!dump.exists());
    let before = rewrites(&s);
    let got = pipelined(&s, &[vec!["BGREWRITEAOF"], vec!["SAVE"]]);
    assert_eq!(got, [REWRITE_STARTED, b"+OK\r\n".as_slice()]);
    assert!(dump.exists(), "SAVE answered before its snapshot was on disk");
    assert!(rewrites(&s) > before, "the rewrite ran first");
}

#[test]
fn every_shard_must_save_for_the_reply_to_say_so() {
    let s = Server::start(4);
    let got = pipelined(&s, &[vec!["BGSAVE"], vec!["BGSAVE"], vec!["SAVE"]]);
    assert_eq!(got, [BGSAVE_STARTED, SAVE_RUNNING, SAVE_RUNNING]);
    common::until("the snapshots", || (0..4).all(|i| s.dir.join(format!("dump-{i}.rdb")).exists()));
    assert_eq!(pipelined(&s, &[vec!["SAVE"]]), [b"+OK\r\n".as_slice()]);
}
