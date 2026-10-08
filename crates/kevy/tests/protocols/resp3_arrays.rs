//! The array replies under RESP3, byte for byte as Redis 8.10.2 gives
//! them: an index above `i64::MAX` is a big number rather than a bulk
//! string, a missing item is `_`, and `ARINFO` is a map whose averages
//! are doubles.

use std::io::{Read, Write};

use super::resp3_replies::{Server, req};

/// `(command, Redis's RESP3 reply)`, in order, after `HELLO 3`.
#[rustfmt::skip]
const CASES: &[(&str, &str)] = &[
    ("ARSET a 9223372036854775813 x", ":1\r\n"),
    ("ARSET a 3 1.5", ":1\r\n"),
    ("ARSET a 4 y", ":1\r\n"),
    ("ARLEN a", "(9223372036854775814\r\n"),
    ("ARCOUNT a", ":3\r\n"),
    ("ARNEXT a", ":0\r\n"),
    ("ARINSERT a z", ":0\r\n"),
    ("ARSEEK a 9223372036854775900", ":1\r\n"),
    ("ARINSERT a w", "(9223372036854775900\r\n"),
    ("ARNEXT a", "(9223372036854775901\r\n"),
    ("ARGET a 99", "_\r\n"),
    ("ARMGET a 3 99", "*2\r\n$3\r\n1.5\r\n_\r\n"),
    ("ARGETRANGE a 2 4", "*3\r\n_\r\n$3\r\n1.5\r\n$1\r\ny\r\n"),
    ("ARSCAN a 0 18446744073709551614", "*5\r\n*2\r\n:0\r\n$1\r\nz\r\n*2\r\n:3\r\n$3\r\n1.5\r\n*2\r\n:4\r\n$1\r\ny\r\n*2\r\n(9223372036854775813\r\n$1\r\nx\r\n*2\r\n(9223372036854775900\r\n$1\r\nw\r\n"),
    ("ARGREP a - + EXACT x", "*1\r\n(9223372036854775813\r\n"),
    ("ARGREP a - + GLOB * WITHVALUES LIMIT 2", "*2\r\n*2\r\n:0\r\n$1\r\nz\r\n*2\r\n:3\r\n$3\r\n1.5\r\n"),
    ("ARLASTITEMS a 2", "*2\r\n_\r\n$1\r\nw\r\n"),
    ("AROP a 0 18446744073709551614 SUM", "$3\r\n1.5\r\n"),
    ("AROP a 0 9 USED", ":3\r\n"),
    ("ARDEL a 9223372036854775900", ":1\r\n"),
    ("ARSEEK a 18446744073709551615", ":1\r\n"),
    ("ARNEXT a", "_\r\n"),
    ("ARLEN nokey", ":0\r\n"),
];

fn byte(s: &mut std::net::TcpStream) -> u8 {
    let mut b = [0u8; 1];
    s.read_exact(&mut b).unwrap();
    b[0]
}

/// The rest of a header line; its number, 0 when it has none.
fn line(s: &mut std::net::TcpStream, out: &mut Vec<u8>) -> i64 {
    let start = out.len();
    while !out[start..].ends_with(b"\r\n") {
        out.push(byte(s));
    }
    std::str::from_utf8(&out[start..out.len() - 2]).unwrap().parse().unwrap_or(0)
}

/// One whole RESP3 reply.
fn reply(s: &mut std::net::TcpStream, out: &mut Vec<u8>) {
    let kind = byte(s);
    out.push(kind);
    let n = line(s, out);
    let items = match kind {
        b'$' | b'=' | b'!' if n >= 0 => {
            let mut body = vec![0u8; n as usize + 2];
            s.read_exact(&mut body).unwrap();
            out.extend_from_slice(&body);
            0
        }
        b'*' | b'~' | b'>' => n.max(0),
        b'%' | b'|' => 2 * n,
        _ => 0,
    };
    for _ in 0..items {
        reply(s, out);
    }
}

fn call(c: &mut std::net::TcpStream, cmd: &str) -> String {
    let parts: Vec<&[u8]> = cmd.split(' ').map(str::as_bytes).collect();
    c.write_all(&req(&parts)).unwrap();
    let mut out = Vec::new();
    reply(c, &mut out);
    String::from_utf8(out).unwrap()
}

#[test]
fn array_replies_under_resp3_are_redis_8_10s() {
    let srv = Server::start(4);
    let mut c = srv.connect();
    assert!(call(&mut c, "HELLO 3").starts_with('%'));
    for (cmd, want) in CASES {
        assert_eq!(call(&mut c, cmd), *want, "{cmd}");
    }
}

/// The counts Redis reports come first and agree; the layout fields after
/// them describe kevy's own chunks, so only their types are Redis's.
#[test]
fn arinfo_is_a_map_with_big_numbers_and_doubles() {
    let srv = Server::start(1);
    let mut c = srv.connect();
    assert!(call(&mut c, "HELLO 3").starts_with('%'));
    for i in ["0", "1", "300", "9223372036854775813"] {
        call(&mut c, &format!("ARSET a {i} v"));
    }
    let info = call(&mut c, "ARINFO a");
    assert!(
        info.starts_with("%7\r\n$5\r\ncount\r\n:4\r\n$3\r\nlen\r\n(9223372036854775814\r\n"),
        "{info}"
    );
    let full = call(&mut c, "ARINFO a FULL");
    assert!(full.starts_with("%12\r\n"), "{full}");
    // three chunks hold four items
    assert!(full.ends_with("$15\r\navg-sparse-size\r\n,1.3333333333333333\r\n"), "{full}");
}
