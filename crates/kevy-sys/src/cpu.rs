//! CPU time the whole process has used, as C's `clock()` measures it.

use core::ffi::c_int;

use core::ffi::c_long;

/// C's `struct timespec`. `tv_nsec` is a `long` everywhere; `tv_sec` is a
/// `long` too, except on 32-bit musl, whose 64-bit `time_t` sits beside a
/// 32-bit `long` padded to 16 bytes (and is read through
/// `__clock_gettime64`).
#[cfg(not(all(target_pointer_width = "32", target_env = "musl")))]
#[repr(C)]
struct Timespec {
    sec: c_long,
    nsec: c_long,
}

/// See the other target's definition.
#[cfg(all(target_pointer_width = "32", target_env = "musl"))]
#[repr(C)]
struct Timespec {
    sec: i64,
    nsec: c_long,
    _pad: c_long,
}

#[cfg(not(all(target_pointer_width = "32", target_env = "musl")))]
const _: () = assert!(size_of::<Timespec>() == 2 * size_of::<c_long>());
#[cfg(all(target_pointer_width = "32", target_env = "musl"))]
const _: () = assert!(size_of::<Timespec>() == 16);

#[cfg(target_os = "linux")]
const CLOCK_PROCESS_CPUTIME_ID: c_int = 2;
#[cfg(target_os = "macos")]
const CLOCK_PROCESS_CPUTIME_ID: c_int = 12;

unsafe extern "C" {
    #[cfg_attr(
        all(target_pointer_width = "32", target_env = "musl"),
        link_name = "__clock_gettime64"
    )]
    fn clock_gettime(clock: c_int, tp: *mut Timespec) -> c_int;
}

/// CPU time the whole process has used, in nanoseconds, or `None` if the
/// clock cannot be read.
///
/// ```
/// let a = kevy_sys::process_cpu_ns().expect("supported here");
/// let v: Vec<u64> = (0..1_000_000).collect();
/// assert!(v.iter().sum::<u64>() > 0);
/// assert!(kevy_sys::process_cpu_ns().expect("supported here") >= a);
/// ```
pub fn process_cpu_ns() -> Option<u64> {
    // SAFETY: an all-zero timespec is a valid value of every layout above.
    let mut ts: Timespec = unsafe { core::mem::zeroed() };
    // SAFETY: `ts` is a live, writable `struct timespec` (layout asserted
    // above) and the clock id is the one this target defines.
    if unsafe { clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &mut ts) } != 0 {
        return None;
    }
    let n = |v: i64| u64::try_from(v).unwrap_or(0);
    #[allow(clippy::useless_conversion, reason = "a `long` is 32 bits on 32-bit targets")]
    let (sec, nsec) = (i64::from(ts.sec), i64::from(ts.nsec));
    Some(n(sec) * 1_000_000_000 + n(nsec))
}
