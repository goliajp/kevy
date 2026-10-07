//! Reply-side parser (client perspective): parse server responses into a
//! [`Reply`] enum. Mirror of the encoders in [`crate::reply_encode`] and
//! [`crate::reply_encode_resp3`].
//!
//! Speaks RESP2 (the seven legacy prefixes — `+`/`-`/`:`/`$`/`*`/`$-1`/`*-1`)
//! and the additive RESP3 set (`%` map, `~` set, `,` double, `#` boolean,
//! `=` verbatim string, `(` big number, `_` null, `>` push, `!` blob error,
//! `|` attributes). RESP2-only callers can still ignore the new [`Reply`]
//! variants — the parser only produces them when the server speaks RESP3.

use crate::error::ProtocolError;
use crate::reply::Reply;
use crate::request::{find_crlf, parse_int};

/// Parse one RESP reply from the front of `buf`. Speaks RESP2 + RESP3.
///
/// - `Ok(Some((reply, consumed)))` — a complete reply.
/// - `Ok(None)` — need more bytes.
/// - `Err(_)` — malformed.
///
/// Attributes (`|N\r\n…<reply>`) are transparently consumed and
/// discarded — they decorate the *next* reply but the parser surfaces
/// only the underlying reply, matching what every RESP3 client library
/// does today.
///
/// ```
/// use kevy_resp::{Reply, parse_reply};
///
/// let buf = b"+OK\r\n:5\r\n";
/// let (first, used) = parse_reply(buf)?.expect("complete frame");
/// assert_eq!(first, Reply::Simple(b"OK".to_vec()));
/// let (second, _) = parse_reply(&buf[used..])?.expect("complete frame");
/// assert_eq!(second, Reply::Int(5));
/// assert_eq!(parse_reply(b"$5\r\nhel")?, None);
/// # Ok::<(), kevy_resp::ProtocolError>(())
/// ```
///
/// # Errors
///
/// Returns [`ProtocolError::Malformed`] when the front of `buf` can never
/// become a valid reply: an unknown type byte, a length or count that is
/// not a valid integer or is negative where that is not allowed, a bulk
/// longer than the protocol limit or not ended by CRLF, an integer,
/// double, boolean or null payload that does not parse, a verbatim string
/// without its format prefix, or aggregates nested too deep.
pub fn parse_reply(buf: &[u8]) -> Result<Option<(Reply, usize)>, ProtocolError> {
    parse_with(buf, &mut DoubleText { texts: None, depth: 0 })
}

/// [`parse_reply`], also returning the wire text of every double in the
/// reply, in the order a depth-first walk of the reply meets them.
///
/// [`Reply::Double`] carries the parsed `f64`, and a value does not say how
/// the server wrote it: `1e+300`, `1e300` and a 301-digit integer are one
/// number. A client that shows replies as the server sent them — a CLI
/// that must print what `redis-cli` prints — needs the bytes.
///
/// # Examples
///
/// ```
/// use kevy_resp::{Reply, parse_reply_keeping_double_text};
///
/// let wire = b"*2\r\n,1e+300\r\n,inf\r\n";
/// let (reply, used, texts) = parse_reply_keeping_double_text(wire)?.expect("a whole reply");
/// assert_eq!(reply, Reply::Array(vec![Reply::Double(1e300), Reply::Double(f64::INFINITY)]));
/// assert_eq!(used, wire.len());
/// assert_eq!(texts, [b"1e+300".to_vec(), b"inf".to_vec()]);
/// # Ok::<(), kevy_resp::ProtocolError>(())
/// ```
///
/// # Errors
///
/// [`ProtocolError`] when the bytes are not RESP, exactly as [`parse_reply`].
pub fn parse_reply_keeping_double_text(buf: &[u8]) -> Result<Option<TextedReply>, ProtocolError> {
    let mut texts = Vec::new();
    let parsed = parse_with(buf, &mut DoubleText { texts: Some(&mut texts), depth: 0 })?;
    Ok(parsed.map(|(reply, used)| (reply, used, texts)))
}

/// A reply, the bytes it consumed, and the wire text of each double in it.
///
/// # Examples
///
/// ```
/// use kevy_resp::{Reply, TextedReply, parse_reply_keeping_double_text};
///
/// let parsed: Option<TextedReply> = parse_reply_keeping_double_text(b",1.5\r\n")?;
/// let (reply, used, texts) = parsed.expect("a whole reply");
/// assert_eq!((reply, used, texts), (Reply::Double(1.5), 6, vec![b"1.5".to_vec()]));
/// # Ok::<(), kevy_resp::ProtocolError>(())
/// ```
pub type TextedReply = (Reply, usize, Vec<Vec<u8>>);

