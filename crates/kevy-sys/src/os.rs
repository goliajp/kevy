//! The C library's memory and process calls, declared once for every kevy
//! crate that needs them — the allocator, the huge-page advisor, the
//! io_uring binding and the test harness included. This module needs no
//! `std`, so `no_std` crates take it with `default-features = false`.
//!
//! Declarations only; each caller keeps its own constants and its own
//! `// SAFETY:` argument at the call.
//!
//! ```
//! # #[cfg(unix)] {
//! // SAFETY: sysconf reads a configuration value and touches no memory.
//! let page = unsafe { kevy_sys::os::sysconf(if cfg!(target_os = "macos") { 29 } else { 30 }) };
//! assert!(page >= 4096);
//! # }
//! ```

#[cfg(unix)]
use core::ffi::{c_int, c_void};

/// C's `off_t`, the type of `mmap`'s offset: 32 bits on 32-bit glibc and
/// Android, 64 on musl (every target) and on every 64-bit target.
///
/// ```
/// # #[cfg(unix)] {
/// let bits = 8 * core::mem::size_of::<kevy_sys::os::OffT>();
/// assert!(bits == 32 || bits == 64);
/// if cfg!(target_pointer_width = "64") {
///     assert_eq!(bits, 64);
/// }
/// # }
/// ```
#[cfg(all(unix, target_pointer_width = "32", not(target_env = "musl")))]
pub type OffT = core::ffi::c_long;
/// C's `off_t`, the type of `mmap`'s offset: 32 bits on 32-bit glibc and
/// Android, 64 on musl (every target) and on every 64-bit target.
///
/// ```
/// # #[cfg(unix)] {
/// let bits = 8 * core::mem::size_of::<kevy_sys::os::OffT>();
/// assert!(bits == 32 || bits == 64);
/// if cfg!(target_pointer_width = "64") {
///     assert_eq!(bits, 64);
/// }
/// # }
/// ```
#[cfg(all(unix, not(all(target_pointer_width = "32", not(target_env = "musl")))))]
pub type OffT = i64;

