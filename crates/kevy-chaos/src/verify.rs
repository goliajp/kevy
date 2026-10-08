//! Reading acknowledged writes back from a recovered server.

// Teardown. `shutdown` on a socket the peer has closed reports what
// already happened, and nobody is left to tell.
#![expect(clippy::let_underscore_must_use, reason = "teardown has nobody left to report to")]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use crate::AckEntry;

/// Verify that every entry in `acks` is readable from kevy at `port`,
/// using a single pipelined TCP connection (one thread writes every
/// GET while this one reads the replies, parsed in order), so verifying
/// hundreds of thousands of ACKs does not exhaust ephemeral ports.
///
/// Returns Ok(()) if every entry reads back as written. Otherwise the
/// Err lists every entry that came back different (a wrong value, an
/// error reply, or a failed connection), or else counts the lost ones
/// (a nil reply). Use [`pipelined_verify_counts`] for the counts
/// themselves.
///
/// ```
/// # use std::io::{Read, Write};
/// # fn serve(reply: &'static [u8]) -> std::io::Result<u16> {
/// #     let l = std::net::TcpListener::bind("127.0.0.1:0")?;
/// #     let port = l.local_addr()?.port();
/// #     std::thread::spawn(move || {
/// #         let (mut s, _) = l.accept().expect("the verifier connects");
/// #         let _ = s.read_to_end(&mut Vec::new());
/// #         let _ = s.write_all(reply);
/// #     });
/// #     Ok(port)
/// # }
/// use kevy_chaos::AckEntry;
///
/// let acks = [
///     AckEntry { key: b"k0".to_vec(), value: b"v0".to_vec(), seq: 0 },
///     AckEntry { key: b"k1".to_vec(), value: b"v1".to_vec(), seq: 1 },
/// ];
/// // `serve` stands in for a recovered kevy: it answers the pipelined GETs
/// // with the given replies
///
/// let port = serve(b"$2\r\nv0\r\n$2\r\nv1\r\n")?;
/// assert_eq!(kevy_chaos::verify_all_present(port, &acks), Ok(()));
///
/// // k1 came back missing: the acknowledged write was lost
/// let port = serve(b"$2\r\nv0\r\n$-1\r\n")?;
/// let err = kevy_chaos::verify_all_present(port, &acks).unwrap_err();
/// assert!(err.starts_with("LOST 1 of 2"), "{err}");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// # Errors
///
/// Returns a message listing every key that read back with a wrong value
/// or an error reply (or the connection failure, when the server could
/// not be read), and otherwise a message with the count of acknowledged
/// writes that read back as nil.
pub fn verify_all_present(port: u16, acks: &[AckEntry]) -> Result<(), String> {
    let (present, lost, corrupted) = pipelined_verify_counts(port, acks);
    if !corrupted.is_empty() {
        return Err(format!(
            "CORRUPTION DETECTED — {} keys did not read back as written:\n{}",
            corrupted.len(),
            corrupted.join("\n")
        ));
    }
    if lost > 0 {
        return Err(format!("LOST {lost} of {} ACKs (present {present})", acks.len()));
    }
    Ok(())
}

/// The counts behind [`verify_all_present`]: `(present, lost,
/// corrupted_descriptions)`. A nil reply counts as lost. A wrong value
/// or an error reply (`-LOADING`, say) is described in the third
/// element; a failed connection or read is described there too, with
/// every entry counted lost.
///
/// ```
/// # use std::io::{Read, Write};
/// # fn serve(reply: &'static [u8]) -> std::io::Result<u16> {
/// #     let l = std::net::TcpListener::bind("127.0.0.1:0")?;
/// #     let port = l.local_addr()?.port();
/// #     std::thread::spawn(move || {
/// #         let (mut s, _) = l.accept().expect("the verifier connects");
/// #         let _ = s.read_to_end(&mut Vec::new());
/// #         let _ = s.write_all(reply);
/// #     });
/// #     Ok(port)
/// # }
/// use kevy_chaos::AckEntry;
///
/// let acks = [
///     AckEntry { key: b"k0".to_vec(), value: b"v0".to_vec(), seq: 0 },
///     AckEntry { key: b"k1".to_vec(), value: b"v1".to_vec(), seq: 1 },
/// ];
/// // `serve` stands in for a recovered kevy: it answers the pipelined GETs
/// // with the given replies
///
/// // k0 is intact, k1 came back with a different value
/// let port = serve(b"$2\r\nv0\r\n$2\r\nxx\r\n")?;
/// let (present, lost, corrupted) = kevy_chaos::pipelined_verify_counts(port, &acks);
/// assert_eq!((present, lost), (1, 0));
/// assert_eq!(corrupted.len(), 1);
/// assert!(corrupted[0].contains(r#"expected="v1" got="xx""#), "{}", corrupted[0]);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn pipelined_verify_counts(port: u16, acks: &[AckEntry]) -> (usize, usize, Vec<String>) {
    let buf = match pipeline_get_replies(port, acks) {
        Ok(buf) => buf,
        Err(e) => return (0, acks.len(), vec![e]),
    };
    tally_replies(acks, &buf)
}

