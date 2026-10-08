//! Request-side parser: turns a byte stream from a client into an [`Argv`].
//!
//! Handles the two RESP2 request forms — `*N\r\n$L\r\n…` multi-bulk (the
//! normal client encoding) and the inline form (whitespace-separated, a
//! convenience for raw-typed PING / DEBUG / etc). Parsing is incremental:
//! returning `Ok(None)` asks the caller to read more bytes and retry.

use crate::argv::{Argv, Command};
use crate::error::ProtocolError;

/// Upper bound on a multi-bulk element count, matching Redis's
/// `PROTO_MAX_MULTIBULK_LEN`. A request declaring more elements than
/// this is rejected before any capacity is reserved — without the
/// cap a ~20-byte `*9999999999\r\n` frame would drive a
/// multi-gigabyte `Vec::with_capacity` and abort the process
/// (`handle_alloc_error`). Untrusted, so this is a hard protocol
/// limit, not a tunable.
///
/// ```
/// use kevy_resp::{MAX_MULTIBULK_LEN, parse_command};
///
/// let frame = format!("*{}\r\n", MAX_MULTIBULK_LEN + 1);
/// assert!(parse_command(frame.as_bytes()).is_err());
/// ```
pub const MAX_MULTIBULK_LEN: usize = 1024 * 1024;

/// Upper bound on a single bulk-string length, matching Redis's
/// 512 MiB `proto-max-bulk-len` default. A header declaring a longer
/// string is rejected at parse time, so neither the parser's
/// capacity reservation nor the connection's input buffer can be
/// driven unbounded by a declared-but-never-sent length.
///
/// ```
/// use kevy_resp::{MAX_BULK_LEN, parse_command};
///
/// // rejected from the header alone, before any payload arrives
/// let frame = format!("*1\r\n${}\r\n", MAX_BULK_LEN + 1);
/// assert!(parse_command(frame.as_bytes()).is_err());
/// ```
pub const MAX_BULK_LEN: usize = 512 * 1024 * 1024;

/// Attempt to parse one command from the front of `buf`.
///
/// - `Ok(Some((cmd, consumed)))` — a full command; `consumed` bytes may be dropped.
/// - `Ok(None)` — need more bytes; call again after reading more.
/// - `Err(_)` — the stream is corrupt; the caller should reply with an error
///   and close the connection.
///
/// This is the convenience form that allocates a fresh `Argv` per call. The
/// reactor's hot path uses [`parse_command_into`] with a reused scratch
/// `Argv` to keep per-cmd malloc rate at 0.
///
/// ```
/// use kevy_resp::parse_command;
///
/// let buf = b"*2\r\n$3\r\nGET\r\n$1\r\nk\r\nPING\r\n";
/// let (cmd, used) = parse_command(buf)?.expect("complete frame");
/// assert_eq!(cmd, vec![b"GET".to_vec(), b"k".to_vec()]);
/// // the rest of the buffer holds the next (inline) command
/// let (next, _) = parse_command(&buf[used..])?.expect("complete frame");
/// assert_eq!(next, vec![b"PING".to_vec()]);
/// assert_eq!(parse_command(b"*1\r\n$4\r\nPI")?, None);
/// # Ok::<(), kevy_resp::ProtocolError>(())
/// ```
///
/// # Errors
///
/// The same as [`parse_command_into`].
pub fn parse_command(buf: &[u8]) -> Result<Option<(Command, usize)>, ProtocolError> {
    let mut argv = Argv::default();
    match parse_command_into(buf, &mut argv)? {
        Some(consumed) => Ok(Some((argv, consumed))),
        None => Ok(None),
    }
}

