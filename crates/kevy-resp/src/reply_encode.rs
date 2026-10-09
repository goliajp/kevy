//! Reply encoders: append RESP2-shaped bytes to a caller-owned `Vec<u8>`. The
//! caller (typically the reactor's per-cmd reply buffer) keeps amortised
//! capacity across commands, so in steady state the buffer has already
//! grown to fit and these functions do not allocate.

/// `+<s>\r\n`. `s` must not contain CR or LF: they would end the line
/// early and break the frame.
///
/// ```
/// let mut out = Vec::new();
/// kevy_resp::encode_simple_string(&mut out, "OK");
/// assert_eq!(out, b"+OK\r\n");
/// ```
pub fn encode_simple_string(out: &mut Vec<u8>, s: &str) {
    out.push(b'+');
    out.extend_from_slice(s.as_bytes());
    out.extend_from_slice(b"\r\n");
}

/// `-<s>\r\n`. `s` must not contain CR or LF: they would end the line
/// early and break the frame.
///
/// ```
/// let mut out = Vec::new();
/// kevy_resp::encode_error(&mut out, "ERR unknown command");
/// assert_eq!(out, b"-ERR unknown command\r\n");
/// ```
pub fn encode_error(out: &mut Vec<u8>, s: &str) {
    out.push(b'-');
    out.extend_from_slice(s.as_bytes());
    out.extend_from_slice(b"\r\n");
}

/// `:<n>\r\n`
///
/// ```
/// let mut out = Vec::new();
/// kevy_resp::encode_integer(&mut out, -42);
/// assert_eq!(out, b":-42\r\n");
/// ```
pub fn encode_integer(out: &mut Vec<u8>, n: i64) {
    out.push(b':');
    push_int(out, n);
    out.extend_from_slice(b"\r\n");
}

/// `$<len>\r\n<data>\r\n`
///
/// ```
/// let mut out = Vec::new();
/// kevy_resp::encode_bulk(&mut out, b"a\r\nb");
/// // binary-safe: the length prefix frames the CRLF inside the payload
/// assert_eq!(out, b"$4\r\na\r\nb\r\n");
/// ```
pub fn encode_bulk(out: &mut Vec<u8>, data: &[u8]) {
    // Reserve the whole frame up front so a fresh reply buffer (the common case:
    // dispatch hands each command an empty `Vec`) fills without repeated reallocs
    // as it grows — the bulk reply is the hot GET path. 25 covers '$', up to
    // 20 length digits, and both CRLFs.
    out.reserve(data.len() + 25);
    bulk_header(out, data.len());
    out.extend_from_slice(data);
    out.extend_from_slice(b"\r\n");
}

/// A bulk string whose bytes `body` appends to `out`: written in place,
/// the length put in front of them after, so no text is built apart.
///
/// ```
/// let mut out = Vec::new();
/// kevy_resp::encode_bulk_with(&mut out, |o| o.extend_from_slice(b"twelve bytes"));
/// assert_eq!(out, b"$12\r\ntwelve bytes\r\n");
/// ```
pub fn encode_bulk_with(out: &mut Vec<u8>, body: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    body(out);
    let n = out.len() - start;
    bulk_header(out, n);
    let head = out.len() - start - n;
    out[start..].rotate_right(head);
    out.extend_from_slice(b"\r\n");
}

/// An integer as a bulk string, as a SCAN cursor is sent.
///
/// ```
/// let mut out = Vec::new();
/// kevy_resp::encode_bulk_int(&mut out, 1234);
/// assert_eq!(out, b"$4\r\n1234\r\n");
/// ```
pub fn encode_bulk_int(out: &mut Vec<u8>, n: i64) {
    encode_bulk_with(out, |o| push_int(o, n));
}

/// `$<len>\r\n`, built back to front on the stack, then one append.
#[inline]
fn bulk_header(out: &mut Vec<u8>, len: usize) {
    let mut buf = [0u8; 23];
    buf[21] = b'\r';
    buf[22] = b'\n';
    let mut i = 21;
    let mut n = len;
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    i -= 1;
    buf[i] = b'$';
    out.extend_from_slice(&buf[i..]);
}

/// `$-1\r\n` — the RESP2 null bulk string.
///
/// ```
/// use kevy_resp::{Reply, encode_null_bulk, parse_reply};
///
/// let mut out = Vec::new();
/// encode_null_bulk(&mut out);
/// assert_eq!(out, b"$-1\r\n");
/// assert_eq!(parse_reply(&out)?, Some((Reply::Nil, 5)));
/// # Ok::<(), kevy_resp::ProtocolError>(())
/// ```
pub fn encode_null_bulk(out: &mut Vec<u8>) {
    out.extend_from_slice(b"$-1\r\n");
}

/// `*<len>\r\n` — an array header; follow with `len` encoded elements.
///
/// ```
/// use kevy_resp::{encode_array_len, encode_bulk, encode_integer};
///
/// let mut out = Vec::new();
/// encode_array_len(&mut out, 2);
/// encode_bulk(&mut out, b"x");
/// encode_integer(&mut out, 7);
/// assert_eq!(out, b"*2\r\n$1\r\nx\r\n:7\r\n");
/// ```
pub fn encode_array_len(out: &mut Vec<u8>, len: i64) {
    out.push(b'*');
    push_int(out, len);
    out.extend_from_slice(b"\r\n");
}

