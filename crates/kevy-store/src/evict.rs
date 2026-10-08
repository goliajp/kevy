//! Maxmemory enforcement and the 8 eviction policies.
//!
//! Activated by [`Store::set_max_memory`]. Hot-path entry points (both
//! crate-internal):
//!
//! - `touch_on_access` — bump the per-entry LRU ordinal / LFU counter on
//!   reads and writes (called only when `maxmemory > 0` or tiering is on).
//! - `evict_until_under_limit` — sample-based eviction loop run after a
//!   write that pushed `used_memory` above the configured ceiling.
//!
//! All policies operate on 5 random samples per round, Redis's default
//! `maxmemory-samples`; kevy's count is fixed. Random samples avoid the O(`map.len()`) cost of
//! a "true" global LRU/LFU pick at the price of mild approximation — the
//! exact same trade-off Redis ships with.
//!
//! ```
//! use kevy_store::{EvictionPolicy, SetCondition, Store};
//! let mut s = Store::new();
//! s.set_max_memory(1_000_000, EvictionPolicy::AllKeysLru);
//! for i in 0..100u32 {
//!     s.set(&i.to_be_bytes(), vec![b'x'; 100], None, SetCondition::Always);
//! }
//! assert_eq!(s.try_evict_after_write(), 0); // under budget: nothing to do
//! s.set_max_memory(s.used_memory() / 2, EvictionPolicy::AllKeysLru);
//! assert!(s.try_evict_after_write() > 0);
//! assert!(s.used_memory() <= s.maxmemory());
//! ```

use crate::entry_weight::{clock as word_clock, set_clock};
#[cfg(not(feature = "std"))]
use crate::nostd_prelude::*;
use crate::{Entry, EvictionPolicy, Store, now_ns, remaining_ms};

/// `maxmemory-samples` Redis default. Each `evict_one` picks the worst out
/// of this many randomly-sampled keys.
const N_SAMPLES: usize = 5;
/// Bucket-visit bound for the FILTERED (demotion) sampler: the window a
/// single call may inspect, regardless of eligibility hits. See the
/// comment at the walk site — unbounded filtered sampling is O(map) on a
/// mostly-cold table. (Referenced from the tier module, which only
/// exists off-wasm with std — same gate here.)
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub(crate) const DEMOTE_VISIT_WINDOW: usize = 512;

/// Evict until `used_memory ≤ maxmemory * 19/20` (5% headroom). Without
/// headroom each subsequent write would re-enter eviction; with headroom we
/// amortise the sampling cost across many writes.
const HEADROOM_NUM: u64 = 19;
const HEADROOM_DEN: u64 = 20;

/// Hard safety cap to prevent a pathological loop from blocking the reactor
/// indefinitely (e.g. if every sampled key is somehow un-evictable). Reached
/// only on misconfiguration — under normal loads a single `evict_until_*`
/// call drops dozens-to-thousands of keys.
const MAX_EVICTIONS_PER_CALL: usize = 1_000_000;

/// Per-LFU-counter initial value (matches Redis's `LFU_INIT_VAL`). Gives
/// brand-new keys some headroom before they're considered eviction candidates.
const LFU_INIT_VAL: u8 = 5;

/// Log-scale increment denominator: `p(increment) = 1 / (baseval * factor + 1)`
/// where `baseval = counter - LFU_INIT_VAL`. Matches Redis's
/// `lfu-log-factor = 10` default.
const LFU_LOG_FACTOR: u32 = 10;

/// Maximum effective counter value (`MAX_LFU_COUNTER` in Redis is 255 too).
const LFU_COUNTER_MAX: u8 = 255;

/// Per-policy access touch on an entry's side word. Cheap when policy is
/// Random/TTL/NoEviction (single branch, no memory write); writes the LRU
/// clock or steps the LFU counter otherwise.
#[inline]
pub(crate) fn touch_on_access(word: &mut u64, policy: EvictionPolicy, clock: u32) {
    if policy.uses_lru() {
        set_clock(word, clock);
    } else if policy.uses_lfu() {
        let cur = word_clock(Some(*word));
        let counter = cur as u8;
        let next = lfu_log_incr(counter, clock);
        // preserve the LFU 16-bit decay-tick (upper bits), update only counter.
        set_clock(word, (cur & 0xFFFF_FF00) | u32::from(next));
    }
}

/// Probabilistically increment the LFU counter (saturating at 255). Returns
/// the new counter. Uses a splitmix-style hash of `clock` as the PRNG so we
/// don't drag a stateful RNG through the hot path.
#[inline]
fn lfu_log_incr(counter: u8, clock: u32) -> u8 {
    if counter == LFU_COUNTER_MAX {
        return counter;
    }
    let baseval = u32::from(counter.saturating_sub(LFU_INIT_VAL));
    let threshold = baseval.saturating_mul(LFU_LOG_FACTOR).saturating_add(1);
    if threshold == 1 || splitmix32(clock).is_multiple_of(threshold) {
        counter.saturating_add(1)
    } else {
        counter
    }
}

