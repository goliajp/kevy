//! CPU time the whole process has used, as C's `clock()` measures it.

use core::ffi::c_int;

#[repr(C)]
struct Timespec {
    sec: i64,
    nsec: i64,
}

const _: () = assert!(size_of::<Timespec>() == 16);

#[cfg(target_os = "linux")]
const CLOCK_PROCESS_CPUTIME_ID: c_int = 2;
#[cfg(target_os = "macos")]
const CLOCK_PROCESS_CPUTIME_ID: c_int = 12;

unsafe extern "C" {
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
    let mut ts = Timespec { sec: 0, nsec: 0 };
    // SAFETY: `ts` is a live, writable `struct timespec` (layout asserted
    // above) and the clock id is the one this target defines.
    if unsafe { clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &mut ts) } != 0 {
        return None;
    }
    let n = |v: i64| u64::try_from(v).unwrap_or(0);
    Some(n(ts.sec) * 1_000_000_000 + n(ts.nsec))
}