/// How deep aggregates may nest. A reply is built by recursion, so a
/// peer sending `*1\r\n` over and over would otherwise run the parser
/// out of stack; no real reply comes near this.
const MAX_DEPTH: u32 = 128;

/// The walk's state: where double text goes when a caller asked for it
/// (nowhere otherwise), and how many aggregates enclose this point.
struct DoubleText<'a> {
    texts: Option<&'a mut Vec<Vec<u8>>>,
    depth: u32,
}

impl DoubleText<'_> {
    /// Step into one more aggregate.
    fn descend(&mut self) -> Result<(), ProtocolError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(ProtocolError::Malformed("aggregates nested too deep"));
        }
        Ok(())
    }
}

fn parse_with(
    buf: &[u8],
    dt: &mut DoubleText<'_>,
) -> Result<Option<(Reply, usize)>, ProtocolError> {
    let Some(&tag) = buf.first() else {
        return Ok(None);
    };
    match tag {
        b'+' => Ok(reply_line(buf).map(|(b, used)| (Reply::Simple(b.to_vec()), used))),
        b'-' => Ok(reply_line(buf).map(|(b, used)| (Reply::Error(b.to_vec()), used))),
        b':' => match reply_line(buf) {
            None => Ok(None),
            Some((b, used)) => {
                let n = parse_int(b).ok_or(ProtocolError::Malformed("bad integer reply"))?;
                Ok(Some((Reply::Int(n), used)))
            }
        },
        b'$' => parse_bulk_reply(buf),
        b'*' => parse_array_reply(buf, false, dt),
        // ── RESP3 additions ──────────────────────────────────────────
        b'%' => parse_map_reply(buf, dt),
        b'~' => parse_set_reply(buf, dt),
        b',' => parse_double_reply(buf, dt),
        b'#' => parse_boolean_reply(buf),
        b'=' => parse_verbatim_reply(buf),
        b'(' => match reply_line(buf) {
            None => Ok(None),
            Some((b, used)) => Ok(Some((Reply::BigNumber(b.to_vec()), used))),
        },
        b'_' => parse_null_reply(buf),
        b'>' => parse_array_reply(buf, true, dt),
        b'!' => parse_blob_error_reply(buf),
        b'|' => parse_attributed_reply(buf, dt),
        _ => Err(ProtocolError::Malformed("unknown reply type")),
    }
}

/// The CRLF-terminated payload after the type byte, plus bytes consumed.
fn reply_line(buf: &[u8]) -> Option<(&[u8], usize)> {
    find_crlf(buf, 1).map(|eol| (&buf[1..eol], eol + 2))
}

fn parse_bulk_reply(buf: &[u8]) -> Result<Option<(Reply, usize)>, ProtocolError> {
    let Some(hdr_end) = find_crlf(buf, 1) else {
        return Ok(None);
    };
    let len = parse_int(&buf[1..hdr_end]).ok_or(ProtocolError::Malformed("bad bulk length"))?;
    if len < 0 {
        return Ok(Some((Reply::Nil, hdr_end + 2)));
    }
    let data_start = hdr_end + 2;
    let data_end = data_start + len as usize;
    if buf.len() < data_end + 2 {
        return Ok(None);
    }
    payload_end(buf, data_end, "bulk payload not followed by CRLF")?;
    Ok(Some((Reply::Bulk(buf[data_start..data_end].to_vec()), data_end + 2)))
}