/// Send one pipelined GET per ACK entry and drain the whole reply
/// stream into a single buffer. The write runs on its own thread while
/// this one reads, so a long log cannot fill both socket buffers and
/// stall. Errors carry a human description.
fn pipeline_get_replies(port: u16, acks: &[AckEntry]) -> Result<Vec<u8>, String> {
    let mut s =
        TcpStream::connect(format!("127.0.0.1:{port}")).map_err(|e| format!("connect: {e}"))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(30)));
    let mut send_buf = Vec::with_capacity(acks.len() * 32);
    for ack in acks {
        send_buf.extend_from_slice(b"*2\r\n$3\r\nGET\r\n");
        send_buf.extend_from_slice(format!("${}\r\n", ack.key.len()).as_bytes());
        send_buf.extend_from_slice(&ack.key);
        send_buf.extend_from_slice(b"\r\n");
    }
    let mut w = s.try_clone().map_err(|e| format!("clone: {e}"))?;
    let sender = std::thread::spawn(move || {
        let sent = w.write_all(&send_buf).map_err(|e| format!("pipeline write: {e}"));
        // the half-close lets the server finish and close, which ends the read
        let _ = w.shutdown(std::net::Shutdown::Write);
        sent
    });
    let mut buf = Vec::with_capacity(8 * 1024 * 1024);
    let read = s.read_to_end(&mut buf).map_err(|e| format!("pipeline read: {e}"));
    let sent = sender.join().map_err(|_| "sender thread panicked".to_string())?;
    sent?;
    read?;
    Ok(buf)
}

/// Parse replies in order matching the ACK log. Returns
/// `(present, lost, corrupted_descriptions)`.
fn tally_replies(acks: &[AckEntry], buf: &[u8]) -> (usize, usize, Vec<String>) {
    let mut present = 0usize;
    let mut lost = 0usize;
    let mut corrupted = Vec::new();
    let mut pos = 0usize;
    for ack in acks {
        let key = String::from_utf8_lossy(&ack.key);
        match parse_one_reply(buf, pos) {
            Some((Reply::Bulk(val), next)) => {
                if val == ack.value {
                    present += 1;
                } else {
                    corrupted.push(format!(
                        "key={key:?} expected={:?} got={:?}",
                        String::from_utf8_lossy(&ack.value),
                        String::from_utf8_lossy(val),
                    ));
                }
                pos = next;
            }
            Some((Reply::Nil, next)) => {
                lost += 1;
                pos = next;
            }
            Some((Reply::Line(line), next)) => {
                corrupted.push(format!("key={key:?} replied {:?}", String::from_utf8_lossy(line)));
                pos = next;
            }
            None => lost += 1,
        }
    }
    (present, lost, corrupted)
}

enum Reply<'a> {
    Bulk(&'a [u8]),
    Nil,
    /// A simple, error or integer reply, which a GET of a written key
    /// should never get.
    Line(&'a [u8]),
}

/// The reply at `start` and where the next one begins; None when the
/// stream ends before a whole reply.
fn parse_one_reply(buf: &[u8], start: usize) -> Option<(Reply<'_>, usize)> {
    let rest = &buf[start..];
    let nl = rest.windows(2).position(|w| w == b"\r\n")?;
    let line = &rest[..nl];
    let after = start + nl + 2;
    if line.first() != Some(&b'$') {
        return Some((Reply::Line(line), after));
    }
    if line == b"$-1" {
        return Some((Reply::Nil, after));
    }
    let len: usize = std::str::from_utf8(&line[1..]).ok()?.parse().ok()?;
    let body = buf.get(after..after + len)?;
    if buf.get(after + len..after + len + 2)? != b"\r\n" {
        return None;
    }
    Some((Reply::Bulk(body), after + len + 2))
}

#[cfg(test)]
#[path = "verify_tests.rs"]
mod tests;