/// Same as [`parse_command`], but writes into a caller-provided scratch
/// `Argv` instead of allocating a new one each call. The reactor stores one
/// `Argv` per shard and reuses it for every cmd on the local hot path; the
/// internal `Vec<u8>` + `Vec<u32>` capacities amortise to zero allocations
/// per command after the first few cmds warm them.
///
/// `dst` is cleared at the start of every call; on `Ok(None)` and `Err`, `dst`
/// is left empty (so the caller doesn't see partial state).
///
/// ```
/// use kevy_resp::{Argv, parse_command_into};
///
/// let mut scratch = Argv::default();
/// let buf = b"*1\r\n$4\r\nPING\r\n*2\r\n$4\r\nECHO\r\n$2\r\nhi\r\n";
/// let used = parse_command_into(buf, &mut scratch)?.expect("complete frame");
/// assert_eq!(scratch, vec![b"PING".to_vec()]);
/// // the same scratch argv is refilled for the next command
/// parse_command_into(&buf[used..], &mut scratch)?;
/// assert_eq!(scratch, vec![b"ECHO".to_vec(), b"hi".to_vec()]);
/// # Ok::<(), kevy_resp::ProtocolError>(())
/// ```
///
/// # Errors
///
/// Returns [`ProtocolError::Malformed`] for a frame that can never become
/// a valid command: a bad multibulk count or bulk length, a count or
/// length over its limit, a command larger than 4 GiB, a bulk not ended
/// by CRLF, an element that is not a bulk string, an inline line over the
/// inline limit, or unbalanced quotes. `dst` is left empty.
pub fn parse_command_into(buf: &[u8], dst: &mut Argv) -> Result<Option<usize>, ProtocolError> {
    // Empty parses are consumed silently and parsing continues — the
    // Redis semantics the borrowed twin documents (see
    // `parse_command_borrowed`); the two entries must agree.
    let mut base = 0usize;
    loop {
        dst.clear();
        let rest = &buf[base..];
        if rest.is_empty() {
            return Ok(None);
        }
        let parsed = if rest[0] == b'*' {
            parse_multibulk_into(rest, dst)?
        } else {
            parse_inline_into(rest, dst)?
        };
        match parsed {
            None => return Ok(None),
            Some(used) if dst.is_empty() => base += used,
            Some(used) => return Ok(Some(base + used)),
        }
    }
}

fn parse_inline_into(buf: &[u8], dst: &mut Argv) -> Result<Option<usize>, ProtocolError> {
    let Some((line, used)) = crate::inline::inline_line(buf)? else {
        return Ok(None);
    };
    let args =
        crate::split_args(line).ok_or(ProtocolError::Malformed("unbalanced quotes in request"))?;
    for a in &args {
        dst.push(a);
    }
    Ok(Some(used))
}

/// Validate the multi-bulk frame is fully present and report `(end_pos,
/// total_arg_bytes)` if so. `start_pos` is the offset of the first `$`
/// after the `*N\r\n` header. `Ok(None)` = need more bytes; `Err` = malformed.
pub(crate) fn validate_multibulk_frame(
    buf: &[u8],
    start_pos: usize,
    count: usize,
) -> Result<Option<(usize, usize)>, ProtocolError> {
    let mut pos = start_pos;
    let mut total = 0usize;
    for _ in 0..count {
        if pos >= buf.len() {
            return Ok(None);
        }
        if buf[pos] != b'$' {
            return Err(ProtocolError::Malformed("expected bulk string"));
        }
        let Some(len_end) = find_crlf(buf, pos + 1) else {
            return Ok(None);
        };
        let len =
            parse_int(&buf[pos + 1..len_end]).ok_or(ProtocolError::Malformed("bad bulk length"))?;
        if len < 0 {
            return Err(ProtocolError::Malformed("negative bulk length in request"));
        }
        let len = len as usize;
        if len > MAX_BULK_LEN {
            return Err(ProtocolError::Malformed("bulk length exceeds proto-max-bulk-len"));
        }
        let data_end = len_end + 2 + len;
        if buf.len() < data_end + 2 {
            return Ok(None);
        }
        if &buf[data_end..data_end + 2] != b"\r\n" {
            return Err(ProtocolError::Malformed("bulk string not CRLF-terminated"));
        }
        total += len;
        pos = data_end + 2;
    }
    // argument offsets are u32
    if total > u32::MAX as usize {
        return Err(ProtocolError::Malformed("command larger than 4 GiB"));
    }
    Ok(Some((pos, total)))
}