/// Encode a command as a RESP multi-bulk request (client → server):
/// `*N\r\n$len\r\n<arg>\r\n…`. The inverse of
/// [`parse_command`](crate::parse_command).
///
/// ```
/// use kevy_resp::{encode_command, parse_command};
///
/// let args = vec![b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()];
/// let mut out = Vec::new();
/// encode_command(&mut out, &args);
/// assert_eq!(out, b"*3\r\n$3\r\nSET\r\n$1\r\nk\r\n$1\r\nv\r\n");
/// let (back, _) = parse_command(&out)?.expect("complete frame");
/// assert_eq!(back, args);
/// # Ok::<(), kevy_resp::ProtocolError>(())
/// ```
pub fn encode_command(out: &mut Vec<u8>, args: &[Vec<u8>]) {
    encode_array_len(out, args.len() as i64);
    for a in args {
        encode_bulk(out, a);
    }
}

/// Generic version of [`encode_command`] that takes any slice-of-bytes-
/// like argv (`&[Vec<u8>]`, `&[&[u8]]`, `&[[u8; N]]`, …). Lets a Rust
/// caller pass a stack-allocated `[&[u8]; N]` and skip the per-call
/// `Vec<Vec<u8>>` argv allocation — measured win on the
/// `kevy-client::Connection` single-connection path.
///
/// ```
/// let mut out = Vec::new();
/// kevy_resp::encode_command_borrowed(&mut out, &[b"GET".as_slice(), b"k"]);
/// assert_eq!(out, b"*2\r\n$3\r\nGET\r\n$1\r\nk\r\n");
/// ```
pub fn encode_command_borrowed<A: AsRef<[u8]>>(out: &mut Vec<u8>, args: &[A]) {
    encode_array_len(out, args.len() as i64);
    for a in args {
        encode_bulk(out, a.as_ref());
    }
}

/// Every two-digit decimal, `00` to `99`, back to back.
const DIGIT_PAIRS: &[u8; 200] = b"00010203040506070809101112131415161718192021222324252627282930313233343536373839404142434445464748495051525354555657585960616263646566676869707172737475767778798081828384858687888990919293949596979899";

/// Append the base-10 representation of `n` without allocating: two digits
/// per unsigned division by 100, the sign in the same buffer, one append.
/// Every integer reply and every length header goes through here.
pub(crate) fn push_int(out: &mut Vec<u8>, n: i64) {
    // 19 digits for |i64::MIN| plus the sign
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    let mut v = n.unsigned_abs();
    while v >= 100 {
        let pair = (v % 100) as usize * 2;
        v /= 100;
        i -= 2;
        tmp[i..i + 2].copy_from_slice(&DIGIT_PAIRS[pair..pair + 2]);
    }
    if v >= 10 {
        let pair = v as usize * 2;
        i -= 2;
        tmp[i..i + 2].copy_from_slice(&DIGIT_PAIRS[pair..pair + 2]);
    } else {
        i -= 1;
        tmp[i] = b'0' + v as u8;
    }
    if n < 0 {
        i -= 1;
        tmp[i] = b'-';
    }
    out.extend_from_slice(&tmp[i..]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_int_writes_what_format_writes() {
        let mut edges = vec![0i64, i64::MIN, i64::MAX, i64::MIN + 1];
        let mut p = 1i64;
        for _ in 0..18 {
            p *= 10;
            edges.extend([p - 1, p, p + 1, -(p - 1), -p, -(p + 1)]);
        }
        edges.extend(-1000..1000);
        for n in edges {
            let mut out = b"x".to_vec();
            push_int(&mut out, n);
            assert_eq!(out, format!("x{n}").into_bytes(), "{n}");
        }
    }

    #[test]
    fn encoders_match_resp2() {
        let mut out = Vec::new();
        encode_simple_string(&mut out, "PONG");
        assert_eq!(out, b"+PONG\r\n");

        out.clear();
        encode_bulk(&mut out, b"hello");
        assert_eq!(out, b"$5\r\nhello\r\n");

        out.clear();
        encode_error(&mut out, "ERR nope");
        assert_eq!(out, b"-ERR nope\r\n");

        out.clear();
        encode_integer(&mut out, -1234);
        assert_eq!(out, b":-1234\r\n");

        out.clear();
        encode_integer(&mut out, i64::MIN);
        assert_eq!(out, b":-9223372036854775808\r\n");

        out.clear();
        encode_null_bulk(&mut out);
        assert_eq!(out, b"$-1\r\n");
    }

    #[test]
    fn bulk_headers_match_the_formatted_length() {
        for len in [0usize, 1, 9, 10, 99, 100, 12_345, u32::MAX as usize, usize::MAX] {
            let mut out = b"x".to_vec();
            bulk_header(&mut out, len);
            assert_eq!(out, format!("x${len}\r\n").into_bytes());
        }
        let mut out = Vec::new();
        encode_bulk(&mut out, &[b'v'; 1000]);
        assert_eq!(&out[..7], b"$1000\r\n");
        assert_eq!(out.len(), 7 + 1000 + 2);
    }
}
