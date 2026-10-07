//! Wire-level helpers for [`crate::subscribe::Subscriber`].
//!
//! Pure stateless functions: framing a command onto a `TcpStream`,
//! pulling the next pub/sub frame, and shaping a [`Reply`] (RESP2
//! `*N` array or RESP3 `>N` push) back into the user-facing
//! [`PubsubEvent`] variant. IO failures surface as [`KevyError::Io`];
//! protocol-shape mismatches as [`KevyError::Protocol`]; a server-side
//! close as [`KevyError::Closed`].

use crate::{KevyError, KevyResult};
use kevy_resp_client::ClientStream;
use std::io::{Read, Write};

use kevy_resp::{Reply, encode_command};
use kevy_resp_client::ReplyReadBuf;

use crate::subscribe::PubsubEvent;

/// Send `verb args...` to the open server connection as one RESP `*N`
/// frame. No buffering — the caller is expected to follow up with
/// `recv_remote` (server replies with a `subscribe`/`psubscribe`
/// confirmation frame per channel/pattern).
pub(crate) fn send_to(stream: &mut ClientStream, verb: &[u8], args: &[&[u8]]) -> KevyResult<()> {
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(verb.to_vec());
    argv.extend(args.iter().map(|a| a.to_vec()));
    let mut frame = Vec::new();
    encode_command(&mut frame, &argv);
    Ok(stream.write_all(&frame)?)
}

/// Read until `n` acks of `kind` have arrived, queueing everything else in
/// arrival order, so a subscriber is subscribed when `subscribe()` returns
/// and a message published right after it is not lost.
///
/// Everything read while waiting is QUEUED, not consumed: a message for an
/// already-subscribed channel can legitimately arrive before the ack for a
/// new one, and dropping it would trade a race for a lost message. The
/// acks themselves still reach `recv`, so the observable event stream is
/// the server's.
pub(crate) fn await_acks(
    stream: &mut ClientStream,
    buf: &mut ReplyReadBuf,
    pending: &mut std::collections::VecDeque<PubsubEvent>,
    n: usize,
    want_pattern_ack: bool,
) -> KevyResult<()> {
    let mut seen = 0usize;
    while seen < n {
        let ev = recv_remote(stream, buf)?;
        let is_ack = if want_pattern_ack {
            matches!(ev, PubsubEvent::Psubscribe { .. })
        } else {
            matches!(ev, PubsubEvent::Subscribe { .. })
        };
        if is_ack {
            seen += 1;
        }
        pending.push_back(ev);
    }
    Ok(())
}

/// Pull the next pub/sub frame from `stream`, parsing into a
/// [`PubsubEvent`]. Loops over read+parse until one complete reply is
/// in `buf`; a malformed frame returns [`KevyError::Protocol`], a
/// 0-length read returns [`KevyError::Closed`]. Trailing partial
/// frames stay in `buf` for the next call.
pub(crate) fn recv_remote(
    stream: &mut ClientStream,
    buf: &mut ReplyReadBuf,
) -> KevyResult<PubsubEvent> {
    let mut chunk = [0u8; 8192];
    loop {
        match buf.parse_next() {
            // a classify failure is a protocol-shape error (bad frame,
            // unknown kind), surfaced as `KevyError::Protocol` like the
            // malformed-parse arm below
            Ok(Some(reply)) => {
                return PubsubEvent::try_from(reply)
                    .map_err(|e| KevyError::Protocol(e.to_string()));
            }
            Ok(None) => {}
            Err(_) => {
                return Err(KevyError::Protocol("malformed reply".into()));
            }
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Err(KevyError::Closed);
        }
        buf.extend(&chunk[..n]);
    }
}

pub(crate) fn shape(r: &Reply) -> &'static str {
    match r {
        Reply::Simple(_) => "simple-string",
        Reply::Error(_) => "error",
        Reply::Int(_) => "integer",
        Reply::Bulk(_) => "bulk-string",
        Reply::Nil | Reply::Null => "nil",
        Reply::Array(_) => "array",
        Reply::Map(_) => "map",
        Reply::Set(_) => "set",
        Reply::Double(_) => "double",
        Reply::Boolean(_) => "boolean",
        Reply::Verbatim { .. } => "verbatim-string",
        Reply::BigNumber(_) => "big-number",
        Reply::Push(_) => "push",
        Reply::BlobError(_) => "blob-error",
    }
}

pub(crate) fn invalid(msg: impl Into<String>) -> KevyError {
    KevyError::Protocol(msg.into())
}
