//! Async RESP codec (parses RESP2 and RESP3) — a state machine mirroring the blocking
//! [`kevy_resp_client::RespClient`] but with async IO.
//!
//! Reuses `kevy_resp::{encode_command, parse_reply}` for the pure parse
//! / encode logic so the wire format never has two implementations.
//! What's different here is the IO loop: instead of blocking
//! `Read::read` we drive the codec on top of any
//! [`AsyncTransport`].
//!
//! The state machine is identical to blocking:
//!
//! 1. `encode_command(args)` → `write_all` over the transport.
//! 2. Loop: `parse_reply(&buf)`; on `None` await one `read` chunk and
//!    extend `buf`; on `Some(reply)` advance the buffer's cursor past it
//!    and return.
//!
//! No buffered allocations beyond what blocking does (one growable
//! `buf` for partial replies + one boxed chunk for reads). Pipelining
//! reuses this same codec — `run_pipeline` writes N commands in one
//! batch and reads N replies in sequence.
//!
//! ```
//! # include!("doc_serve.rs");
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> std::io::Result<()> {
//! # let addr = serve(&[("SET k v", "+OK\r\n"), ("GET k", "$1\r\nv\r\n")]).await?;
//! use kevy_client_async::AsyncRespCodec;
//! use kevy_resp::Reply;
//!
//! let mut codec = AsyncRespCodec::new(tokio::net::TcpStream::connect(addr).await?);
//! assert_eq!(codec.request_borrowed(&[b"SET", b"k", b"v"]).await?, Reply::Simple(b"OK".to_vec()));
//! assert_eq!(codec.request_borrowed(&[b"GET", b"k"]).await?, Reply::Bulk(b"v".to_vec()));
//! # Ok(()) }
//! ```

use std::io;

use kevy_resp::{Reply, encode_command, encode_command_borrowed};
use kevy_resp_client::ReplyReadBuf;

use crate::transport::{AsyncTransport, read, write_all};

/// Buffered RESP3 codec over an [`AsyncTransport`].
///
/// ```
/// # include!("doc_serve.rs");
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> std::io::Result<()> {
/// # let addr = serve(&[("PING", "+PONG\r\n")]).await?;
/// use kevy_client_async::AsyncRespCodec;
/// use kevy_resp::Reply;
///
/// let mut codec = AsyncRespCodec::new(tokio::net::TcpStream::connect(addr).await?);
/// assert_eq!(codec.request_borrowed(&[b"PING"]).await?, Reply::Simple(b"PONG".to_vec()));
/// # Ok(()) }
/// ```
#[derive(Debug)]
pub struct AsyncRespCodec<T> {
    transport: T,
    buf: ReplyReadBuf,
    chunk: Box<[u8]>,
    /// Reused per-request encode buffer — `clear()`ed at the top of each
    /// send instead of a fresh `Vec::new()`, mirroring the blocking
    /// `RespClient::write_buf`. Steady-state command traffic allocates
    /// once, then reuses the same allocation.
    write_buf: Vec<u8>,
}

impl<T: AsyncTransport> AsyncRespCodec<T> {
    /// Wrap a transport. Matches the blocking client's 8 KiB initial
    /// buffer capacity + 8 KiB read chunk — same memory footprint per
    /// connection as `RespClient`.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[("DBSIZE", ":0\r\n")]).await?;
    /// use kevy_client_async::AsyncRespCodec;
    /// use kevy_resp::Reply;
    ///
    /// let mut codec = AsyncRespCodec::new(tokio::net::TcpStream::connect(addr).await?);
    /// assert_eq!(codec.request_borrowed(&[b"DBSIZE"]).await?, Reply::Int(0));
    /// # Ok(()) }
    /// ```
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            buf: ReplyReadBuf::with_capacity(8192),
            chunk: vec![0u8; 8192].into_boxed_slice(),
            write_buf: Vec::with_capacity(1024),
        }
    }

    /// Get the underlying transport back (e.g. to swap it or close it
    /// explicitly).
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[]).await?;
    /// use kevy_client_async::AsyncRespCodec;
    ///
    /// let codec = AsyncRespCodec::new(tokio::net::TcpStream::connect(addr).await?);
    /// let tcp = codec.into_inner();
    /// assert_eq!(tcp.peer_addr()?, addr);
    /// # Ok(()) }
    /// ```
    pub fn into_inner(self) -> T {
        self.transport
    }

    /// Send one command (`args` = multibulk argv) and await exactly one
    /// reply. Direct async mirror of `RespClient::request`.
    ///
    /// **Prefer [`Self::request_borrowed`]** for new code: it takes
    /// `&[&[u8]]` (a stack-allocated slice array) and skips the per-call
    /// `Vec<Vec<u8>>` argv heap allocations. This form remains for
    /// callers that already own `Vec<u8>` argvs.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[("SET k v", "+OK\r\n")]).await?;
    /// use kevy_client_async::AsyncRespCodec;
    /// use kevy_resp::Reply;
    ///
    /// let mut codec = AsyncRespCodec::new(tokio::net::TcpStream::connect(addr).await?);
    /// let argv = vec![b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()];
    /// assert_eq!(codec.request(&argv).await?, Reply::Simple(b"OK".to_vec()));
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// The errors of [`Self::send`] and [`Self::read_reply`]. A server error
    /// reply is `Ok(Reply::Error(..))`, not an `Err`.
    pub async fn request(&mut self, args: &[Vec<u8>]) -> io::Result<Reply> {
        self.send(args).await?;
        self.read_reply().await
    }

    /// Zero-allocation request: argv is `&[&[u8]]`, so a caller can pass
    /// `&[b"SET", key, value]` (a stack array of borrowed slices) and the
    /// only allocation is the one-time growth of `self.write_buf`. Async
    /// mirror of `RespClient::request_borrowed`.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[("GET k", "$-1\r\n"), ("NOSUCH", "-ERR unknown command\r\n")]).await?;
    /// use kevy_client_async::AsyncRespCodec;
    /// use kevy_resp::Reply;
    ///
    /// let mut codec = AsyncRespCodec::new(tokio::net::TcpStream::connect(addr).await?);
    /// assert_eq!(codec.request_borrowed(&[b"GET", b"k"]).await?, Reply::Nil);
    /// // a server-side error is a reply, not an `Err`
    /// let reply = codec.request_borrowed(&[b"NOSUCH"]).await?;
    /// assert_eq!(reply, Reply::Error(b"ERR unknown command".to_vec()));
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// The same as [`Self::request`].
    pub async fn request_borrowed(&mut self, args: &[&[u8]]) -> io::Result<Reply> {
        self.send_borrowed(args).await?;
        self.read_reply().await
    }

    /// Encode + write a single command without waiting for a reply.
    /// Used by [`crate::subscriber::AsyncSubscriber`]: SUBSCRIBE / PSUBSCRIBE etc.
    /// don't return replies in the conventional sense — the server
    /// pushes ack frames that are drained later by `read_reply`.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[("PING", "+PONG\r\n")]).await?;
    /// use kevy_client_async::AsyncRespCodec;
    /// use kevy_resp::Reply;
    ///
    /// let mut codec = AsyncRespCodec::new(tokio::net::TcpStream::connect(addr).await?);
    /// codec.send(&[b"PING".to_vec()]).await?;
    /// assert_eq!(codec.read_reply().await?, Reply::Simple(b"PONG".to_vec()));
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the transport's write error.
    pub async fn send(&mut self, args: &[Vec<u8>]) -> io::Result<()> {
        self.write_buf.clear();
        encode_command(&mut self.write_buf, args);
        write_all(&mut self.transport, &self.write_buf).await?;
        Ok(())
    }

    /// Zero-allocation [`Self::send`] — argv is `&[&[u8]]`. Encodes into
    /// the reused `write_buf`, no per-call argv or output allocation.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[("INCR n", ":1\r\n")]).await?;
    /// use kevy_client_async::AsyncRespCodec;
    /// use kevy_resp::Reply;
    ///
    /// let mut codec = AsyncRespCodec::new(tokio::net::TcpStream::connect(addr).await?);
    /// codec.send_borrowed(&[b"INCR", b"n"]).await?;
    /// assert_eq!(codec.read_reply().await?, Reply::Int(1));
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the transport's write error.
    pub async fn send_borrowed(&mut self, args: &[&[u8]]) -> io::Result<()> {
        self.write_buf.clear();
        encode_command_borrowed(&mut self.write_buf, args);
        write_all(&mut self.transport, &self.write_buf).await?;
        Ok(())
    }

    /// Drain one parsed reply from the read buffer, reading more bytes
    /// from the transport as needed. The pipeline runner calls this N
    /// times after a single batched write.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[("INCR n", ":1\r\n"), ("INCR n", ":2\r\n")]).await?;
    /// use kevy_client_async::AsyncRespCodec;
    /// use kevy_resp::Reply;
    ///
    /// let mut codec = AsyncRespCodec::new(tokio::net::TcpStream::connect(addr).await?);
    /// // write two commands, then collect both replies in order
    /// codec.send_borrowed(&[b"INCR", b"n"]).await?;
    /// codec.send_borrowed(&[b"INCR", b"n"]).await?;
    /// assert_eq!(codec.read_reply().await?, Reply::Int(1));
    /// assert_eq!(codec.read_reply().await?, Reply::Int(2));
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns `InvalidData` for a malformed frame, `UnexpectedEof` when the
    /// server closes the connection before a whole reply arrives, and the
    /// transport's read error.
    pub async fn read_reply(&mut self) -> io::Result<Reply> {
        // Destructure so the loop can borrow `transport` and `chunk`
        // disjointly from `buf`.
        let Self { transport, buf, chunk, .. } = self;
        loop {
            match buf.parse_next() {
                Ok(Some(reply)) => return Ok(reply),
                Ok(None) => {}
                Err(_) => {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "malformed reply"));
                }
            }
            let n = read(transport, &mut chunk[..]).await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "server closed connection",
                ));
            }
            buf.extend(&chunk[..n]);
        }
    }

    /// Send N commands as one write batch (pipelining), then read N
    /// replies in declaration order. Single network round-trip if the
    /// transport supports it.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[("SET k v", "+OK\r\n"), ("GET k", "$1\r\nv\r\n")]).await?;
    /// use kevy_client_async::AsyncRespCodec;
    /// use kevy_resp::Reply;
    ///
    /// let mut codec = AsyncRespCodec::new(tokio::net::TcpStream::connect(addr).await?);
    /// let batch = [
    ///     vec![b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()],
    ///     vec![b"GET".to_vec(), b"k".to_vec()],
    /// ];
    /// let replies = codec.pipeline(&batch).await?;
    /// assert_eq!(replies, [Reply::Simple(b"OK".to_vec()), Reply::Bulk(b"v".to_vec())]);
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// The transport's write error, then the errors of [`Self::read_reply`]
    /// for each reply; the replies read before an error are dropped.
    pub async fn pipeline(&mut self, batch: &[Vec<Vec<u8>>]) -> io::Result<Vec<Reply>> {
        self.write_buf.clear();
        for args in batch {
            encode_command(&mut self.write_buf, args);
        }
        write_all(&mut self.transport, &self.write_buf).await?;

        let mut replies = Vec::with_capacity(batch.len());
        for _ in batch {
            replies.push(self.read_reply().await?);
        }
        Ok(replies)
    }
}

