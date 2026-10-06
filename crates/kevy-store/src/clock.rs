//! Monotonic deadline clock. The store measures time as `u64` nanoseconds
//! since a process-start epoch; every `Entry::expire_at_ns` is a deadline in
//! that unit, packed as `Option<NonZeroU64>` so the niche keeps the field at
//! 8 bytes (vs 16 for a bare `Option`).
//!
//! A deadline too far off for that unit — 2^63 ns, some 292 years, past the
//! clock's start — is kept instead as its Unix milliseconds with the top bit
//! set ([`UNIX_MS_TAG`]). Such a value is larger than any reading of the
//! clock, so the expiry check, `deadline <= now`, never takes it as due and
//! needs no second branch; only reading a deadline back decodes it.
//!
//! The clock *source* is cfg-gated:
//!
//! - **native** (every target except `wasm32-unknown-unknown`, unless the
//!   `external-clock` feature is on): the OS monotonic clock via
//!   [`std::time::Instant`].
//! - **host-fed** (`wasm32-unknown-unknown`, which has no `Instant` —
//!   `Instant::now()` traps there — and any build with `external-clock`, for
//!   no_std targets): the embedding host feeds time into an `AtomicU64` via
//!   [`set_clock_ns`] and `now_ns` just reads it. Until the host feeds a value
//!   the clock reads `0` (epoch) → keys look live and never expire early, the
//!   safe direction.

use core::num::NonZeroU64;
use core::time::Duration;

/// Encode an absolute deadline (ns since epoch) as a packed `Option`. `None`
/// only when `deadline_ns == 0` — the niche sentinel, which a real TTL'd key
/// never lands on (it would require a deadline exactly at process start).
#[inline]
pub(crate) fn pack_deadline(deadline_ns: u64) -> Option<NonZeroU64> {
    NonZeroU64::new(deadline_ns)
}

/// Set on a deadline that holds Unix milliseconds in its other 63 bits.
pub(crate) const UNIX_MS_TAG: u64 = 1 << 63;

/// A deadline kept as Unix milliseconds; Redis allows no more than
/// `i64::MAX`.
fn tagged(unix_ms: u64) -> u64 {
    UNIX_MS_TAG | unix_ms.min(UNIX_MS_TAG - 1)
}

/// The deadline `ttl` after `now` (ns since epoch): on the monotonic clock
/// while it reaches that far, else as Unix milliseconds.
#[inline]
pub(crate) fn deadline_at(now_ns: u64, ttl: Duration) -> u64 {
    let at = u64::try_from(ttl.as_nanos()).ok().and_then(|t| now_ns.checked_add(t));
    match at.filter(|&at| at < UNIX_MS_TAG) {
        Some(at) => at,
        None => {
            let ms = u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX);
            tagged(crate::now_unix_ms().saturating_add(ms))
        }
    }
}

/// The deadline at `unix_ms`, a moment after the wall clock's `wall_now_ns`,
/// given the monotonic clock's `now_ns` at the same instant.
#[inline]
pub(crate) fn deadline_at_unix_ms(unix_ms: u64, now_ns: u64, wall_now_ns: u64) -> u64 {
    let ahead = unix_ms.checked_mul(1_000_000).map(|at| at.saturating_sub(wall_now_ns));
    match ahead.and_then(|a| now_ns.checked_add(a)).filter(|&at| at < UNIX_MS_TAG) {
        Some(at) => at,
        None => tagged(unix_ms),
    }
}

/// Whole millis remaining from `now_ns` to a packed `deadline` (`0` once the
/// deadline is reached).
#[inline]
pub(crate) fn remaining_ms(deadline: NonZeroU64, now_ns: u64) -> u64 {
    let at = deadline.get();
    if at & UNIX_MS_TAG != 0 {
        return (at & !UNIX_MS_TAG).saturating_sub(crate::now_unix_ms());
    }
    at.saturating_sub(now_ns) / 1_000_000
}

