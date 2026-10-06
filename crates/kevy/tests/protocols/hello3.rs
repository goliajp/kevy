//! `HELLO 3` round-trip — server must (a) accept the protover, (b) flip
//! the conn into RESP3, (c) ship the ack reply already in RESP3 shape
//! (`%7\r\n…`, Map header). Subsequent commands stay valid; **P2 does
//! not yet migrate reply shapes**, so a post-`HELLO 3` SET / GET / etc.
//! still emits RESP2-shape bytes — P3 is where each cmd's reply shape
//! gets RESP3-aware. This test only validates the negotiation.
//!
//! Spec: <https://github.com/antirez/RESP3/blob/master/spec.md>

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

static START_GATE: Mutex<()> = Mutex::new(());

use kevy_testnet::free_port;

fn req(parts: &[&[u8]]) -> Vec<u8> {
    let mut v = format!("*{}\r\n", parts.len()).into_bytes();
    for p in parts {
        v.extend_from_slice(format!("${}\r\n", p.len()).as_bytes());
        v.extend_from_slice(p);
        v.extend_from_slice(b"\r\n");
    }
    v
}

struct Server {
    port: u16,
    dir: std::path::PathBuf,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    fn start(nshards: usize) -> Server {
        let _gate = START_GATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let port = free_port();
        let dir = kevy_tmpdir::unique_dir("hello3");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let dir_thread = dir.clone();
        let handle = std::thread::spawn(move || {
            let rt = kevy_rt::Runtime::builder(kevy::KevyCommands::sharded(nshards))
                .bind([127, 0, 0, 1], port)
                .shards(nshards)
                .with_data_dir(dir_thread);
            rt.run(stop_thread).unwrap();
        });
        let mut ready = false;
        for _ in 0..200 {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                ready = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(ready, "runtime did not come up");
        Server { port, dir, stop, handle: Some(handle) }
    }

    fn connect(&self) -> std::net::TcpStream {
        let s = std::net::TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        s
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

/// Drain bytes from a stream until exactly `n` bytes are read.
fn read_n(s: &mut std::net::TcpStream, n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    s.read_exact(&mut buf).unwrap();
    buf
}

#[test]
fn hello_no_arg_keeps_v2_default() {
    let srv = Server::start(1);
    let mut c = srv.connect();
    c.write_all(&req(&[b"HELLO"])).unwrap();
    // V2 reply: *14\r\n + 7 (field, value) pairs. First two bytes `*1`
    // suffice to assert RESP2 array shape — the body is server-info.
    let mut head = [0u8; 4];
    c.read_exact(&mut head).unwrap();
    assert_eq!(&head, b"*14\r", "expected `*14\\r\\n` (RESP2 array)");
    // Drain the rest of the array so the conn stays clean.
    let mut sink = vec![0u8; 256];
    let _ = c.read(&mut sink).unwrap();
}

#[test]
fn hello_3_returns_map_shape_and_flips_conn() {
    let srv = Server::start(1);
    let mut c = srv.connect();
    c.write_all(&req(&[b"HELLO", b"3"])).unwrap();
    // RESP3 ack: `%7\r\n` (Map header, 7 pairs).
    let mut head = [0u8; 4];
    c.read_exact(&mut head).unwrap();
    assert_eq!(&head, b"%7\r\n", "expected RESP3 Map header `%7\\r\\n`");

    // Drain the 7 pairs (server / version / proto / id / mode / role / modules).
    // Bytes accurate enough to assert: proto field value is `:3\r\n`.
    let mut body = Vec::new();
    let mut chunk = [0u8; 512];
    let n = c.read(&mut chunk).unwrap();
    body.extend_from_slice(&chunk[..n]);
    let needle = b"proto\r\n:3\r\n";
    assert!(
        body.windows(needle.len()).any(|w| w == needle),
        "expected `proto` → `:3` somewhere in HELLO 3 body, got {:?}",
        String::from_utf8_lossy(&body)
    );
}

#[test]
fn hello_2_explicit_returns_array_shape() {
    let srv = Server::start(1);
    let mut c = srv.connect();
    c.write_all(&req(&[b"HELLO", b"2"])).unwrap();
    let head = read_n(&mut c, 4);
    assert_eq!(&head, b"*14\r", "HELLO 2 must reply in RESP2 array shape");
    // Drain the rest.
    let mut sink = vec![0u8; 256];
    let _ = c.read(&mut sink).unwrap();
}

#[test]
fn hello_4_unsupported_replies_noproto_error() {
    let srv = Server::start(1);
    let mut c = srv.connect();
    c.write_all(&req(&[b"HELLO", b"4"])).unwrap();
    // Error reply: `-NOPROTO ...\r\n`.
    let head = read_n(&mut c, 8);
    assert!(
        head.starts_with(b"-NOPROTO"),
        "expected `-NOPROTO` error, got {:?}",
        String::from_utf8_lossy(&head)
    );
    // Drain the rest of the error line.
    let mut tail = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        c.read_exact(&mut byte).unwrap();
        tail.push(byte[0]);
        if tail.ends_with(b"\r\n") {
            break;
        }
    }
}

#[test]
fn hello_3_then_normal_command_still_works() {
    // P2 doesn't migrate reply shapes — a SET / GET after HELLO 3 still
    // gets RESP2-shape replies (P3 will fix). This verifies the conn
    // STAYS USABLE after a HELLO 3 negotiation; it doesn't yet expect
    // RESP3-shape SET / GET replies.
    let srv = Server::start(1);
    let mut c = srv.connect();
    c.write_all(&req(&[b"HELLO", b"3"])).unwrap();
    // Drain the HELLO 3 ack (we already validated its shape elsewhere).
    let mut sink = [0u8; 512];
    let _ = c.read(&mut sink).unwrap();

    c.write_all(&req(&[b"SET", b"hi", b"there"])).unwrap();
    let head = read_n(&mut c, 5);
    assert_eq!(&head, b"+OK\r\n", "SET ack stays +OK (RESP2 shape) in P2");

    c.write_all(&req(&[b"GET", b"hi"])).unwrap();
    let mut buf = vec![0u8; 11]; // `$5\r\nthere\r\n` = 11 bytes
    c.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"$5\r\nthere\r\n");
}

#[test]
fn hello_3_proto_is_per_conn() {
    // Two conns to the same server: one HELLO 3, one HELLO 2.
    // Their replies are independent — proto is a per-conn property.
    let srv = Server::start(1);
    let mut v3 = srv.connect();
    let mut v2 = srv.connect();
    v3.write_all(&req(&[b"HELLO", b"3"])).unwrap();
    v2.write_all(&req(&[b"HELLO", b"2"])).unwrap();

    let v3_head = read_n(&mut v3, 4);
    let v2_head = read_n(&mut v2, 4);
    assert_eq!(&v3_head, b"%7\r\n", "v3 conn should see Map header");
    assert_eq!(&v2_head, b"*14\r", "v2 conn should see Array header");
}

/// Read until the stream's bytes end with `tail`.
fn read_through(s: &mut std::net::TcpStream, tail: &[u8]) -> Vec<u8> {
    let mut got = Vec::new();
    let mut b = [0u8; 512];
    while !got.ends_with(tail) {
        let n = s.read(&mut b).unwrap();
        assert!(n > 0, "closed before {:?}", String::from_utf8_lossy(tail));
        got.extend_from_slice(&b[..n]);
    }
    got
}

/// An EXEC whose WATCH fired is a null reply, and RESP3 has one null:
/// `_`. RESP2 keeps its null array.
#[test]
fn aborted_exec_answers_in_the_conns_protocol() {
    let srv = Server::start(4);
    let mut other = srv.connect();
    for (hello, nil) in [(&b"3"[..], &b"_\r\n"[..]), (b"2", b"*-1\r\n")] {
        let mut c = srv.connect();
        c.write_all(&req(&[b"HELLO", hello])).unwrap();
        c.write_all(&req(&[b"PING"])).unwrap();
        read_through(&mut c, b"+PONG\r\n");
        c.write_all(&req(&[b"WATCH", b"w"])).unwrap();
        read_through(&mut c, b"+OK\r\n");
        other.write_all(&req(&[b"SET", b"w", b"1"])).unwrap();
        read_through(&mut other, b"+OK\r\n");
        c.write_all(&req(&[b"MULTI"])).unwrap();
        c.write_all(&req(&[b"GET", b"w"])).unwrap();
        c.write_all(&req(&[b"EXEC"])).unwrap();
        let mut want = b"+OK\r\n+QUEUED\r\n".to_vec();
        want.extend_from_slice(nil);
        assert_eq!(read_n(&mut c, want.len()), want, "HELLO {}", hello[0] as char);
    }
}

/// One reply line, `\r\n` included.
fn line(s: &mut std::net::TcpStream) -> Vec<u8> {
    read_through(s, b"\r\n")
}

#[test]
fn hello_setname_names_the_connection_and_its_id_is_client_id() {
    let srv = Server::start(2);
    let mut c = srv.connect();
    c.write_all(&req(&[b"CLIENT", b"ID"])).unwrap();
    let id = line(&mut c);
    c.write_all(&req(&[b"HELLO", b"2", b"SETNAME", b"worker-7"])).unwrap();
    let hello = read_through(&mut c, b"$7\r\nmodules\r\n*0\r\n");
    let want_id = [&b"$2\r\nid\r\n"[..], &id].concat();
    assert!(hello.windows(want_id.len()).any(|w| w == want_id), "{hello:?}");
    c.write_all(&req(&[b"CLIENT", b"GETNAME"])).unwrap();
    assert_eq!(read_through(&mut c, b"worker-7\r\n"), b"$8\r\nworker-7\r\n");
}

#[test]
fn hello_options_are_refused_in_redis_words_and_change_nothing() {
    let srv = Server::start(1);
    let mut c = srv.connect();
    for (args, want) in [
        (
            &[&b"HELLO"[..], b"2", b"SETNAME"][..],
            &b"-ERR Syntax error in HELLO option 'SETNAME'\r\n"[..],
        ),
        (&[b"HELLO", b"3", b"FOO"], b"-ERR Syntax error in HELLO option 'FOO'\r\n"),
        (&[b"HELLO", b"3", b"AUTH", b"default"], b"-ERR Syntax error in HELLO option 'AUTH'\r\n"),
        (
            &[b"HELLO", b"3", b"SETNAME", b"a b"],
            b"-ERR Client names cannot contain spaces, newlines or special characters.\r\n",
        ),
        (&[b"HELLO", b"x"], b"-ERR Protocol version is not an integer or out of range\r\n"),
        (&[b"HELLO", b"9", b"SETNAME", b"n"], b"-NOPROTO unsupported protocol version\r\n"),
    ] {
        c.write_all(&req(args)).unwrap();
        assert_eq!(line(&mut c), want);
    }
    c.write_all(&req(&[b"CLIENT", b"GETNAME"])).unwrap();
    assert_eq!(line(&mut c), b"$-1\r\n", "a refused HELLO named nothing and stayed on RESP2");
}

/// Inline commands read as Redis reads them: a bare LF ends the line,
/// quoted words are decoded, and unbalanced quotes are a protocol error
/// that closes the connection.
#[test]
fn inline_commands_take_lf_and_quotes() {
    for shards in [1, 2] {
        let srv = Server::start(shards);
        let mut c = srv.connect();
        c.write_all(b"SET k \"a b\\x21\"\nGET k\r\n").unwrap();
        assert_eq!(read_n(&mut c, 5 + 10), b"+OK\r\n$4\r\na b!\r\n");
        c.write_all(b"GET \"k\n").unwrap();
        let mut got = Vec::new();
        let _ = c.read_to_end(&mut got);
        assert!(got.starts_with(b"-ERR Protocol error"), "{:?}", String::from_utf8_lossy(&got));
    }
}