/// Shared parser for `*` (array, RESP2) and `>` (push, RESP3) — both
/// are length-prefixed sequences of replies. `push=true` wraps the
/// result in `Reply::Push`, otherwise `Reply::Array` (or `Reply::Nil`
/// for the RESP2 `*-1` shape, which RESP3 push frames never emit).
fn parse_array_reply(
    buf: &[u8],
    push: bool,
    dt: &mut DoubleText<'_>,
) -> Result<Option<(Reply, usize)>, ProtocolError> {
    let Some(hdr_end) = find_crlf(buf, 1) else {
        return Ok(None);
    };
    let count = parse_int(&buf[1..hdr_end]).ok_or(ProtocolError::Malformed("bad array length"))?;
    if count < 0 {
        if push {
            return Err(ProtocolError::Malformed("push frame cannot be null"));
        }
        return Ok(Some((Reply::Nil, hdr_end + 2)));
    }
    let mut pos = hdr_end + 2;
    // Cap initial capacity by remaining buffer bytes — an attacker-controlled
    // `*999999999999\r\n` header would otherwise panic via `Vec::with_capacity`'s
    // capacity overflow. Each item costs ≥ 1 byte (a CRLF for Nil/Int/Simple),
    // so a real array of N items needs ≥ N bytes left. Push will grow the vec
    // amortized if the genuine count is higher but bytes are present.
    let cap = (count as usize).min(buf.len().saturating_sub(pos));
    let mut items = Vec::with_capacity(cap);
    dt.descend()?;
    for _ in 0..count {
        match parse_with(&buf[pos..], dt)? {
            None => return Ok(None),
            Some((r, used)) => {
                items.push(r);
                pos += used;
            }
        }
    }
    dt.depth -= 1;
    let reply = if push { Reply::Push(items) } else { Reply::Array(items) };
    Ok(Some((reply, pos)))
}

/// `%N\r\n` followed by 2N sub-replies (N key/value pairs).
fn parse_map_reply(
    buf: &[u8],
    dt: &mut DoubleText<'_>,
) -> Result<Option<(Reply, usize)>, ProtocolError> {
    let Some(hdr_end) = find_crlf(buf, 1) else {
        return Ok(None);
    };
    let count = parse_int(&buf[1..hdr_end]).ok_or(ProtocolError::Malformed("bad map length"))?;
    if count < 0 {
        return Err(ProtocolError::Malformed("map length cannot be negative"));
    }
    let mut pos = hdr_end + 2;
    // Same fuzz-driven cap as parse_array_reply — each pair costs ≥ 2 bytes.
    let cap = (count as usize).min(buf.len().saturating_sub(pos) / 2);
    let mut pairs: Vec<(Reply, Reply)> = Vec::with_capacity(cap);
    dt.descend()?;
    for _ in 0..count {
        let Some((k, used_k)) = parse_with(&buf[pos..], dt)? else {
            return Ok(None);
        };
        pos += used_k;
        let Some((v, used_v)) = parse_with(&buf[pos..], dt)? else {
            return Ok(None);
        };
        pos += used_v;
        pairs.push((k, v));
    }
    dt.depth -= 1;
    Ok(Some((Reply::Map(pairs), pos)))
}

/// `~N\r\n` followed by N sub-replies — set on the wire, no dedup.
fn parse_set_reply(
    buf: &[u8],
    dt: &mut DoubleText<'_>,
) -> Result<Option<(Reply, usize)>, ProtocolError> {
    let Some(hdr_end) = find_crlf(buf, 1) else {
        return Ok(None);
    };
    let count = parse_int(&buf[1..hdr_end]).ok_or(ProtocolError::Malformed("bad set length"))?;
    if count < 0 {
        return Err(ProtocolError::Malformed("set length cannot be negative"));
    }
    let mut pos = hdr_end + 2;
    let cap = (count as usize).min(buf.len().saturating_sub(pos));
    let mut items = Vec::with_capacity(cap);
    dt.descend()?;
    for _ in 0..count {
        match parse_with(&buf[pos..], dt)? {
            None => return Ok(None),
            Some((r, used)) => {
                items.push(r);
                pos += used;
            }
        }
    }
    dt.depth -= 1;
    Ok(Some((Reply::Set(items), pos)))
}

/// `,N\r\n` — double. RESP3 spec carries `inf` / `-inf` / `nan` as
/// literal byte strings; `f64::from_str` already handles all three.
fn parse_double_reply(
    buf: &[u8],
    dt: &mut DoubleText<'_>,
) -> Result<Option<(Reply, usize)>, ProtocolError> {
    let Some((bytes, used)) = reply_line(buf) else {
        return Ok(None);
    };
    let s = std::str::from_utf8(bytes).map_err(|_| ProtocolError::Malformed("bad double utf8"))?;
    let v: f64 = s.parse().map_err(|_| ProtocolError::Malformed("bad double"))?;
    if let Some(texts) = dt.texts.as_mut() {
        texts.push(bytes.to_vec());
    }
    Ok(Some((Reply::Double(v), used)))
}

/// `#t\r\n` / `#f\r\n` — boolean. Any other payload is malformed.
fn parse_boolean_reply(buf: &[u8]) -> Result<Option<(Reply, usize)>, ProtocolError> {
    let Some((bytes, used)) = reply_line(buf) else {
        return Ok(None);
    };
    let v = match bytes {
        b"t" => true,
        b"f" => false,
        _ => return Err(ProtocolError::Malformed("bad boolean payload")),
    };
    Ok(Some((Reply::Boolean(v), used)))
}