/// Copy `count` already-validated bulk args from `buf[start_pos..]` into `dst`.
/// Caller must have called [`validate_multibulk_frame`] first.
fn copy_multibulk_args(buf: &[u8], start_pos: usize, count: usize, dst: &mut Argv) {
    let mut p = start_pos;
    for _ in 0..count {
        let len_end = find_crlf(buf, p + 1).expect("validated in pass 1");
        let len = parse_int(&buf[p + 1..len_end]).expect("validated in pass 1") as usize;
        let data_start = len_end + 2;
        dst.push(&buf[data_start..data_start + len]);
        p = data_start + len + 2;
    }
}

fn parse_multibulk_into(buf: &[u8], dst: &mut Argv) -> Result<Option<usize>, ProtocolError> {
    let Some(hdr_end) = find_crlf(buf, 1) else {
        return Ok(None);
    };
    let count =
        parse_int(&buf[1..hdr_end]).ok_or(ProtocolError::Malformed("bad multibulk count"))?;
    if count < 0 {
        // Null array → empty argv (already cleared).
        return Ok(Some(hdr_end + 2));
    }
    let count = count as usize;
    if count > MAX_MULTIBULK_LEN {
        return Err(ProtocolError::Malformed("multibulk count exceeds limit"));
    }
    let start = hdr_end + 2;

    let Some((end_pos, total)) = validate_multibulk_frame(buf, start, count)? else {
        return Ok(None);
    };

    // `reserve` is a no-op when the scratch Argv has already amortised
    // enough capacity from earlier cmds.
    dst.reserve_for(count, total);
    copy_multibulk_args(buf, start, count, dst);
    Ok(Some(end_pos))
}

/// Parse a bulk-string length header `$<len>\r\n` whose `$` sits at
/// `buf[pos]` (the caller has already checked that byte). One fused pass:
/// the digits accumulate while the same loop walks to the terminating
/// CRLF — bulk headers are 2-21 bytes, so this short byte loop beats the
/// `find_crlf` + [`parse_int`] double scan the two-pass parser paid per
/// arg. Accepts the same shapes as `parse_int` (optional `+`/`-` sign,
/// checked i64 accumulation); a negative length is malformed in a
/// request, matching [`validate_multibulk_frame`].
///
/// Returns `(len, data_start)`; `Ok(None)` = need more bytes.
#[inline]
pub(crate) fn parse_bulk_len(
    buf: &[u8],
    pos: usize,
) -> Result<Option<(usize, usize)>, ProtocolError> {
    let mut q = pos + 1;
    let neg = match buf.get(q) {
        None => return Ok(None),
        Some(b'-') => {
            q += 1;
            true
        }
        Some(b'+') => {
            q += 1;
            false
        }
        _ => false,
    };
    let digits_start = q;
    let mut acc: i64 = 0;
    loop {
        match buf.get(q) {
            None => return Ok(None),
            Some(&b) if b.is_ascii_digit() => {
                acc = acc
                    .checked_mul(10)
                    .and_then(|a| a.checked_add(i64::from(b - b'0')))
                    .ok_or(ProtocolError::Malformed("bad bulk length"))?;
                q += 1;
            }
            Some(b'\r') => break,
            Some(_) => return Err(ProtocolError::Malformed("bad bulk length")),
        }
    }
    if q == digits_start {
        return Err(ProtocolError::Malformed("bad bulk length"));
    }
    match buf.get(q + 1) {
        None => return Ok(None),
        Some(b'\n') => {}
        Some(_) => return Err(ProtocolError::Malformed("bad bulk length")),
    }
    if neg {
        return Err(ProtocolError::Malformed("negative bulk length in request"));
    }
    let len = acc as usize;
    if len > MAX_BULK_LEN {
        return Err(ProtocolError::Malformed("bulk length exceeds proto-max-bulk-len"));
    }
    Ok(Some((len, q + 2)))
}