// ─── Tests ────────────────────────────────────────────────────────────
//
// Mock transport + minimal executor (no runtime dep) to verify
// round-trip without pulling tokio etc. into the test surface.

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{AsyncRead, AsyncWrite};
    use core::future::Future;
    use core::pin::Pin;
    use core::task::{Context, Poll, Waker};

    /// In-memory transport: pre-loaded `incoming` bytes feed `poll_read`;
    /// `poll_write` appends to `outgoing`.
    struct MockTransport {
        incoming: Vec<u8>,
        in_cursor: usize,
        outgoing: Vec<u8>,
    }

    impl MockTransport {
        fn new(server_reply: Vec<u8>) -> Self {
            Self { incoming: server_reply, in_cursor: 0, outgoing: Vec::new() }
        }
    }

    impl AsyncRead for MockTransport {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut [u8],
        ) -> Poll<io::Result<usize>> {
            let remaining = self.incoming.len() - self.in_cursor;
            let n = remaining.min(buf.len());
            buf[..n].copy_from_slice(&self.incoming[self.in_cursor..self.in_cursor + n]);
            self.in_cursor += n;
            Poll::Ready(Ok(n))
        }
    }

    impl AsyncWrite for MockTransport {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.outgoing.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// Minimal blocking executor — polls once; works for futures that
    /// never park (our mock returns `Poll::Ready` synchronously). Uses
    /// `Box::pin` so the test stays safe-only under `forbid(unsafe_code)`.
    fn block_on<F: Future>(fut: F) -> F::Output {
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut pinned = Box::pin(fut);
        match pinned.as_mut().poll(&mut cx) {
            Poll::Ready(v) => v,
            Poll::Pending => panic!("mock transport must never park"),
        }
    }

    #[test]
    fn request_sends_command_and_parses_reply() {
        // Server response: +OK\r\n (simple string)
        let mock = MockTransport::new(b"+OK\r\n".to_vec());
        let mut codec = AsyncRespCodec::new(mock);
        let reply = block_on(codec.request(&[b"PING".to_vec()])).unwrap();
        match reply {
            Reply::Simple(s) => assert_eq!(s, b"OK"),
            other => panic!("expected Simple, got {other:?}"),
        }
        // Outgoing wire is RESP multibulk [PING].
        let mock = codec.into_inner();
        assert_eq!(mock.outgoing, b"*1\r\n$4\r\nPING\r\n");
    }

    #[test]
    fn pipeline_batches_three_commands() {
        // Three replies concatenated: +A\r\n +B\r\n +C\r\n
        let mock = MockTransport::new(b"+A\r\n+B\r\n+C\r\n".to_vec());
        let mut codec = AsyncRespCodec::new(mock);
        let batch = vec![vec![b"PING".to_vec()], vec![b"PING".to_vec()], vec![b"PING".to_vec()]];
        let replies = block_on(codec.pipeline(&batch)).unwrap();
        assert_eq!(replies.len(), 3);
        let mock = codec.into_inner();
        // Single write contained all three encoded commands.
        let expected: Vec<u8> =
            b"*1\r\n$4\r\nPING\r\n*1\r\n$4\r\nPING\r\n*1\r\n$4\r\nPING\r\n".to_vec();
        assert_eq!(mock.outgoing, expected);
    }
}
