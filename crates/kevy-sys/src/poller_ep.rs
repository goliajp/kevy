//! Linux epoll-backed `Poller`. Wired by `lib.rs` via a cfg-gated
//! `pub use`. The macOS / iOS kqueue twin lives in [`crate::poller_kq`].

use core::ffi::c_int;
use std::io;
use std::ptr;

use crate::{Event, Interest, WAIT_CAPACITY, ffi};

mod ep {
    pub const EPOLL_CLOEXEC: super::c_int = 0x80000;
    pub const EPOLL_CTL_ADD: super::c_int = 1;
    pub const EPOLL_CTL_DEL: super::c_int = 2;
    pub const EPOLL_CTL_MOD: super::c_int = 3;
    pub const EPOLLIN: u32 = 0x001;
    pub const EPOLLOUT: u32 = 0x004;
    pub const EPOLLERR: u32 = 0x008;
    pub const EPOLLHUP: u32 = 0x010;
    pub const EPOLLRDHUP: u32 = 0x2000;
}

/// Edge/level-readiness poller. macOS: kqueue. Linux: epoll. Same API on both.
///
/// # Examples
///
/// ```
/// use kevy_sys::{Interest, Poller, Socket};
///
/// let listener = Socket::tcp_listen([127, 0, 0, 1], 0, 16)?;
/// listener.set_nonblocking()?;
/// let poller = Poller::new()?;
/// poller.add(listener.raw(), Interest::READ)?;
///
/// let mut events = Vec::new();
/// assert_eq!(poller.wait(&mut events, Some(10))?, 0); // nobody has connected
///
/// let _client = std::net::TcpStream::connect(("127.0.0.1", listener.local_port()?))?;
/// poller.wait(&mut events, Some(2000))?;
/// assert!(events.iter().any(|ev| ev.fd == listener.raw() && ev.readable));
/// let _conn = listener.accept()?;
///
/// poller.delete(listener.raw())?; // stop watching before the fd closes
/// # Ok::<(), std::io::Error>(())
/// ```
#[derive(Debug)]
pub struct Poller {
    epfd: c_int,
}

impl Poller {
    /// Creates a fresh epoll instance (`EPOLL_CLOEXEC`, closed on drop).
    /// Errors surface the raw OS error from `epoll_create1(2)`.
    ///
    /// # Errors
    ///
    /// Returns the OS error from `epoll_create1(2)`, such as `EMFILE`.
    pub fn new() -> io::Result<Self> {
        // SAFETY: `epoll_create1(2)` takes one integer by value and dereferences nothing.
        // A negative return is checked below before the fd is wrapped.
        let epfd = unsafe { ffi::epoll_create1(ep::EPOLL_CLOEXEC) };
        if epfd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Poller { epfd })
    }

    fn mask(interest: Interest) -> u32 {
        let mut m = ep::EPOLLRDHUP;
        if interest.is_readable() {
            m |= ep::EPOLLIN;
        }
        if interest.is_writable() {
            m |= ep::EPOLLOUT;
        }
        m
    }

    fn ctl(&self, op: c_int, fd: i32, interest: Interest) -> io::Result<()> {
        let mut ev = ffi::EpollEvent { events: Self::mask(interest), data: fd as u64 };
        // SAFETY: `self.epfd` is open for the life of this `Poller` — `Drop` is the only
        // close. `ev` is a live local and `epoll_ctl(2)` reads it only for the
        // duration of the call.
        let r = unsafe { ffi::epoll_ctl(self.epfd, op, fd, &raw mut ev) };
        if r < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Register `fd`, enabling the read/write filters per `interest`.
    ///
    /// # Errors
    ///
    /// Returns the OS error from `epoll_ctl(2)`, such as `EEXIST` when `fd` is
    /// already registered or `EBADF` when it is not open.
    pub fn add(&self, fd: i32, interest: Interest) -> io::Result<()> {
        self.ctl(ep::EPOLL_CTL_ADD, fd, interest)
    }

    /// Change the read/write interest of an already-registered `fd`.
    ///
    /// # Errors
    ///
    /// Returns the OS error from `epoll_ctl(2)`, such as `ENOENT` when `fd` is
    /// not registered.
    pub fn modify(&self, fd: i32, interest: Interest) -> io::Result<()> {
        self.ctl(ep::EPOLL_CTL_MOD, fd, interest)
    }

    /// Deregister `fd` from the epoll set.
    ///
    /// # Errors
    ///
    /// Returns the OS error from `epoll_ctl(2)`, such as `ENOENT` when `fd` is
    /// not registered.
    pub fn delete(&self, fd: i32) -> io::Result<()> {
        // SAFETY: `self.epfd` is open for the life of this `Poller` — `Drop` is the only
        // close. `epoll_ctl(2)` with `EPOLL_CTL_DEL` ignores the event
        // pointer, which is why null is the documented argument here.
        let r = unsafe { ffi::epoll_ctl(self.epfd, ep::EPOLL_CTL_DEL, fd, ptr::null_mut()) };
        if r < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Wait for readiness, filling `out`. `timeout_ms == None` blocks forever.
    ///
    /// # Errors
    ///
    /// Returns the OS error from `epoll_wait(2)` other than `EINTR`, which
    /// returns `Ok(0)` instead.
    pub fn wait(&self, out: &mut Vec<Event>, timeout_ms: Option<i32>) -> io::Result<usize> {
        out.clear();
        // Stack, not heap: this runs on every iteration of the shard's
        // busy-poll body, and a `Vec::with_capacity` here was one malloc
        // plus one free of 12 KB per iteration. See the kqueue twin for
        // the reasoning; no throughput claim is made, only that the
        // allocation is gone and the signature is unchanged.
        let mut raw =
            [const { core::mem::MaybeUninit::<ffi::EpollEvent>::uninit() }; WAIT_CAPACITY];
        // SAFETY: `self.epfd` is open for the life of this `Poller` — `Drop` is the only
        // close. `raw` is `WAIT_CAPACITY` elements and that same number is passed as the
        // array length, so the kernel writes only within it.
        let n = unsafe {
            ffi::epoll_wait(
                self.epfd,
                raw.as_mut_ptr().cast::<ffi::EpollEvent>(),
                WAIT_CAPACITY as c_int,
                timeout_ms.unwrap_or(-1),
            )
        };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                return Ok(0);
            }
            return Err(e);
        }
        // `n >= 0` was checked above and `n <= WAIT_CAPACITY` is the length we passed, so
        // this slice is inside the array and every element of it was written by the kernel.
        for ev in &raw[..n as usize] {
            // SAFETY: `epoll_wait` reported `n` events, so each element here was
            // initialised by the kernel before it returned.
            let ev = unsafe { ev.assume_init_ref() };
            let flags = ev.events; // copy out (struct may be packed on x86_64)
            let fd = ev.data as i32;
            let hup = flags & (ep::EPOLLHUP | ep::EPOLLERR | ep::EPOLLRDHUP) != 0;
            out.push(Event {
                fd,
                readable: flags & (ep::EPOLLIN | ep::EPOLLHUP | ep::EPOLLERR) != 0,
                writable: flags & ep::EPOLLOUT != 0,
                hup,
            });
        }
        Ok(out.len())
    }
}

impl Drop for Poller {
    fn drop(&mut self) {
        // SAFETY: `self.epfd` was open for the life of this `Poller` and this is the only
        // close: `Poller` is neither `Copy` nor `Clone`.
        unsafe {
            ffi::close(self.epfd);
        }
    }
}