/// Splitmix32 — a small PRNG that turns a monotonic clock into a usably
/// random u32. Used for LFU probabilistic increment and for picking sample
/// starting positions. Not crypto-grade; we don't need it to be.
#[inline]
fn splitmix32(x: u32) -> u32 {
    let mut z = x.wrapping_add(0x9E37_79B9);
    z = (z ^ (z >> 16)).wrapping_mul(0x85EB_CA6B);
    z = (z ^ (z >> 13)).wrapping_mul(0xC2B2_AE35);
    z ^ (z >> 16)
}

/// Run the eviction loop until `used_memory ≤ maxmemory * 19/20`, or until
/// no eligible candidate remains, or until [`MAX_EVICTIONS_PER_CALL`] keys
/// have been dropped. Returns the number of keys evicted.
pub(crate) fn evict_until_under_limit(store: &mut Store) -> usize {
    if store.eviction_policy == EvictionPolicy::NoEviction {
        // Honoured at `precheck_for_write` — if we got here under NoEviction
        // we have no way to free memory; leave it as-is. The next write's
        // precheck will refuse and return OOM to the client.
        return 0;
    }
    let target = store.maxmemory.saturating_mul(HEADROOM_NUM) / HEADROOM_DEN;
    let mut evicted = 0;
    let mut consecutive_no_candidate = 0;
    while store.used_memory > target {
        if evict_one(store) {
            evicted += 1;
            consecutive_no_candidate = 0;
        } else {
            consecutive_no_candidate += 1;
            if consecutive_no_candidate >= 3 {
                break;
            }
        }
        if evicted >= MAX_EVICTIONS_PER_CALL {
            break;
        }
    }
    evicted
}

/// Sample [`N_SAMPLES`] random keys, pick the worst per policy, remove it.
/// Returns `true` if a key was evicted, `false` if no eligible candidate was
/// found (e.g. volatile-* policy on a TTL-free keyspace).
fn evict_one(store: &mut Store) -> bool {
    let policy = store.eviction_policy;
    let volatile_only = policy.is_volatile();
    let Some(victim) = sample_pick_with(
        store,
        policy,
        |e, _| !volatile_only || e.expire_at_ns.is_some(),
        usize::MAX,
    ) else {
        return false;
    };
    if store.remove_entry(&victim).is_some() {
        store.note_evicted(&victim);
        store.evictions_total += 1;
        true
    } else {
        // Map state changed between sampling and removal (race-impossible in
        // single-threaded shard, but be defensive).
        false
    }
}

/// Pick the worst key from [`N_SAMPLES`] random samples, scored per
/// `policy`, restricted to entries passing `eligible`. Cold stubs are
/// NEVER candidates: delete-evicting a 24-byte
/// stub frees ~nothing and degenerates the loop; the demotion sampler
/// must not re-spill what is already cold. Returns `None` when no
/// eligible candidate exists (empty map, volatile-* with zero
/// TTL-bearing keys, or an all-cold sample window).
pub(crate) fn sample_pick_with<F: Fn(&Entry, u64) -> bool>(
    store: &Store,
    policy: EvictionPolicy,
    eligible: F,
    visit_bound: usize,
) -> Option<Vec<u8>> {
    let cap = store.map.capacity();
    if cap == 0 || store.map.is_empty() {
        return None;
    }
    // Random start derived from the access ordinal — every call shifts so we
    // don't sample the same bucket window twice in a row.
    let start = (splitmix32(store.clock_counter as u32) as usize) % cap;
    sample_pick_at(store, policy, eligible, visit_bound, start).0
}