/// A packed `deadline` as Unix milliseconds, to the nearest — the value
/// `PEXPIRETIME` reports, and the one a deadline is carried by when it
/// moves (to another key, another shard, a file) — given the monotonic
/// clock's `now_ns` and the wall clock's `wall_ns` at the same instant.
/// Written back through [`deadline_at_unix_ms`], it reads the same again.
#[inline]
pub(crate) fn deadline_unix_ms(deadline: NonZeroU64, now_ns: u64, wall_ns: u64) -> u64 {
    let at = deadline.get();
    if at & UNIX_MS_TAG != 0 {
        return at & !UNIX_MS_TAG;
    }
    let wall_at = match at.checked_sub(now_ns) {
        Some(ahead) => wall_ns.saturating_add(ahead),
        None => wall_ns.saturating_sub(now_ns - at),
    };
    wall_at.saturating_add(500_000) / 1_000_000
}

#[cfg(not(any(feature = "external-clock", all(target_arch = "wasm32", target_os = "unknown"))))]
mod source {
    use std::sync::OnceLock;
    use std::time::Instant;

    /// Process-start anchor: `now_ns` measures ns since this instant.
    /// Deadlines in this unit cover 2^63 ns (about 292 years) from it; the
    /// top bit marks a Unix-ms deadline instead.
    fn epoch() -> Instant {
        static EPOCH: OnceLock<Instant> = OnceLock::new();
        *EPOCH.get_or_init(Instant::now)
    }

    /// Monotonic ns since [`epoch`] — one `Instant::now()` read.
    #[inline]
    pub(crate) fn now_ns() -> u64 {
        Instant::now().saturating_duration_since(epoch()).as_nanos() as u64
    }
}

#[cfg(any(test, feature = "external-clock", all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) mod hostfed {
    //! One host-fed 64-bit cell, atomic on every target. Where the ISA
    //! has 64-bit atomics this is a plain `AtomicU64`; on 32-bit-only
    //! MCUs (ARMv7E-M etc.) it degrades to a single-writer seqlock over
    //! two `AtomicU32` halves — the host feeds the clock from one
    //! context, so the reader's retry loop settles immediately.
    #[cfg(target_has_atomic = "64")]
    use core::sync::atomic::AtomicU64;
    use core::sync::atomic::{AtomicU32, Ordering};

    #[cfg(target_has_atomic = "64")]
    #[cfg_attr(test, allow(dead_code))]
    pub(super) struct Cell(AtomicU64);

    #[cfg(target_has_atomic = "64")]
    #[cfg_attr(test, allow(dead_code))]
    impl Cell {
        pub(super) const fn new() -> Self {
            Cell(AtomicU64::new(0))
        }
        #[inline]
        pub(super) fn load(&self) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
        #[inline]
        pub(super) fn store(&self, v: u64) {
            self.0.store(v, Ordering::Relaxed);
        }
    }

    #[cfg(not(target_has_atomic = "64"))]
    pub(super) type Cell = SeqCell;

    /// Single-writer seqlock over two `AtomicU32` halves — the Cell
    /// form for ISAs without 64-bit atomics. Compiled on every target
    /// so the host test suite can exercise the retry protocol; only
    /// the `Cell` alias is gated.
    #[allow(dead_code)]
    pub(crate) struct SeqCell {
        seq: AtomicU32,
        hi: AtomicU32,
        lo: AtomicU32,
    }

    #[allow(dead_code)]
    impl SeqCell {
        pub(crate) const fn new() -> Self {
            SeqCell { seq: AtomicU32::new(0), hi: AtomicU32::new(0), lo: AtomicU32::new(0) }
        }
        #[inline]
        pub(crate) fn load(&self) -> u64 {
            loop {
                let s1 = self.seq.load(Ordering::Acquire);
                let hi = self.hi.load(Ordering::Acquire);
                let lo = self.lo.load(Ordering::Acquire);
                let s2 = self.seq.load(Ordering::Acquire);
                if s1 == s2 && s1 & 1 == 0 {
                    return (u64::from(hi) << 32) | u64::from(lo);
                }
            }
        }
        #[inline]
        pub(crate) fn store(&self, v: u64) {
            let s = self.seq.load(Ordering::Relaxed);
            self.seq.store(s.wrapping_add(1), Ordering::Release); // odd: write in flight
            self.hi.store((v >> 32) as u32, Ordering::Release);
            self.lo.store(v as u32, Ordering::Release);
            self.seq.store(s.wrapping_add(2), Ordering::Release); // even: settled
        }
    }
}

