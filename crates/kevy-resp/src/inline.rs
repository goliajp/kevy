//! Inline commands: a line of text instead of a RESP array, read the way
//! Redis reads one. The line ends at `\n`, with a `\r` before it dropped;
//! its words are split by [`crate::split_args`]; a line still unfinished
//! past 64 KiB is refused.

use crate::ProtocolError;

/// Longest unfinished inline line Redis waits on (`PROTO_INLINE_MAX_SIZE`).
pub(crate) const INLINE_MAX: usize = 64 * 1024;

/// The line at the front of `buf`, without its line ending, and the bytes
/// it uses; `Ok(None)` while the line has not ended.
pub(crate) fn inline_line(buf: &[u8]) -> Result<Option<(&[u8], usize)>, ProtocolError> {
    match buf.iter().position(|&b| b == b'\n') {
        Some(nl) => {
            let line = &buf[..nl];
            Ok(Some((line.strip_suffix(b"\r").unwrap_or(line), nl + 1)))
        }
        None if buf.len() > INLINE_MAX => Err(ProtocolError::Malformed("too big inline request")),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use crate::{Argv, ProtocolError, parse_command_borrowed, parse_command_into};

    type Parsed = Result<Option<(Vec<Vec<u8>>, usize)>, ProtocolError>;

    fn owned(buf: &[u8]) -> Parsed {
        let mut a = Argv::default();
        Ok(parse_command_into(buf, &mut a)?
            .map(|used| (a.iter().map(<[u8]>::to_vec).collect(), used)))
    }

    #[test]
    fn a_line_ends_at_lf_with_or_without_cr() {
        for (wire, used) in [(&b"PING\n"[..], 5), (b"PING\r\n", 6)] {
            assert_eq!(owned(wire).unwrap(), Some((vec![b"PING".to_vec()], used)));
            let (b, n) = parse_command_borrowed(wire).unwrap().unwrap();
            assert_eq!((b.get(0), n), (Some(&b"PING"[..]), used));
        }
        assert_eq!(owned(b"PIN").unwrap(), None);
    }

    #[test]
    fn quoted_words_follow_redis_and_unbalanced_is_an_error() {
        let wire = b"SET k \"a b\\x21\" 'it\\'s'\r\n";
        let (args, _) = owned(wire).unwrap().unwrap();
        assert_eq!(args, [b"SET".to_vec(), b"k".to_vec(), b"a b!".to_vec(), b"it's".to_vec()]);
        assert!(owned(b"GET \"k\r\n").is_err());
        // the borrowed parser cannot lend decoded words and says so
        assert!(parse_command_borrowed(wire).is_err());
    }

    #[test]
    fn an_unfinished_line_past_64_kib_is_refused() {
        let long = vec![b'a'; super::INLINE_MAX + 1];
        assert!(owned(&long).is_err());
        assert!(parse_command_borrowed(&long).is_err());
        assert_eq!(owned(&long[..super::INLINE_MAX]).unwrap(), None, "still waiting");
    }
}
