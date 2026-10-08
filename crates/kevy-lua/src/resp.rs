//! The error replies the bridge writes itself, outside a script's
//! result (which `marshal` writes).

/// `-ERR <msg>\r\n` — RESP simple error. Caller should not include
/// the `ERR ` prefix unless they want a custom kind (e.g. `WRONGTYPE`,
/// `NOSCRIPT`).
pub(crate) fn err(msg: &[u8]) -> Vec<u8> {
    // Convention: if the msg already starts with an upper-case kind
    // token (NOSCRIPT, WRONGTYPE, READONLY, …) we pass it through;
    // otherwise we prepend `ERR `.
    let mut out = Vec::with_capacity(msg.len() + 8);
    out.push(b'-');
    if needs_err_prefix(msg) {
        out.extend_from_slice(b"ERR ");
    }
    out.extend_from_slice(msg);
    out.extend_from_slice(b"\r\n");
    out
}

fn needs_err_prefix(msg: &[u8]) -> bool {
    // First whitespace-delimited token starts with a sequence of
    // upper-case ASCII letters → caller wrote their own kind.
    let token: &[u8] = msg.split(|b| *b == b' ').next().unwrap_or(b"");
    if token.is_empty() {
        return true;
    }
    !token.iter().all(|b| b.is_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn err_prefix_added_for_lowercase_msg() {
        assert_eq!(err(b"oops something broke"), b"-ERR oops something broke\r\n");
    }

    #[test]
    fn err_passthrough_for_kind_prefix() {
        assert_eq!(err(b"NOSCRIPT no script"), b"-NOSCRIPT no script\r\n");
        assert_eq!(err(b"WRONGTYPE bad"), b"-WRONGTYPE bad\r\n");
    }
}