#[cfg(any(feature = "external-clock", all(target_arch = "wasm32", target_os = "unknown")))]
mod source {
    /// Host-fed monotonic clock. `wasm32-unknown-unknown` has no `Instant`,
    /// so the embedding (browser / JS / MCU firmware) advances this via
    /// [`set_clock_ns`].
    static MONO_NS: super::hostfed::Cell = super::hostfed::Cell::new();

    #[inline]
    pub(crate) fn now_ns() -> u64 {
        MONO_NS.load()
    }

    /// Feed the monotonic clock: `ns` is nanoseconds since an arbitrary fixed
    /// epoch (e.g. `Date.now() * 1e6`). The host should call this with a
    /// non-decreasing value before TTL-sensitive operations and once per
    /// reaper tick. A regression would make deadlines compare wrong, so keep
    /// it monotonic. Keep it below 2^63 too: a deadline too far off for the
    /// clock is stored with the top bit set, and a reading past 2^63 would
    /// take every such deadline as due.
    #[inline]
    pub fn set_clock_ns(ns: u64) {
        MONO_NS.store(ns);
    }
}

#[cfg(any(feature = "external-clock", all(target_arch = "wasm32", target_os = "unknown")))]
mod wall {
    /// Host-fed wall clock (Unix-epoch millis) for `now_unix_ms` —
    /// `SystemTime::now()` also traps on `wasm32-unknown-unknown`. Used by
    /// `XADD` auto-IDs and `EXPIREAT`/`PEXPIREAT`. Reads `0` until fed.
    static WALL_MS: super::hostfed::Cell = super::hostfed::Cell::new();

    #[inline]
    pub(crate) fn now_unix_ms() -> u64 {
        WALL_MS.load()
    }

    /// Feed the wall clock (Unix-epoch millis, e.g. `Date.now()`).
    #[inline]
    pub fn set_wall_clock_ms(ms: u64) {
        WALL_MS.store(ms);
    }
}

pub(crate) use source::now_ns;

#[cfg(any(feature = "external-clock", all(target_arch = "wasm32", target_os = "unknown")))]
pub use source::set_clock_ns;
#[cfg(any(feature = "external-clock", all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) use wall::now_unix_ms as wall_now_unix_ms;
#[cfg(any(feature = "external-clock", all(target_arch = "wasm32", target_os = "unknown")))]
pub use wall::set_wall_clock_ms;

#[cfg(test)]
mod seqlock_tests {
    /// The 32-bit fallback cell must never surface a torn value: a
    /// reader may only ever observe a (hi, lo) pair that some single
    /// write published together. One writer cycles through values
    /// whose halves are correlated (hi == !lo), readers assert the
    /// invariant on every load.
    #[test]
    fn hostfed_cell_never_tears_under_a_writer() {
        use super::hostfed::SeqCell as Cell;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let cell = Arc::new(Cell::new());
        let stop = Arc::new(AtomicBool::new(false));
        let writer = {
            let (cell, stop) = (Arc::clone(&cell), Arc::clone(&stop));
            std::thread::spawn(move || {
                let mut i: u32 = 1;
                while !stop.load(Ordering::Relaxed) {
                    let v = (u64::from(i) << 32) | u64::from(!i);
                    cell.store(v);
                    i = i.wrapping_add(1);
                }
            })
        };
        let readers: Vec<_> = (0..3)
            .map(|_| {
                let (cell, stop) = (Arc::clone(&cell), Arc::clone(&stop));
                std::thread::spawn(move || {
                    let mut seen = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        let v = cell.load();
                        if v != 0 {
                            let (hi, lo) = ((v >> 32) as u32, v as u32);
                            assert_eq!(hi, !lo, "torn read: {v:#x}");
                            seen += 1;
                        }
                    }
                    seen
                })
            })
            .collect();
        std::thread::sleep(std::time::Duration::from_millis(300));
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
        let total: u64 = readers.into_iter().map(|r| r.join().unwrap()).sum();
        assert!(total > 10_000, "readers barely ran ({total} loads)");
    }
}