/// `=N\r\n<fmt>:<data>\r\n` — verbatim string. The 3-char `fmt` tag +
/// `:` separator are inside the N-byte body.
fn parse_verbatim_reply(buf: &[u8]) -> Result<Option<(Reply, usize)>, ProtocolError> {
    let Some(hdr_end) = find_crlf(buf, 1) else {
        return Ok(None);
    };
    let len = parse_int(&buf[1..hdr_end]).ok_or(ProtocolError::Malformed("bad verbatim length"))?;
    if len < 4 {
        return Err(ProtocolError::Malformed("verbatim length < 4 (fmt + ':')"));
    }
    let data_start = hdr_end + 2;
    let data_end = data_start + len as usize;
    if buf.len() < data_end + 2 {
        return Ok(None);
    }
    payload_end(buf, data_end, "verbatim payload not followed by CRLF")?;
    let body = &buf[data_start..data_end];
    if body[3] != b':' {
        return Err(ProtocolError::Malformed("verbatim missing fmt:data separator"));
    }
    let mut fmt = [0u8; 3];
    fmt.copy_from_slice(&body[..3]);
    let data = body[4..].to_vec();
    Ok(Some((Reply::Verbatim { fmt, data }, data_end + 2)))
}

/// `_\r\n` — RESP3 true null (3 bytes counting the `_` and CRLF).
fn parse_null_reply(buf: &[u8]) -> Result<Option<(Reply, usize)>, ProtocolError> {
    if buf.len() < 3 {
        return Ok(None);
    }
    if &buf[..3] != b"_\r\n" {
        return Err(ProtocolError::Malformed("bad null payload"));
    }
    Ok(Some((Reply::Null, 3)))
}

/// `!N\r\n<error>\r\n` — length-prefixed error (carries CRLF safely).
fn parse_blob_error_reply(buf: &[u8]) -> Result<Option<(Reply, usize)>, ProtocolError> {
    let Some(hdr_end) = find_crlf(buf, 1) else {
        return Ok(None);
    };
    let len =
        parse_int(&buf[1..hdr_end]).ok_or(ProtocolError::Malformed("bad blob error length"))?;
    if len < 0 {
        return Err(ProtocolError::Malformed("blob error length cannot be negative"));
    }
    let data_start = hdr_end + 2;
    let data_end = data_start + len as usize;
    if buf.len() < data_end + 2 {
        return Ok(None);
    }
    payload_end(buf, data_end, "blob error payload not followed by CRLF")?;
    Ok(Some((Reply::BlobError(buf[data_start..data_end].to_vec()), data_end + 2)))
}

/// A length-prefixed payload ends in CRLF. A reader that only steps over
/// `len + 2` bytes without looking survives the frame and then parses the
/// stream from the middle of a value — silently, every later reply one out
/// of step with its request, which is worse than the error it declined to
/// raise. Two bytes of comparison refuse nothing conformant: RESP requires
/// the terminator, and this is what the request parser has always done to
/// the other direction.
fn payload_end(buf: &[u8], data_end: usize, what: &'static str) -> Result<(), ProtocolError> {
    if &buf[data_end..data_end + 2] == b"\r\n" {
        Ok(())
    } else {
        Err(ProtocolError::Malformed(what))
    }
}

/// `|N\r\n<map of N pairs><reply>` — attributes decorate the next reply.
/// We parse the attribute map then transparently return the decorated
/// reply, mirroring what RESP3 client libraries do today. The attributes
/// themselves are dropped (see [`parse_reply`] docs).
fn parse_attributed_reply(
    buf: &[u8],
    dt: &mut DoubleText<'_>,
) -> Result<Option<(Reply, usize)>, ProtocolError> {
    // Re-use the map parser but throw away the result; then parse the
    // actual reply that follows. The dropped map's doubles are not the
    // reply's, so their text is not kept.
    let mut attrs = DoubleText { texts: None, depth: dt.depth };
    let Some((_attrs, used_attrs)) = parse_map_reply(buf, &mut attrs)? else {
        return Ok(None);
    };
    dt.descend()?;
    let decorated = parse_with(&buf[used_attrs..], dt)?;
    dt.depth -= 1;
    Ok(decorated.map(|(r, used)| (r, used_attrs + used)))
}

#[cfg(test)]
#[path = "reply_parse_tests.rs"]
mod tests;