/// [`sample_pick_with`] from bucket `start`: the pick, and how many
/// entries the walk visited.
/// `eligible` is asked with the entry and its weight (key and value).
pub(crate) fn sample_pick_at<F: Fn(&Entry, u64) -> bool>(
    store: &Store,
    policy: EvictionPolicy,
    eligible: F,
    visit_bound: usize,
    start: usize,
) -> (Option<Vec<u8>>, usize) {
    let cap = store.map.capacity();
    if cap == 0 || store.map.is_empty() {
        return (None, 0);
    }
    let now = now_ns();
    let clock = store.clock_counter as u32;

    let mut best: Option<(Vec<u8>, i64)> = None;
    let mut taken = 0;
    // Walk the bucket ring beginning at `start`, HARD-bounded: this
    // sampler's predicate can be almost-always-false (a mostly-cold map
    // under tiering), and an unbounded filtered walk degenerates to a
    // full O(map) ring scan on EVERY demote attempt — measured at 10M
    // rows/94% cold as ~100-300ms stalls on every shard, drowning even
    // hot queries. A fixed window keeps the steady-state all-cold cost
    // at microseconds; a shifted start each call still finds scattered
    // hot candidates across successive ticks.
    let visit_cap = cap.saturating_mul(2).min(visit_bound);
    // the live entries from bucket `start` round to it again, each with
    // its slot, whose side word holds the access clock
    let ring = (start % cap..cap)
        .chain(0..cap)
        .filter_map(|i| store.map.slot(i).map(|(k, e)| (k, e, store.map.aux(i))));
    let mut visited = 0;
    for (k, e, word) in ring.take(visit_cap) {
        visited += 1;
        let weight = k.heap_bytes() as u64 + crate::entry_weight::value_weight(&e.value, word);
        if matches!(e.value, crate::value::Value::Cold(_)) || !eligible(e, weight) {
            continue;
        }
        let score = score_entry(e, word, policy, now, clock);
        if best.as_ref().is_none_or(|(_, bs)| score < *bs) {
            best = Some((k.to_vec(), score));
        }
        taken += 1;
        if taken >= N_SAMPLES {
            break;
        }
    }
    (best.map(|(k, _)| k), visited)
}

/// Per-policy "badness" score. Lower = more evictable. Returned as `i64` so
/// callers can compare directly; we never negate-overflow because none of
/// the inputs reach i64::MIN.
#[inline]
fn score_entry(e: &Entry, word: Option<u64>, policy: EvictionPolicy, now: u64, clock: u32) -> i64 {
    match policy {
        EvictionPolicy::AllKeysLru | EvictionPolicy::VolatileLru => i64::from(word_clock(word)),
        EvictionPolicy::AllKeysLfu | EvictionPolicy::VolatileLfu => {
            i64::from(word_clock(word) & 0xFF)
        }
        EvictionPolicy::AllKeysRandom | EvictionPolicy::VolatileRandom => {
            // Stamp each sampled entry with a fresh splitmix bit so the
            // "lowest score" rule picks uniformly at random.
            i64::from(splitmix32(clock ^ word_clock(word)))
        }
        EvictionPolicy::VolatileTtl => match e.expire_at_ns {
            Some(ns) => remaining_ms(ns, now) as i64,
            None => i64::MAX, // unreachable under volatile_only, but safe
        },
        EvictionPolicy::NoEviction => i64::MAX,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// volatile-ttl takes the soonest deadline first: one kept as Unix ms,
    /// past what the monotonic nanoseconds reach, comes after every other.
    #[test]
    fn a_far_deadline_is_evicted_after_a_near_one() {
        let now = now_ns();
        let v = || crate::Value::Str(crate::SmallBytes::from_slice(b"v"));
        let near = crate::deadline_at(now, core::time::Duration::from_secs(60));
        let wall = crate::stream::now_unix_ns();
        let far = crate::clock::deadline_at_unix_ms(99_999_999_999_999, now, wall);
        let score = |at: u64| {
            score_entry(&Entry::new(v(), Some(at)), None, EvictionPolicy::VolatileTtl, now, 0)
        };
        assert!(score(near) < score(far));
    }

    #[test]
    fn lfu_increment_eventually_saturates() {
        let mut c = LFU_INIT_VAL;
        // 1M synthetic accesses; counter should approach (but never exceed)
        // 255 — the saturating-add inside `lfu_log_incr` is what enforces the
        // upper bound, so we can't write a runtime assert (u8 ≤ 255 is
        // trivially true). The growth assert below is the real check.
        for clock in 0..1_000_000u32 {
            c = lfu_log_incr(c, clock);
        }
        assert!(c >= LFU_INIT_VAL + 5, "expected meaningful growth, got {c}");
    }

    #[test]
    fn lfu_increment_is_log_scaled() {
        // Counter near LFU_INIT_VAL increments often; counter near MAX rarely.
        let mut low_hits = 0u32;
        let mut high_hits = 0u32;
        for clock in 0..10_000u32 {
            if lfu_log_incr(LFU_INIT_VAL, clock) > LFU_INIT_VAL {
                low_hits += 1;
            }
            if lfu_log_incr(200, clock) > 200 {
                high_hits += 1;
            }
        }
        assert!(low_hits > 100 * high_hits, "log scaling broken: low={low_hits} high={high_hits}");
    }

    #[test]
    fn splitmix_avalanches_neighbours() {
        // Adjacent inputs should produce wildly different outputs (this is the
        // whole reason we don't just use the raw clock as a "random" value).
        let a = splitmix32(0);
        let b = splitmix32(1);
        let diff = (a ^ b).count_ones();
        assert!(diff > 10, "splitmix didn't avalanche: a={a:x} b={b:x}");
    }
}
