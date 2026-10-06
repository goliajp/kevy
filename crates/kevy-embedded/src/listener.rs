//! Optional READ-ONLY RESP listener: expose a
//! live embedded store to external RESP clients (redis-cli, ops
//! tooling) over a whitelist of read ops. One thread per connection
//! (ops-tooling cardinality); zero tax when not enabled — no thread,
//! no socket. Everything outside the whitelist answers
//! `-ERR READONLY embedded listener`.

// Wakes and poller edits are advisory: a wake that does not land
// delays the work to the next natural wakeup, and deleting an fd
// the poller has already dropped reports what was wanted. Socket
// options shape latency, not correctness.
#![expect(clippy::let_underscore_must_use, reason = "a missed wake costs a tick, not a result")]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};

use crate::store::WeakStore;

pub(crate) mod verbs;

/// crate-internal re-export for [`crate::Store::dispatch_readonly`].
pub(crate) use verbs::dispatch as verbs_dispatch;

/// Spawn the accept loop. Holds only a [`WeakStore`] — the listener
/// never keeps the store alive; conns error out after the store
/// drops.
pub(crate) fn spawn(addr: SocketAddr, store: WeakStore) -> std::io::Result<SocketAddr> {
    let sock = TcpListener::bind(addr)?;
    let local = sock.local_addr()?;
    std::thread::Builder::new().name("kevy-resp-listener".into()).spawn(move || {
        for conn in sock.incoming() {
            let Ok(conn) = conn else { continue };
            if store.upgrade().is_none() {
                return; // store gone — stop accepting
            }
            let store = store.clone();
            let _ = std::thread::Builder::new()
                .name("kevy-resp-conn".into())
                .spawn(move || serve_conn(conn, &store));
        }
    })?;
    Ok(local)
}

fn serve_conn(mut conn: TcpStream, store: &WeakStore) {
    let _ = conn.set_nodelay(true);
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut out: Vec<u8> = Vec::with_capacity(4096);
    loop {
        // parse as many complete requests as buffered
        let mut consumed = 0usize;
        out.clear();
        loop {
            let (argv, used) = match parse_argv(&buf[consumed..]) {
                Parsed::Frame(argv, used) => (argv, used),
                Parsed::More => break,
                Parsed::Bad(why) => {
                    out.extend_from_slice(b"-ERR Protocol error: ");
                    out.extend_from_slice(why.as_bytes());
                    out.extend_from_slice(b"\r\n");
                    let _ = conn.write_all(&out);
                    return;
                }
            };
            consumed += used;
            let Some(store) = store.upgrade() else {
                out.extend_from_slice(b"-ERR store closed\r\n");
                let _ = conn.write_all(&out);
                return;
            };
            verbs::dispatch(&store, &argv, &mut out);
        }
        buf.drain(..consumed);
        if !out.is_empty() && conn.write_all(&out).is_err() {
            return;
        }
        let mut chunk = [0u8; 16384];
        match conn.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
        if buf.len() > 1 << 20 {
            return; // oversized pipeline — drop the conn
        }
    }
}

/// One step of reading a request off the buffer.
enum Parsed {
    /// A whole request: its argv and the bytes it used.
    Frame(Vec<Vec<u8>>, usize),
    /// Not all of it has arrived.
    More,
    /// Not RESP: the connection is answered with this and closed, as
    /// Redis closes it.
    Bad(&'static str),
}

/// Parse one RESP array-of-bulks request, or an inline command.
fn parse_argv(b: &[u8]) -> Parsed {
    let mut pos = 0usize;
    let Some(line) = read_line(b, &mut pos) else { return Parsed::More };
    if line.first() != Some(&b'*') {
        // inline command (redis-cli PING style): split on whitespace
        let argv: Vec<Vec<u8>> =
            line.split(|&c| c == b' ').filter(|w| !w.is_empty()).map(<[u8]>::to_vec).collect();
        return if argv.is_empty() { Parsed::More } else { Parsed::Frame(argv, pos) };
    }
    let Some(n) = number(&line[1..]) else { return Parsed::Bad("invalid multibulk length") };
    let mut argv = Vec::with_capacity(n.min(64));
    for _ in 0..n {
        let Some(hdr) = read_line(b, &mut pos) else { return Parsed::More };
        if hdr.first() != Some(&b'$') {
            return Parsed::Bad("expected '$'");
        }
        let Some(len) = number(&hdr[1..]) else { return Parsed::Bad("invalid bulk length") };
        let Some(end) = pos.checked_add(len).filter(|e| e.checked_add(2).is_some()) else {
            return Parsed::Bad("invalid bulk length");
        };
        if b.len() < end + 2 {
            return Parsed::More;
        }
        argv.push(b[pos..end].to_vec());
        pos = end + 2;
    }
    Parsed::Frame(argv, pos)
}

/// A RESP length: ASCII digits, nothing else.
fn number(digits: &[u8]) -> Option<usize> {
    std::str::from_utf8(digits).ok()?.parse().ok()
}

fn read_line<'b>(b: &'b [u8], pos: &mut usize) -> Option<&'b [u8]> {
    let rest = &b[*pos..];
    let idx = rest.windows(2).position(|w| w == b"\r\n")?;
    let line = &rest[..idx];
    *pos += idx + 2;
    Some(line)
}

#[cfg(test)]
mod tests {
    use super::{Parsed, parse_argv};

    fn frame(b: &[u8]) -> Option<(Vec<Vec<u8>>, usize)> {
        match parse_argv(b) {
            Parsed::Frame(argv, used) => Some((argv, used)),
            _ => None,
        }
    }

    #[test]
    fn a_request_is_whole_partial_or_refused() {
        assert_eq!(frame(b"*1\r\n$4\r\nPING\r\n"), Some((vec![b"PING".to_vec()], 14)));
        assert_eq!(frame(b"PING\r\n"), Some((vec![b"PING".to_vec()], 6)));
        for partial in [&b""[..], b"*1\r\n", b"*1\r\n$4\r\nPI", b"*2\r\n$1\r\na\r\n"] {
            assert!(matches!(parse_argv(partial), Parsed::More), "{partial:?}");
        }
        for (bad, why) in [
            (&b"*x\r\n"[..], "invalid multibulk length"),
            (b"*1\r\n:5\r\n", "expected '$'"),
            (b"*1\r\n$-3\r\n", "invalid bulk length"),
            (b"*1\r\n$18446744073709551615\r\n", "invalid bulk length"),
        ] {
            assert!(matches!(parse_argv(bad), Parsed::Bad(w) if w == why), "{bad:?}");
        }
    }
}
