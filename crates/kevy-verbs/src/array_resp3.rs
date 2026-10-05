//! The RESP3 shape of the array replies that change under `HELLO 3`. An
//! index, a length or a cursor above `i64::MAX` goes out as a decimal bulk
//! string in RESP2 and as a big number in RESP3; `ARINFO` answers a map,
//! its averages doubles. Nulls are left to the caller's general rewrite.

use kevy_resp::{encode_big_number, encode_map_header};

use crate::stream_resp3::header;

/// Rewrite the RESP2 reply `verb` wrote at `out[from..]` into its RESP3
/// shape. A verb whose reply does not change is left as it is.
///
/// ```
/// let mut out = b"*1\r\n*2\r\n$19\r\n9223372036854775813\r\n$1\r\nv\r\n".to_vec();
/// kevy_verbs::cmd::array_resp3(b"ARSCAN", &mut out, 0);
/// assert_eq!(out, b"*1\r\n*2\r\n(9223372036854775813\r\n$1\r\nv\r\n");
/// ```
pub fn array_resp3(verb: &[u8], out: &mut Vec<u8>, from: usize) {
    let shape = match verb {
        b"ARLEN" | b"ARNEXT" | b"ARINSERT" => Shape::Index,
        b"ARSCAN" | b"ARGREP" => Shape::Found,
        b"ARINFO" => Shape::Info,
        _ => return,
    };
    if !matches!(out.get(from), Some(b'$' | b'*')) {
        return;
    }
    let reply = out.split_off(from);
    match shape {
        Shape::Index => {
            index(&reply, 0, out);
        }
        Shape::Found => {
            let (n, mut at) = header(&reply, 0);
            out.extend_from_slice(&reply[..at]);
            for _ in 0..n {
                at = if reply[at] == b'*' {
                    // `[index, value]`
                    let (_, inner) = header(&reply, at);
                    out.extend_from_slice(&reply[at..inner]);
                    let value = index(&reply, inner, out);
                    copy(&reply, value, out)
                } else {
                    index(&reply, at, out)
                };
            }
        }
        Shape::Info => {
            let (n, mut at) = header(&reply, 0);
            encode_map_header(out, n / 2);
            for _ in 0..n / 2 {
                let (len, body) = header(&reply, at);
                let name = &reply[body..body + len as usize];
                let value = copy(&reply, at, out);
                at = if name.starts_with(b"avg-") {
                    let (len, body) = header(&reply, value);
                    out.push(b',');
                    out.extend_from_slice(&reply[body..body + len as usize + 2]);
                    body + len as usize + 2
                } else {
                    index(&reply, value, out)
                };
            }
        }
    }
}

enum Shape {
    /// One index.
    Index,
    /// Indices, alone or each paired with its value.
    Found,
    /// `ARINFO`'s name and value pairs.
    Info,
}

/// Copy the scalar at `buf[at..]`, a bulk string as a big number; the
/// offset after it.
fn index(buf: &[u8], at: usize, out: &mut Vec<u8>) -> usize {
    let (n, body) = header(buf, at);
    if buf[at] == b'$' && n >= 0 {
        let end = body + n as usize;
        encode_big_number(out, &buf[body..end]);
        return end + 2;
    }
    out.extend_from_slice(&buf[at..body]);
    body
}

/// Copy the bulk string or line at `buf[at..]`; the offset after it.
fn copy(buf: &[u8], at: usize, out: &mut Vec<u8>) -> usize {
    let (n, body) = header(buf, at);
    let end = if buf[at] == b'$' && n >= 0 { body + n as usize + 2 } else { body };
    out.extend_from_slice(&buf[at..end]);
    end
}

#[cfg(test)]
mod tests {
    use super::array_resp3;

    fn v3(verb: &[u8], resp2: &[u8]) -> Vec<u8> {
        let mut out = b"+kept\r\n".to_vec();
        out.extend_from_slice(resp2);
        array_resp3(verb, &mut out, 7);
        out[7..].to_vec()
    }

    #[test]
    fn indices_above_i64_become_big_numbers() {
        assert_eq!(v3(b"ARLEN", b"$19\r\n9223372036854775814\r\n"), b"(9223372036854775814\r\n");
        assert_eq!(v3(b"ARNEXT", b":5\r\n"), b":5\r\n");
        assert_eq!(v3(b"ARGET", b"$2\r\n12\r\n"), b"$2\r\n12\r\n", "a value, not an index");
        assert_eq!(
            v3(b"ARGREP", b"*2\r\n:3\r\n$19\r\n9223372036854775813\r\n"),
            b"*2\r\n:3\r\n(9223372036854775813\r\n"
        );
        assert_eq!(
            v3(
                b"ARGREP",
                b"*2\r\n*2\r\n:3\r\n$1\r\n7\r\n*2\r\n$19\r\n9223372036854775813\r\n$-1\r\n"
            ),
            b"*2\r\n*2\r\n:3\r\n$1\r\n7\r\n*2\r\n(9223372036854775813\r\n$-1\r\n"
        );
        assert_eq!(v3(b"ARSCAN", b"-ERR x\r\n"), b"-ERR x\r\n");
    }

    #[test]
    fn info_is_a_map_with_double_averages() {
        let resp2 = b"*6\r\n$5\r\ncount\r\n:3\r\n$3\r\nlen\r\n$19\r\n9223372036854775814\r\n$15\r\navg-sparse-size\r\n$17\r\n5.333333333333333\r\n";
        let want = b"%3\r\n$5\r\ncount\r\n:3\r\n$3\r\nlen\r\n(9223372036854775814\r\n$15\r\navg-sparse-size\r\n,5.333333333333333\r\n";
        assert_eq!(v3(b"ARINFO", resp2), want);
    }
}
