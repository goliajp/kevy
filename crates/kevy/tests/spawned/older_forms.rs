//! What a server writes to its AOF for write forms that came after 7.0
//! is a bare `SET`, `PEXPIREAT`, `PERSIST`, `DEL` or `MSET`: forms every
//! older release replays, so its log and its replication stream stay
//! readable to them.

use std::io::{BufRead, BufReader, Write};

/// One whole RESP reply, as text.
fn read_reply(r: &mut impl BufRead) -> String {
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
    let n = || line[1..].trim().parse::<i64>().unwrap_or(-1);
    match line.as_bytes()[0] {
        b'$' if n() >= 0 => {
            let mut body = vec![0; n() as usize + 2];
            r.read_exact(&mut body).unwrap();
            line + &String::from_utf8_lossy(&body)
        }
        b'*' => (0..n().max(0)).fold(line.clone(), |acc, _| acc + &read_reply(r)),
        _ => line,
    }
}
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn newer_write_forms_reach_the_log_in_forms_older_releases_read() {
    let dir = kevy_tmpdir::TmpDir::new("older-forms");
    let port = kevy_testnet::free_port();
    let mut server = Command::new(env!("CARGO_BIN_EXE_kevy"))
        .args(["--port", &port.to_string(), "--threads", "1", "--dir"])
        .arg(dir.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn kevy");
    kevy_testnet::assert_listening(port, "kevy");
    let c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut r = BufReader::new(c.try_clone().unwrap());
    let mut w = c;
    let cmds = [
        "SET a v EX 1000",
        "SET a v KEEPTTL",
        "SET a w IFEQ v",
        "SET a x GET",
        "SET b v EXAT 4102444800",
        "SET b v PXAT 4102444800000",
        "GETEX a PERSIST",
        "GETEX a EXAT 4102444800",
        "INCREX n BYINT 1 EX 100",
        "MSETEX 1 m x KEEPTTL",
    ];
    for cmd in cmds {
        let words: Vec<&str> = cmd.split(' ').collect();
        let mut frame = format!("*{}\r\n", words.len());
        for x in &words {
            frame += &format!("${}\r\n{x}\r\n", x.len());
        }
        w.write_all(frame.as_bytes()).unwrap();
        let reply = read_reply(&mut r);
        assert!(!reply.starts_with('-'), "{cmd}: {reply}");
    }
    drop((r, w));
    // SAFETY: kill(2) on the child this test started.
    assert_eq!(unsafe { kevy_sys::os::kill(server.id() as i32, 15) }, 0);
    let deadline = Instant::now() + Duration::from_secs(10);
    while server.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the server did not stop");
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut seen = Vec::new();
    kevy_persist::replay_aof(&dir.path().join("aof-0.aof"), |a| {
        seen.push(
            (0..a.len()).map(|i| String::from_utf8_lossy(&a[i]).into_owned()).collect::<Vec<_>>(),
        );
    })
    .unwrap();
    let older = |f: &[String]| match f[0].as_str() {
        "SET" => f.len() == 3 || (f.len() == 5 && f[3] == "EX"),
        "PEXPIREAT" => f.len() == 3,
        "PERSIST" | "DEL" => f.len() == 2,
        "MSET" => f.len() % 2 == 1,
        _ => false,
    };
    let newer: Vec<_> = seen.iter().filter(|f| !older(f)).collect();
    assert!(newer.is_empty(), "records older releases do not read: {newer:?}");
    assert!(seen.len() >= cmds.len(), "{seen:?}");
}
