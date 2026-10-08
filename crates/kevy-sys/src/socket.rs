//! The owned [`Socket`] RAII fd plus the TCP / AF_UNIX listener
//! constructors. Split out of `lib.rs` to keep it under the 500-LOC house
//! cap; every wrapper (and its unsafe block) is verbatim from before the
//! move — see the crate-level `# Safety` section.

use crate::addr::{
    AF_INET, AF_UNIX, F_GETFL, F_SETFL, IPPROTO_TCP, O_NONBLOCK, SO_REUSEADDR, SO_REUSEPORT,
    SOCK_STREAM, SOL_SOCKET, SockaddrIn, SockaddrUn, TCP_NODELAY,
};
use crate::ffi;
use core::ffi::{c_int, c_void};
use core::mem::size_of;
use core::ptr;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, RawFd};

/// An owned socket file descriptor. Closes itself on drop via our own `close`.
///
/// # Examples
///
/// ```
/// use std::io::{Read, Write};
/// use kevy_sys::Socket;
///
/// let listener = Socket::tcp_listen([127, 0, 0, 1], 0, 16)?;
/// let mut client = std::net::TcpStream::connect(("127.0.0.1", listener.local_port()?))?;
/// let conn = listener.accept()?;
/// conn.set_nodelay()?;
///
/// client.write_all(b"PING")?;
/// let mut buf = [0u8; 4];
/// assert_eq!(conn.read(&mut buf)?, 4);
/// conn.write_all(b"PONG")?;
/// client.read_exact(&mut buf)?;
/// assert_eq!(&buf, b"PONG");
/// # Ok::<(), std::io::Error>(())
/// ```
#[derive(Debug)]
pub struct Socket {
    pub(crate) fd: c_int,
}

impl Socket {
    /// The raw file descriptor. Borrowed — the `Socket` retains ownership.
    #[inline]
    pub fn raw(&self) -> i32 {
        self.fd
    }

    /// Accept one inbound connection. On a non-blocking listener with no pending
    /// connection this returns `Err` with kind `WouldBlock`.
    ///
    /// # Errors
    ///
    /// Returns `WouldBlock` on a non-blocking listener with nothing pending,
    /// and the OS error from `accept(2)` otherwise.
    pub fn accept(&self) -> io::Result<Socket> {
        // SAFETY: `self.fd` is open for the life of this `Socket` — the type owns it and only `Drop` closes it. Both address-out pointers are
        // null, which `accept(2)` documents as "do not report the peer address".
        let fd = unsafe { ffi::accept(self.fd, ptr::null_mut(), ptr::null_mut()) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Socket { fd })
    }

    /// Read into `buf`, returning the byte count (0 == EOF). Retries on EINTR.
    /// On a non-blocking socket with no data, returns `WouldBlock`.
    ///
    /// # Errors
    ///
    /// Returns `WouldBlock` on a non-blocking socket with no data, and the OS
    /// error from `read(2)` other than `EINTR` otherwise.
    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            // SAFETY: `self.fd` is open for the life of this `Socket` — the type owns it and only `Drop` closes it. `buf` is a live mutable slice, so
            // its pointer is valid for `buf.len()` writes and the kernel writes no further.
            let n = unsafe { ffi::read(self.fd, buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            return Ok(n as usize);
        }
    }

    /// Whether the peer has gone — a non-blocking, non-consuming probe that
    /// asks the kernel directly rather than the reactor's completion backlog.
    ///
    /// `recv` with `MSG_PEEK | MSG_DONTWAIT` reads nothing from the stream:
    /// it returns 0 once the peer's FIN has reached the kernel (EOF), a
    /// positive count if unread bytes are queued (peer alive, and its FIN
    /// hasn't been read yet either way), or `EWOULDBLOCK` when the socket is
    /// open with nothing pending. So `true` = the connection is closed or
    /// reset even if this shard has not yet reaped the recv completion that
    /// would tell it so — which is exactly the case a cross-shard block
    /// serve must catch before delivering a popped element to a dead client.
    /// `EINTR` retries; any other error is treated as gone.
    pub fn peer_gone(&self) -> bool {
        let mut byte = [0u8; 1];
        loop {
            // SAFETY: `self.fd` is open for the life of this `Socket` — the type owns it and only `Drop` closes it. `byte` is a live 1-byte array and the
            // length passed is 1, so the kernel may write at most that one byte.
            let n = unsafe {
                ffi::recv(
                    self.fd,
                    byte.as_mut_ptr().cast::<c_void>(),
                    1,
                    crate::addr::MSG_PEEK | crate::addr::MSG_DONTWAIT,
                )
            };
            if n == 0 {
                return true; // EOF: peer sent FIN
            }
            if n > 0 {
                return false; // unread data queued: peer still there
            }
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            // WouldBlock = open, nothing pending = alive. Anything else
            // (ECONNRESET, ENOTCONN, EBADF, …) = gone.
            return e.kind() != io::ErrorKind::WouldBlock;
        }
    }

