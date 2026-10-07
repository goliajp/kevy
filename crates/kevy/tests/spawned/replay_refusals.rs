//! A replay that meets a record it cannot apply says so: a command this
//! release does not know, and one it refuses, are counted and named on
//! stderr instead of passing for a clean replay.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};

#[test]
fn a_replay_names_the_records_it_could_not_apply() {
    let dir = kevy_tmpdir::TmpDir::new("replay-refusals");
    // a pre-4.0 log: bare RESP after the magic, no checksums to forge
    let log = b"KEVYAOF1\n\
        *2\r\n$5\r\nBOGUS\r\n$1\r\nx\r\n\
        *4\r\n$3\r\nSET\r\n$1\r\nb\r\n$1\r\n1\r\n$8\r\nNOTANOPT\r\n\
        *3\r\n$3\r\nSET\r\n$1\r\na\r\n$1\r\n1\r\n";
    std::fs::write(dir.path().join("aof-0.aof"), log).unwrap();
    let port = kevy_testnet::free_port();
    let mut server = Command::new(env!("CARGO_BIN_EXE_kevy"))
        .args(["--port", &port.to_string(), "--threads", "1", "--dir"])
        .arg(dir.path())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kevy");
    kevy_testnet::assert_listening(port, "kevy");
    let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    c.write_all(b"*2\r\n$3\r\nGET\r\n$1\r\na\r\n").unwrap();
    let mut reply = String::new();
    BufReader::new(&c).read_line(&mut reply).unwrap();
    let _ = server.kill();
    let _ = server.wait();
    let mut err = String::new();
    server.stderr.take().unwrap().read_to_string(&mut err).unwrap();
    assert_eq!(reply, "$1\r\n", "the record after the refused ones applied");
    assert!(
        err.contains(
            "skipped 1 record(s) naming a command this release does not know (the first was BOGUS)"
        ),
        "{err}"
    );
    assert!(
        err.contains(
            "1 record(s) were refused when replayed (the first: SET answered ERR syntax error)"
        ),
        "{err}"
    );
}
