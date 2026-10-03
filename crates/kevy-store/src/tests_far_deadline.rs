//! Deadlines past what the monotonic nanoseconds reach — 2^63 ns past the
//! clock's start — are kept as Unix milliseconds and read back exactly;
//! those within it, as before.

use core::num::NonZeroU64;
use core::time::Duration;

use crate::clock::{UNIX_MS_TAG, deadline_at, deadline_at_unix_ms, deadline_unix_ms, remaining_ms};

#[test]
fn a_deadline_reads_back_exactly_on_both_sides_of_the_reach() {
    let (now, wall) = (1_000_000_000u64, 1_800_000_000_000_000_000u64);
    // the last millisecond the monotonic clock still holds
    let reach = (UNIX_MS_TAG - 1 - now + wall) / 1_000_000;
    assert!(deadline_at_unix_ms(reach, now, wall) < UNIX_MS_TAG);
    assert!(deadline_at_unix_ms(reach + 1, now, wall) >= UNIX_MS_TAG);
    for ms in [reach - 1, reach, reach + 1, 99_999_999_999_999, i64::MAX as u64] {
        let at = NonZeroU64::new(deadline_at_unix_ms(ms, now, wall)).expect("a deadline");
        assert_eq!(deadline_unix_ms(at, now, wall), ms, "{ms}");
    }
}

#[test]
fn a_relative_deadline_past_the_reach_is_kept_as_unix_ms() {
    let ttl = 9_000_000_000_000_000_000u64;
    let at = deadline_at(5, Duration::from_millis(ttl));
    assert!(at >= UNIX_MS_TAG, "kept as Unix ms");
    let expect = crate::now_unix_ms() + ttl;
    assert!((at & !UNIX_MS_TAG).abs_diff(expect) <= 5);
    let left = remaining_ms(NonZeroU64::new(at).expect("a deadline"), 5);
    assert!(left.abs_diff(ttl) <= 5, "{left}");
    // the largest duration there is keeps the latest deadline Redis allows
    assert_eq!(deadline_at(5, Duration::MAX), UNIX_MS_TAG | i64::MAX as u64);
}

#[test]
fn a_store_reports_a_far_relative_deadline() {
    let mut s = crate::Store::new();
    s.set(b"k", b"v".to_vec(), None, crate::SetCondition::Always);
    let ttl = 9_000_000_000_000_000_000u64;
    assert!(s.expire(b"k", Duration::from_millis(ttl)));
    let at = s.pexpire_time(b"k");
    let expect = (crate::now_unix_ms() + ttl) as i64;
    assert!(at.abs_diff(expect) <= 5, "{at} for {expect}");
    assert!(s.pttl(b"k").abs_diff(ttl as i64) <= 5);
    assert_eq!(s.get(b"k").unwrap().as_deref(), Some(&b"v"[..]), "never due");
}

#[test]
fn a_duration_whose_nanoseconds_pass_the_reach_is_kept_as_unix_ms() {
    // 10^19 ns fits a u64 but lies past 2^63
    let ttl = 10_000_000_000_000u64;
    let mut s = crate::Store::new();
    s.set(b"k", b"v".to_vec(), None, crate::SetCondition::Always);
    assert!(s.expire(b"k", Duration::from_millis(ttl)));
    let expect = (crate::now_unix_ms() + ttl) as i64;
    assert!(s.pexpire_time(b"k").abs_diff(expect) <= 5);
}

#[test]
fn a_view_still_counts_the_milliseconds_left() {
    let mut s = crate::Store::new();
    s.set(b"k", b"v".to_vec(), Some(Duration::from_secs(60)), crate::SetCondition::Always);
    let mut left = None;
    s.collect_snapshot().each(|_, _, ttl| left = ttl);
    // the deadline is rounded to the nearest millisecond, the moment the
    // view was taken down to one: the difference can come out one over
    assert!(left.is_some_and(|ms| (59_000..=60_001).contains(&ms)), "{left:?}");
}