#[cfg(unix)]
unsafe extern "C" {
    /// `mmap(2)`.
    ///
    /// ```
    /// # #[cfg(unix)] {
    /// use kevy_sys::os::{mmap, munmap};
    /// let anon = if cfg!(any(target_os = "linux", target_os = "android")) { 0x20 } else { 0x1000 };
    /// // SAFETY: a fresh private anonymous mapping of one page, written and
    /// // read only inside its length, then unmapped once.
    /// unsafe {
    ///     let p = mmap(core::ptr::null_mut(), 4096, 0x1 | 0x2, 0x02 | anon, -1, 0);
    ///     assert_ne!(p as isize, -1);
    ///     *p.cast::<u8>() = 7;
    ///     assert_eq!(*p.cast::<u8>(), 7);
    ///     assert_eq!(munmap(p, 4096), 0);
    /// }
    /// # }
    /// ```
    pub fn mmap(
        addr: *mut c_void,
        length: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: OffT,
    ) -> *mut c_void;
    /// `munmap(2)`.
    ///
    /// ```
    /// # #[cfg(unix)] {
    /// use kevy_sys::os::{mmap, munmap};
    /// let anon = if cfg!(any(target_os = "linux", target_os = "android")) { 0x20 } else { 0x1000 };
    /// // SAFETY: the mapping is created here and unmapped once; an address
    /// // that is not page-aligned is rejected without touching memory.
    /// unsafe {
    ///     let p = mmap(core::ptr::null_mut(), 8192, 0x1, 0x02 | anon, -1, 0);
    ///     assert_ne!(p as isize, -1);
    ///     assert_eq!(munmap(p.cast::<u8>().add(1).cast(), 4096), -1);
    ///     assert_eq!(munmap(p, 8192), 0);
    /// }
    /// # }
    /// ```
    pub fn munmap(addr: *mut c_void, length: usize) -> c_int;
    /// `madvise(2)`.
    ///
    /// ```
    /// # #[cfg(unix)] {
    /// use kevy_sys::os::{madvise, mmap, munmap};
    /// let anon = if cfg!(any(target_os = "linux", target_os = "android")) { 0x20 } else { 0x1000 };
    /// // SAFETY: advice (MADV_NORMAL = 0) on a mapping created here, which is
    /// // unmapped once afterwards.
    /// unsafe {
    ///     let p = mmap(core::ptr::null_mut(), 4096, 0x1 | 0x2, 0x02 | anon, -1, 0);
    ///     assert_ne!(p as isize, -1);
    ///     assert_eq!(madvise(p, 4096, 0), 0);
    ///     assert_eq!(munmap(p, 4096), 0);
    /// }
    /// # }
    /// ```
    pub fn madvise(addr: *mut c_void, length: usize, advice: c_int) -> c_int;
    /// `sysconf(3)`.
    ///
    /// ```
    /// # #[cfg(unix)] {
    /// let pagesize = if cfg!(target_os = "macos") { 29 } else { 30 };
    /// // SAFETY: sysconf reads a configuration value and touches no memory.
    /// let page = unsafe { kevy_sys::os::sysconf(pagesize) };
    /// assert!(page > 0 && (page as u64).is_power_of_two());
    /// # }
    /// ```
    pub fn sysconf(name: c_int) -> core::ffi::c_long;
    /// `close(2)`.
    ///
    /// ```
    /// # #[cfg(unix)] {
    /// use std::os::fd::IntoRawFd;
    /// let fd = std::fs::File::open(std::env::current_exe().unwrap()).unwrap().into_raw_fd();
    /// // SAFETY: `fd` was released from its File above and is closed once;
    /// // the second call only reports that it is no longer open.
    /// unsafe {
    ///     assert_eq!(kevy_sys::os::close(fd), 0);
    ///     assert_eq!(kevy_sys::os::close(fd), -1);
    /// }
    /// # }
    /// ```
    pub fn close(fd: c_int) -> c_int;
    /// `setrlimit(2)`; `rlim` points at `{ rlim_cur: u64, rlim_max: u64 }`.
    ///
    /// ```
    /// # #[cfg(unix)] {
    /// const RLIMIT_CORE: i32 = 4;
    /// let above_max: [u64; 2] = [1, 0];
    /// let none: [u64; 2] = [0, 0];
    /// // SAFETY: each pointer is to two u64s that outlive the call; only this
    /// // process's core-dump limit changes, and only downwards.
    /// unsafe {
    ///     assert_eq!(kevy_sys::os::setrlimit(RLIMIT_CORE, above_max.as_ptr().cast()), -1);
    ///     assert_eq!(kevy_sys::os::setrlimit(RLIMIT_CORE, none.as_ptr().cast()), 0);
    /// }
    /// # }
    /// ```
    pub fn setrlimit(resource: c_int, rlim: *const c_void) -> c_int;
    /// `kill(2)`; `pid` is a C `pid_t`, which is `int` on every unix kevy
    /// builds for.
    ///
    /// ```
    /// # #[cfg(unix)] {
    /// let me = std::process::id() as i32;
    /// // SAFETY: signal 0 only checks that the process exists.
    /// assert_eq!(unsafe { kevy_sys::os::kill(me, 0) }, 0);
    /// # }
    /// ```
    pub fn kill(pid: c_int, sig: c_int) -> c_int;
}

#[cfg(any(target_os = "linux", target_os = "android"))]
unsafe extern "C" {
    /// `syscall(2)`, for calls without a C library wrapper (io_uring).
    /// Variadic in C.
    ///
    /// ```
    /// # #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))] {
    /// let getpid = if cfg!(target_arch = "x86_64") { 39 } else { 172 };
    /// // SAFETY: getpid takes no arguments and touches no memory.
    /// let pid = unsafe { kevy_sys::os::syscall(getpid) };
    /// assert_eq!(pid, i64::from(std::process::id()));
    /// # }
    /// ```
    pub fn syscall(num: core::ffi::c_long, ...) -> core::ffi::c_long;
}