/// Find the index of `\r\n` at or after `start`, returning the index of `\r`.
///
/// Delegates to `kevy_bytes::find_crlf`, which picks
/// AVX2 (x86_64 runtime-detected) / NEON (aarch64 baseline) / u64 SWAR
/// fallback. Keeping the SIMD path in kevy-bytes keeps this
/// crate under #![forbid(unsafe_code)] — kevy-bytes already wraps
/// SmallBytes' unsafe union work so it's the right home for arch
/// intrinsics.
#[inline]
pub(crate) fn find_crlf(buf: &[u8], start: usize) -> Option<usize> {
    kevy_bytes::find_crlf(buf, start)
}

/// Parse a base-10 signed integer from ASCII bytes (no surrounding whitespace).
#[inline]
pub(crate) fn parse_int(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() {
        return None;
    }
    let (neg, digits) = match bytes[0] {
        b'-' => (true, &bytes[1..]),
        b'+' => (false, &bytes[1..]),
        _ => (false, bytes),
    };
    if digits.is_empty() {
        return None;
    }
    let mut acc: i64 = 0;
    for &b in digits {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add(i64::from(b - b'0'))?;
    }
    Some(if neg { -acc } else { acc })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode_command;
    use crate::parse_command_borrowed;

    // A tiny frame declaring a huge multibulk count must be rejected —
    // NOT drive a multi-gigabyte capacity reservation (remote
    // alloc-abort). Owned and borrowed parsers gate identically.
    #[test]
    fn absurd_multibulk_count_rejected_not_preallocated() {
        let frame = b"*9999999999\r\n";
        assert!(parse_command(frame).is_err(), "owned parser must reject");
        assert!(parse_command_borrowed(frame).is_err(), "borrowed parser must reject");
        // Exactly at the limit + 1 is still rejected; the limit itself
        // is a legal (if large) count that simply needs more bytes.
        let over = format!("*{}\r\n", MAX_MULTIBULK_LEN + 1);
        assert!(parse_command(over.as_bytes()).is_err());
        let at = format!("*{}\r\n", MAX_MULTIBULK_LEN);
        assert!(matches!(parse_command(at.as_bytes()), Ok(None)));
    }

    // A bulk header declaring more than proto-max-bulk-len is rejected
    // at parse time, so a declared-but-never-sent length can't grow
    // the connection input buffer without bound.
    #[test]
    fn oversized_bulk_length_rejected() {
        let over = format!("*1\r\n${}\r\n", MAX_BULK_LEN + 1);
        assert!(parse_command(over.as_bytes()).is_err());
        assert!(parse_command_borrowed(over.as_bytes()).is_err());
        // A legal-size header just needs its bytes.
        let ok = b"*1\r\n$5\r\n";
        assert!(matches!(parse_command(ok), Ok(None)));
    }

    // SWAR find_crlf fuzz: planted CRLFs at every offset 0..40, lone-CR
    // distractors, no-CRLF inputs, near-end boundaries. The SWAR window is
    // 8 bytes, so transitions at offsets 0/7/8/15/16/… stress alignment.
    #[test]
    fn find_crlf_at_every_offset() {
        for off in 0..40 {
            let mut buf = vec![b'a'; 60];
            buf[off] = b'\r';
            buf[off + 1] = b'\n';
            assert_eq!(find_crlf(&buf, 0), Some(off), "off={off}");
        }
    }

    #[test]
    fn find_crlf_skips_lone_cr() {
        // Lone \r at the front, then a real CRLF later.
        let mut buf = vec![b'a'; 32];
        buf[3] = b'\r';
        buf[4] = b'b'; // not \n → skip
        buf[20] = b'\r';
        buf[21] = b'\n';
        assert_eq!(find_crlf(&buf, 0), Some(20));
    }

    #[test]
    fn find_crlf_none_when_absent() {
        let buf = vec![b'a'; 32];
        assert_eq!(find_crlf(&buf, 0), None);
        let buf = b"";
        assert_eq!(find_crlf(buf, 0), None);
        let buf = b"\r"; // only CR, no LF available
        assert_eq!(find_crlf(buf, 0), None);
    }

    #[test]
    fn find_crlf_at_buffer_end() {
        let buf = b"abcdefghij\r\n"; // CRLF at offset 10
        assert_eq!(find_crlf(buf, 0), Some(10));
        // Start past the CR.
        assert_eq!(find_crlf(buf, 11), None);
    }

    #[test]
    fn find_crlf_with_many_lone_crs() {
        // 7 lone CRs followed by a real CRLF. SWAR finds one CR per iter
        // but must keep going until it finds the real pair.
        let mut buf = Vec::new();
        for _ in 0..7 {
            buf.push(b'\r');
            buf.push(b'x'); // not \n
        }
        buf.extend_from_slice(b"\r\n");
        // Real CRLF starts at offset 14 (7 * 2).
        assert_eq!(find_crlf(&buf, 0), Some(14));
    }

    #[test]
    fn find_crlf_from_nonzero_start() {
        let buf = b"\r\n\r\n\r\n";
        // Starts at offset 0 → first CRLF.
        assert_eq!(find_crlf(buf, 0), Some(0));
        // Skip the first CRLF.
        assert_eq!(find_crlf(buf, 2), Some(2));
        assert_eq!(find_crlf(buf, 4), Some(4));
    }

    #[test]
    fn parse_multibulk_ping() {
        let (cmd, used) = parse_command(b"*1\r\n$4\r\nPING\r\n").unwrap().unwrap();
        assert_eq!(cmd, vec![b"PING".to_vec()]);
        assert_eq!(used, 14);
    }

    #[test]
    fn parse_multibulk_echo() {
        let frame = b"*2\r\n$4\r\nECHO\r\n$5\r\nhello\r\n";
        let (cmd, used) = parse_command(frame).unwrap().unwrap();
        assert_eq!(cmd, vec![b"ECHO".to_vec(), b"hello".to_vec()]);
        assert_eq!(used, frame.len());
    }

    #[test]
    fn parse_incomplete_returns_none() {
        assert_eq!(parse_command(b"*1\r\n$4\r\nPI").unwrap(), None);
        assert_eq!(parse_command(b"*2\r\n$4\r\nECHO\r\n").unwrap(), None);
        assert_eq!(parse_command(b"").unwrap(), None);
    }

    #[test]
    fn parse_inline_command() {
        let (cmd, used) = parse_command(b"PING\r\n").unwrap().unwrap();
        assert_eq!(cmd, vec![b"PING".to_vec()]);
        assert_eq!(used, 6);
        let (cmd, _) = parse_command(b"ECHO  hi there\r\n").unwrap().unwrap();
        assert_eq!(cmd, vec![b"ECHO".to_vec(), b"hi".to_vec(), b"there".to_vec()]);
    }

    #[test]
    fn parse_malformed_errors() {
        assert!(parse_command(b"*1\r\n+OK\r\n").is_err());
        assert!(parse_command(b"*x\r\n").is_err());
    }

    #[test]
    fn round_trip_command() {
        let mut buf = Vec::new();
        encode_command(&mut buf, &[b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()]);
        let (cmd, used) = parse_command(&buf).unwrap().unwrap();
        assert_eq!(cmd, vec![b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()]);
        assert_eq!(used, buf.len());
    }
}