    /// A single `write` syscall; may write fewer bytes than requested, or return
    /// `WouldBlock` on a full non-blocking socket. Retries on EINTR.
    ///
    /// # Errors
    ///
    /// Returns `WouldBlock` on a full non-blocking socket, and the OS error
    /// from `write(2)` other than `EINTR` otherwise, such as `EPIPE`.
    pub fn write(&self, buf: &[u8]) -> io::Result<usize> {
        loop {
            // SAFETY: `self.fd` is open for the life of this `Socket` — the type owns it and only `Drop` closes it. `buf` is a live shared slice, so its
            // pointer is valid for `buf.len()` reads and the kernel reads no further.
            let n = unsafe { ffi::write(self.fd, buf.as_ptr().cast::<c_void>(), buf.len()) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            return Ok(n as usize);
        }
    }

    /// Write the whole buffer (blocking-socket convenience).
    ///
    /// # Errors
    ///
    /// Returns `WriteZero` when a write accepts no bytes, and the first error
    /// from [`Socket::write`] otherwise; part of `buf` may have been sent.
    pub fn write_all(&self, mut buf: &[u8]) -> io::Result<()> {
        while !buf.is_empty() {
            let n = self.write(buf)?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "write returned 0"));
            }
            buf = &buf[n..];
        }
        Ok(())
    }

    /// Shut both directions (`shutdown(2)` with `SHUT_RDWR`). On Linux, a
    /// listening socket stops listening at once, even while
    /// something else — an io_uring accept still in flight — holds a
    /// reference that keeps the descriptor open; new connections are then
    /// refused instead of queueing where nothing will accept them.
    ///
    /// # Errors
    ///
    /// The OS error: `ENOTCONN` for a socket that is not connected, which
    /// on macOS and the BSDs includes a listening one.
    ///
    /// ```
    /// # #[cfg(target_os = "linux")] {
    /// let l = kevy_sys::Socket::tcp_listen([127, 0, 0, 1], 0, 16)?;
    /// let port = l.local_port()?;
    /// l.shutdown()?;
    /// assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
    /// # }
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn shutdown(&self) -> io::Result<()> {
        // SAFETY: `self.fd` is open for the life of this `Socket`;
        // shutdown(2) takes plain integers.
        if unsafe { ffi::shutdown(self.fd, crate::interrupt::SHUT_RDWR) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Put the socket into non-blocking mode (`O_NONBLOCK`).
    ///
    /// # Errors
    ///
    /// Returns the OS error from `fcntl(2)`.
    pub fn set_nonblocking(&self) -> io::Result<()> {
        set_fd_nonblocking(self.fd)
    }

    /// Disable Nagle's algorithm (`TCP_NODELAY`) for low-latency replies.
    ///
    /// # Errors
    ///
    /// Returns the OS error from `setsockopt(2)`, such as `EINVAL` on a
    /// socket that is not TCP.
    pub fn set_nodelay(&self) -> io::Result<()> {
        let one: c_int = 1;
        // SAFETY: `self.fd` is open for the life of this `Socket` — the type owns it and only `Drop` closes it. `one` is a live `c_int` on this frame
        // and the length passed is exactly `size_of::<c_int>()`, so the kernel reads
        // only within it.
        let r = unsafe {
            ffi::setsockopt(
                self.fd,
                IPPROTO_TCP,
                TCP_NODELAY,
                (&raw const one).cast::<c_void>(),
                size_of::<c_int>() as u32,
            )
        };
        if r < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// The local port this socket is bound to (host byte order).
    ///
    /// # Errors
    ///
    /// Returns the OS error from `getsockname(2)`.
    pub fn local_port(&self) -> io::Result<u16> {
        let mut addr = SockaddrIn::zeroed();
        let mut len = size_of::<SockaddrIn>() as u32;
        let r =
            // SAFETY: `self.fd` is open for the life of this `Socket` — the type owns it and only `Drop` closes it. `addr` and `len` are live locals; `len`
            // starts at `size_of::<SockaddrIn>()`, bounding what `getsockname(2)` may write
            // into `addr`.
            unsafe { ffi::getsockname(self.fd, (&raw mut addr).cast::<c_void>(), &raw mut len) };
        if r < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(u16::from_be(addr.sin_port))
    }

    /// The peer's IPv4 address + port. Used by the replication
    /// listener to record the (ip, port) of every connected replica
    /// for `INFO replication` / `ROLE` reporting. IPv4 only —
    /// matches the rest of kevy-sys, which has not yet grown IPv6.
    ///
    /// # Errors
    ///
    /// Returns the OS error from `getpeername(2)`, such as `ENOTCONN`.
    pub fn peer_addr(&self) -> io::Result<(std::net::Ipv4Addr, u16)> {
        let mut addr = SockaddrIn::zeroed();
        let mut len = size_of::<SockaddrIn>() as u32;
        let r =
            // SAFETY: `self.fd` is open for the life of this `Socket` — the type owns it and only `Drop` closes it. `addr` and `len` are live locals; `len`
            // starts at `size_of::<SockaddrIn>()`, bounding what `getpeername(2)` may write
            // into `addr`.
            unsafe { ffi::getpeername(self.fd, (&raw mut addr).cast::<c_void>(), &raw mut len) };
        if r < 0 {
            return Err(io::Error::last_os_error());
        }
        // `sin_addr` is stored in network byte order as a u32 of the
        // packed octets — `u32::from_ne_bytes(ip)` on construction
        // (see [`SockaddrIn::new_v4`]) is the inverse of the bytes
        // we want here.
        let octets = addr.sin_addr.to_ne_bytes();
        Ok((std::net::Ipv4Addr::from(octets), u16::from_be(addr.sin_port)))
    }
}

impl AsRawFd for Socket {
    fn as_raw_fd(&self) -> RawFd {
        self.fd
    }
}

/// Wraps an already-open fd (e.g. one accepted by io_uring) into an owning
/// `Socket` that closes it on drop.
///
/// ```
/// use std::os::fd::{FromRawFd, IntoRawFd};
/// let listener = kevy_sys::Socket::tcp_listen([127, 0, 0, 1], 0, 16)?;
/// let fd = listener.into_raw_fd();
/// // SAFETY: `fd` came out of a socket that gave up ownership of it.
/// let again = unsafe { kevy_sys::Socket::from_raw_fd(fd) };
/// assert_eq!(again.raw(), fd);
/// # Ok::<(), std::io::Error>(())
/// ```
impl FromRawFd for Socket {
    /// # Safety
    /// `fd` must be a valid open descriptor whose ownership is transferred here.
    unsafe fn from_raw_fd(fd: RawFd) -> Socket {
        Socket { fd }
    }
}

impl IntoRawFd for Socket {
    fn into_raw_fd(self) -> RawFd {
        let fd = self.fd;
        // ownership of the fd leaves with the return value, so no close
        core::mem::forget(self);
        fd
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        // SAFETY: `self.fd` was open for the life of this `Socket` and this is the only
        // close: `Socket` has no `Copy`/`Clone`, so no second owner can close it again,
        // and nothing reads `self.fd` after `drop`.
        unsafe {
            ffi::close(self.fd);
        }
    }
}

/// Set `O_NONBLOCK` on a raw fd (sockets and pipe ends alike).
pub(crate) fn set_fd_nonblocking(fd: c_int) -> io::Result<()> {
    // SAFETY: `fd` is a descriptor the caller holds open across this call.
    // `F_GETFL` takes no third argument; the `0` is the required placeholder.
    let flags = unsafe { ffi::fcntl(fd, F_GETFL, 0) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: same open `fd`. `F_SETFL` takes the flag word by value, so there is
    // no pointer for the kernel to dereference.
    if unsafe { ffi::fcntl(fd, F_SETFL, flags | O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn setsockopt_int(fd: c_int, level: c_int, name: c_int, val: c_int) -> io::Result<()> {
    // SAFETY: `fd` is a descriptor the caller holds open across this call. `val` is
    // a live `c_int` on this frame and the length passed is exactly
    // `size_of::<c_int>()`, so the kernel reads only within it.
    let r = unsafe {
        ffi::setsockopt(
            fd,
            level,
            name,
            (&raw const val).cast::<c_void>(),
            size_of::<c_int>() as u32,
        )
    };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn listen_inner(ip: [u8; 4], port: u16, backlog: i32, reuseport: bool) -> io::Result<Socket> {
    // SAFETY: `socket(2)` takes three integers by value — no pointer is dereferenced.
    // A negative return is checked below before the fd is wrapped.
    let fd = unsafe { ffi::socket(AF_INET, SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let sock = Socket { fd }; // owns fd: any early return closes it

    setsockopt_int(fd, SOL_SOCKET, SO_REUSEADDR, 1)?;
    if reuseport {
        // Each thread-per-core shard opens its own listener on the same port;
        // the kernel load-balances accepted connections across them.
        setsockopt_int(fd, SOL_SOCKET, SO_REUSEPORT, 1)?;
    }

    let addr = SockaddrIn::new(ip, port);
    // SAFETY: `fd` is the descriptor just created and now owned by `sock`, so it stays
    // open until this function returns. `addr` is a live local and the length passed
    // is exactly `size_of::<SockaddrIn>()`.
    let r = unsafe {
        ffi::bind(fd, (&raw const addr).cast::<c_void>(), size_of::<SockaddrIn>() as u32)
    };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is still owned by `sock` and open; `listen(2)` takes both arguments
    // by value.
    if unsafe { ffi::listen(fd, backlog) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(sock)
}

impl Socket {
    /// Create a blocking IPv4 TCP listener bound to `ip:port` with `SO_REUSEADDR`.
    /// Pass `port == 0` to let the OS assign an ephemeral port.
    ///
    /// ```
    /// let listener = kevy_sys::Socket::tcp_listen([127, 0, 0, 1], 0, 16)?;
    /// assert!(listener.local_port()? > 0);
    /// # Ok::<(), std::io::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the OS error from `socket(2)`, `setsockopt(2)`, `bind(2)` or
    /// `listen(2)`, such as `EADDRINUSE` when the port is taken.
    pub fn tcp_listen(ip: [u8; 4], port: u16, backlog: i32) -> io::Result<Socket> {
        listen_inner(ip, port, backlog, false)
    }

    /// Like [`Socket::tcp_listen`] but also sets `SO_REUSEPORT`, so multiple listeners can
    /// share one port (one per thread-per-core shard).
    ///
    /// ```
    /// let a = kevy_sys::Socket::tcp_listen_reuseport([127, 0, 0, 1], 0, 16)?;
    /// // a second listener on the very same port, as each shard binds its own
    /// let b = kevy_sys::Socket::tcp_listen_reuseport([127, 0, 0, 1], a.local_port()?, 16)?;
    /// assert_eq!(b.local_port()?, a.local_port()?);
    /// # Ok::<(), std::io::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// The same as [`Socket::tcp_listen`].
    pub fn tcp_listen_reuseport(ip: [u8; 4], port: u16, backlog: i32) -> io::Result<Socket> {
        listen_inner(ip, port, backlog, true)
    }

    /// Create a blocking AF_UNIX stream listener bound to `path`. Unlinks any
    /// existing file at the path first (mirroring valkey/redis's `unixsocket`
    /// option). UDS bypasses the TCP stack — useful when client+server are on
    /// the same host and the TCP loopback round-trip is the bench-shape floor.
    ///
    /// ```
    /// use std::os::unix::ffi::OsStrExt;
    /// let path = std::env::temp_dir().join(format!("kevy-{}.sock", std::process::id()));
    /// let listener = kevy_sys::Socket::unix_listen(path.as_os_str().as_bytes(), 128)?;
    /// let _client = std::os::unix::net::UnixStream::connect(&path)?;
    /// assert!(listener.accept().is_ok());
    /// std::fs::remove_file(&path)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns `InvalidInput` when `path` is empty or too long for a socket
    /// address, and the OS error from `socket(2)`, `bind(2)` or `listen(2)`.
    pub fn unix_listen(path: &[u8], backlog: i32) -> io::Result<Socket> {
        // Best-effort unlink so subsequent bind doesn't EADDRINUSE on restart.
        // Convert path to a NUL-terminated CString for libc::unlink.
        if let Ok(c) = std::ffi::CString::new(path) {
            // SAFETY: `c` is a live `CString`, so its pointer is NUL-terminated and valid for
            // the whole call. A failed unlink is deliberately ignored — the bind below is what
            // decides whether the path was usable.
            unsafe {
                ffi::unlink(c.as_ptr());
            }
        }

        // SAFETY: `socket(2)` takes three integers by value — no pointer is dereferenced.
        // A negative return is checked below before the fd is wrapped.
        let fd = unsafe { ffi::socket(AF_UNIX, SOCK_STREAM, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let sock = Socket { fd };

        let (addr, len) = SockaddrUn::new(path)?;
        // SAFETY: `fd` is owned by `sock` and open. `addr` is a live local and `len` is the
        // length `SockaddrUn::new` computed for it, so the kernel reads only within it.
        let r = unsafe { ffi::bind(fd, (&raw const addr).cast::<c_void>(), len) };
        if r < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is still owned by `sock` and open; `listen(2)` takes both arguments
        // by value.
        if unsafe { ffi::listen(fd, backlog) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // World-writable so clients with different uid can connect (redis SOP).
        // Use libc::chmod via CString.
        if let Ok(c) = std::ffi::CString::new(path) {
            // SAFETY: `c` is a live `CString`, so its pointer is NUL-terminated and valid for
            // the whole call.
            unsafe { ffi::chmod(c.as_ptr(), 0o777) };
        }
        Ok(sock)
    }
}
