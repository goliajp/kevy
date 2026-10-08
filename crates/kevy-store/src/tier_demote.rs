//! Tiering demotion/promotion primitives + the eviction fork: the
//! budgeted spill loop, victim sampling (reusing the
//! eviction sampler's scoring), in-place swap primitives, and the
//! compaction trigger. Compiled with the tier backend only (std,
//! off-wasm); the disabled builds' no-op twins live in `tier.rs`.

#![cfg(all(feature = "std", not(target_arch = "wasm32")))]

use kevy_vlog::{CompactOwner, VlogRef};

use crate::value::{ColdRef, Value};
use crate::{Entry, SmallBytes, Store, StoreError, key_heap_bytes_for, tier_codec};

/// 32 records per demotion call, continuation on the shard tick.
const SPILL_BATCH: usize = 32;
/// Time one shard tick may spend demoting while over target. A tick
/// repeats batches until it is under target, dry, or this much time is
/// gone: one batch a tick (about 300 rows a second a shard) is slower than
/// a backfill grows an index, and the floor would rise past the budget.
const TICK_DEMOTE_BUDGET: std::time::Duration = std::time::Duration::from_micros(500);
/// Backoff ceiling: a dry sampler doubles its skip up to this
/// many ticks (~6.4 s at the default 10 Hz tick) — the idle cost of
/// "over target with nothing left to spill" converges to one bounded
/// sample walk every few seconds instead of one per tick.
pub(crate) const BACKOFF_CEILING_TICKS: u32 = 64;
/// Values at or below inline size never spill.
const MIN_SPILL_BYTES: u64 = 64;
/// Demote watermark headroom (same 19/20 shape as eviction).
const WATERMARK_NUM: u64 = 19;
const WATERMARK_DEN: u64 = 20;
/// Compact a sealed file once its live ratio falls below this percent.
const COMPACT_LIVE_PCT: u32 = 50;
/// Records rewritten per reactor-tick compaction step. Bounds each tick's
/// compaction cost to keep it off the query-tail path (a whole-file pass
/// stalled the reactor tens of ms); the backlog drains over ticks.
const COMPACT_STEP_RECORDS: usize = 256;

/// Is this value in the spillable CLASS (ArcBulk, a hash in any form
/// but segmented, a heap list, set, sorted set, stream or array)?
/// Threshold and Cold-skip are the sampler's job.
#[inline]
fn spillable_class(v: &Value) -> bool {
    matches!(
        v,
        Value::ArcBulk(_)
            | Value::Hash(_)
            | Value::SmallHashInline(_)
            | Value::PackedRow(_)
            | Value::List(_)
            | Value::SegList(_)
            | Value::Set(_)
            | Value::SegSet(_)
            | Value::ZSet(_)
            | Value::SegZSet(_)
            | Value::Stream(_)
            | Value::Array(_)
    )
}

/// The heaviest list, set, sorted set, stream or array that spills. Its
/// record is encoded and written on the shard thread, and read back and
/// decoded there, whole, at 1.5-2 µs per KiB of weight (sorted sets read
/// back slower still); at this weight either step fits the tick's half
/// millisecond of demotion. A heavier value stays in memory rather than
/// stall its shard for longer.
pub(crate) const COLLECTION_SPILL_MAX: u64 = 256 << 10;

/// Whether `v` is a collection over [`COLLECTION_SPILL_MAX`] by weight.
#[inline]
fn too_heavy(v: &Value, weight: u64) -> bool {
    weight > COLLECTION_SPILL_MAX
        && !matches!(
            v,
            Value::ArcBulk(_) | Value::Hash(_) | Value::SmallHashInline(_) | Value::PackedRow(_)
        )
}

impl Store {
    /// The demotion twin of [`Store::try_evict_after_write`], called
    /// beside it from the write-commit sites. No-op unless tiering is
    /// on AND `used_memory` is past the unified target (the plain
    /// watermark minus the index/view floor); then
    /// spills at most one batch (a single write never funds an
    /// unbounded spill storm — continuation rides
    /// [`Store::demote_step`] on the tick). Returns keys demoted.
    #[inline]
    pub fn try_demote_after_write(&mut self) -> usize {
        let n = self.demote_if_over(crate::evict::DEMOTE_VISIT_WINDOW);
        if n > 0
            && let Some(t) = self.tier.as_mut()
        {
            // Progress on the write path means candidates exist again —
            // wake the tick sampler out of its backoff.
            t.tick_wait = 0;
            t.tick_skip = 0;
        }
        n
    }

    /// Tick continuation of [`Store::try_demote_after_write`]: batch after
    /// batch while over the watermark, for at most half a millisecond a tick —
    /// with backoff. A tick whose batch moves nothing while over
    /// target (every spillable value already cold, or the floor alone
    /// exceeds the budget so `effective_target == 0`) doubles the
    /// tick's skip up to a fixed ceiling; any demotion — here
    /// or on the write path — resets it. During a backoff window this
    /// is one decrement: the sampler does not run, so an over-target
    /// store with nothing left to spill does not re-walk the sample
    /// window every tick.
    ///
    /// # Panics
    ///
    /// Never panics: tiering is checked on entry, and nothing in the step
    /// turns it off.
    #[inline]
    pub fn demote_step(&mut self) -> usize {
        let Some(t) = self.tier.as_mut() else { return 0 };
        if t.tick_wait > 0 {
            t.tick_wait -= 1;
            return 0;
        }
        let over = self.used_memory > effective_target(self.tier.as_ref().expect("probed above"));
        let started = std::time::Instant::now();
        let mut n = 0;
        loop {
            let k = self.demote_if_over(crate::evict::DEMOTE_VISIT_WINDOW);
            n += k;
            if k == 0 || started.elapsed() >= TICK_DEMOTE_BUDGET {
                break;
            }
        }
        let t = self.tier.as_mut().expect("still enabled");
        if n == 0 && over {
            t.tick_skip = (t.tick_skip * 2).clamp(1, BACKOFF_CEILING_TICKS);
            t.tick_wait = t.tick_skip;
        } else if n > 0 {
            t.tick_skip = 0;
        }
        n
    }

    /// Bulk-load drain: demote batch after batch until the
    /// store is back under the watermark or candidates run dry. Replay /
    /// snapshot-load / reshard call this every K applied frames — those
    /// paths are single-threaded, so draining more than one write-path
    /// batch per check is safe (there is no reactor to stall). The
    /// sampler runs UNBOUNDED here: a fixed visit window keeps a stale
    /// start position between calls (the access clock does not advance
    /// mid-drain), so a window that has gone all-cold would end the
    /// drain while still over the watermark — ending under the
    /// watermark is this path's hard contract. Returns total keys
    /// demoted.
    pub fn demote_to_watermark(&mut self) -> usize {
        let mut total = 0usize;
        loop {
            let n = self.demote_if_over(usize::MAX);
            if n == 0 {
                break;
            }
            total += n;
        }
        // Drain compaction fully: this path is single-threaded (no reactor
        // to stall), and leaving a backlog would inflate vlog space
        // amplification during a bulk ingest.
        while self.tier_compact_step(usize::MAX) > 0 {}
        total
    }

    /// Shared over-target gate for the two entry points above.
    #[inline]
    fn demote_if_over(&mut self, visit_bound: usize) -> usize {
        match &self.tier {
            None => 0,
            Some(t) if self.used_memory <= effective_target(t) => 0,
            Some(_) => self.demote_batch(visit_bound),
        }
    }

    /// One budgeted demotion batch: sample → demote, ≤ [`SPILL_BATCH`]
    /// records, stop at the unified target or when sampling runs dry.
    /// Ends with the compaction trigger.
    fn demote_batch(&mut self, visit_bound: usize) -> usize {
        let policy = self.tier.as_ref().expect("gated by caller").policy;
        let mut demoted = 0usize;
        let mut misses = 0u32;
        loop {
            let target = effective_target(self.tier.as_ref().expect("gated by caller"));
            if self.used_memory <= target || demoted >= SPILL_BATCH {
                break;
            }
            let t = self.tier.as_ref().expect("gated by caller");
            let (cap, start) = (t.max_spill, t.hand);
            let (victim, visited) = crate::evict::sample_pick_at(
                self,
                policy,
                |e, weight| {
                    spillable_class(&e.value)
                        && weight >= MIN_SPILL_BYTES
                        && (cap == 0 || weight <= cap)
                        && !too_heavy(&e.value, weight)
                },
                visit_bound,
                start,
            );
            // past the walked window: entries visited times buckets an entry
            let per = self.map.capacity() / self.map.len().max(1);
            let hand = start.wrapping_add(visited.max(1) * per.max(1));
            self.tier.as_mut().expect("gated by caller").hand = hand;
            match victim {
                None => break,
                Some(k) if self.demote_in_place(&k) => {
                    demoted += 1;
                    misses = 0;
                }
                Some(_) => {
                    misses += 1;
                    if misses >= 3 {
                        break;
                    }
                }
            }
        }
        // Compaction is NOT run inline here: a whole-file vlog rewrite on
        // the reactor thread stalls every concurrent query for tens of ms
        // (measured 35-82ms p99 tails at 10M rows). It rides the tick in
        // bounded steps instead — see `tier_compact_tick`.
        demoted
    }

    /// The record a live entry at `slot` would spill as, when it fits the
    /// spill cap (`0`: no cap) by its weight, key included.
    fn spill_payload(&self, slot: usize, key_heap: u64, cap: u64) -> Option<(Vec<u8>, u8)> {
        let (_, e) = self.map.slot(slot)?;
        let weight = key_heap + crate::entry_weight::value_weight(&e.value, self.map.aux(slot));
        if e.is_expired(self.cached_clock, self.cached_ns)
            || (cap != 0 && weight > cap)
            || !spillable_class(&e.value)
            || too_heavy(&e.value, weight)
        {
            return None;
        }
        tier_codec::encode(&e.value)
    }

    /// Swap `key`'s live value for a [`ColdRef`] stub, appending the
    /// codec bytes to the vlog. Re-stamps the weight in the entry's side
    /// word to the stub's actual footprint, applies the `used_memory`
    /// delta, keeps the side word's access clock and the TTL, touches
    /// nothing else — zero events, zero WATCH
    /// bumps, no hfttl clear (field TTLs stay RAM-resident while cold).
    /// `false` when the key is absent/expired/non-spillable or the
    /// append failed (value stays hot).
    pub(crate) fn demote_in_place(&mut self, key: &[u8]) -> bool {
        let cap = match self.tier.as_ref() {
            Some(t) => t.max_spill,
            None => return false,
        };
        let key_heap = key_heap_bytes_for(key);
        let Some(slot) = self.map.find_slot(key) else { return false };
        let Some((payload, tag)) = self.spill_payload(slot, key_heap, cap) else {
            return false;
        };
        let Some(t) = self.tier.as_mut() else { return false };
        let Ok(vref) = t.vlog.append(key, &payload) else {
            // Disk refused the spill — keep the value hot; the caller's
            // loop counts this as a miss. Never a silent value drop.
            return false;
        };
        // the vlog append moved nothing in the table: `slot` still holds the key
        let (e, word) = self.map.entry_word_quiet(slot).expect("probed above");
        let value_w = crate::entry_weight::value_weight(&e.value, word.as_deref().copied());
        let stub = ColdRef {
            offset: vref.offset,
            file_id: vref.file_id,
            len: vref.len,
            weight: value_w.min(u64::from(u32::MAX)) as u32,
            type_tag: tag,
            touched: 0,
        };
        let old_value = core::mem::replace(&mut e.value, Value::Cold(stub));
        if let Some(word) = word {
            crate::entry_weight::stamp(word, false, 0);
        }
        crate::apply_delta(&mut self.used_memory, -(value_w as i64));
        let t = self.tier.as_mut().expect("still enabled");
        t.demotions_total += 1;
        t.cold_keys += 1;
        t.cold_bytes += u64::from(stub.weight);
        t.stub_bytes += crate::value::ENTRY_OVERHEAD + key_heap;
        self.maybe_offload_drop(old_value);
        true
    }

    /// Materialize `key`'s cold value back into the map: pread +
    /// decode, swap the stub out, re-stamp weight from the decoded
    /// value, credit the record dead. Same nothing-else contract as
    /// [`Store::demote_in_place`]. `false` when the value is not Cold;
    /// [`StoreError::ColdUnreadable`] when it cannot be read back, and the
    /// stub stays.
    pub(crate) fn promote_in_place(&mut self, key: &[u8]) -> Result<bool, StoreError> {
        let cref = match self.map.get(key).map(|e| &e.value) {
            Some(Value::Cold(c)) => *c,
            _ => return Ok(false),
        };
        // the row is installed, so a general hash its table could hold
        // takes the packed form here, built straight from the record
        let form = if self.packed_rows {
            crate::tier_codec::RowForm::Declared
        } else {
            crate::tier_codec::RowForm::AsStored
        };
        let value = self.tier_read_record_as(key, cref, form)?;
        if let Value::PackedRow(r) = &value {
            self.share_shape(r.names());
        }
        let key_heap = key_heap_bytes_for(key);
        // a cold stub weighs its key alone, so the value's whole weight is new
        let vw = value.weight();
        let is_kept = crate::entry_weight::kept(&value);
        if is_kept {
            self.keep_words();
        }
        let slot = self.map.find_slot(key).expect("probed above");
        let (e, word) = self.map.entry_word_quiet(slot).expect("probed above");
        e.value = value;
        if let Some(word) = word {
            crate::entry_weight::stamp(word, is_kept, vw);
        }
        crate::apply_delta(&mut self.used_memory, vw as i64);
        if cref.is_seg() {
            // The segment record is stranded now; the vlog's books
            // were never involved.
            self.segrow_note_dead(cref);
            return Ok(true);
        }
        let t = self.tier.as_mut().expect("cold value ⇒ tiering on");
        t.vlog.note_dead(cref.vref());
        t.renames.remove(&(cref.file_id, cref.offset));
        t.promotions_total += 1;
        t.cold_keys = t.cold_keys.saturating_sub(1);
        t.cold_bytes = t.cold_bytes.saturating_sub(u64::from(cref.weight));
        t.stub_bytes = t.stub_bytes.saturating_sub(crate::value::ENTRY_OVERHEAD + key_heap);
        Ok(true)
    }

    /// Deterministic demotion for tests: demote `key` now, ignoring the
    /// watermark and the min-spill threshold (so inline hashes demote
    /// too), so a test drives cold state per key rather than by eviction
    /// timing. Returns whether a demotion happened.
    #[doc(hidden)]
    pub fn debug_force_demote(&mut self, key: &[u8]) -> bool {
        if self.tier.is_none() {
            return false;
        }
        self.demote_in_place(key)
    }

    /// Test-only direct compaction trigger (the rename-survival test
    /// needs a deterministic pass, not a batch side effect).
    #[cfg(test)]
    pub(crate) fn tier_force_compact_for_tests(&mut self) {
        while self.tier_compact_step(usize::MAX) > 0 {}
    }

    /// One bounded compaction step: at most `budget` records of vlog
    /// rewrite, so it never blocks the reactor for a whole-file pass.
    /// Returns records processed (0 = nothing below the live threshold).
    fn tier_compact_step(&mut self, budget: usize) -> usize {
        // a recorded cold row is read before its record can be moved away
        self.resolve_cold_rows();
        let Some(t) = self.tier.as_mut() else { return 0 };
        let mut owner = StoreOwner { map: self.map.quiet_table(), renames: &mut t.renames };
        // an IO error mid-compaction leaves untouched files untouched: the
        // step made no progress, and the next tick tries again
        match t.vlog.compact_step(COMPACT_LIVE_PCT, &mut owner, budget) {
            Ok(n) => n,
            Err(_) => {
                t.compact_errors_total += 1;
                0
            }
        }
    }

    /// Reactor-tick compaction: one bounded step while a sealed file is
    /// below the live threshold. Cheap no-op (an O(files) scan) when
    /// there is nothing to compact. Returns records processed.
    pub fn tier_compact_tick(&mut self) -> usize {
        match self.tier.as_ref() {
            Some(t) if t.vlog.compaction_pending(COMPACT_LIVE_PCT) => {
                self.tier_compact_step(COMPACT_STEP_RECORDS)
            }
            _ => 0,
        }
    }
}

#[inline]
pub(crate) fn watermark(budget: u64) -> u64 {
    budget.saturating_mul(WATERMARK_NUM) / WATERMARK_DEN
}

/// The unified demote target `used_memory` is held to: `budget·19/20 −
/// reserved_bytes − overhead_bytes − growth_reserve`, saturating. The
/// index/view floor, the measured overhead and the keyspace table's coming
/// growth are not in `used_memory` (yet), so they lower the target; the cold
/// stubs live inside it
/// (their keyspace slots and key bytes are charged from the moment the
/// key is inserted), so they do not — subtracting them here as well
/// would count every cold key twice and shrink the hot set by that much.
/// Saturated to 0 = the deductions alone reach the budget
/// (`TierStats::effective_target` makes the state visible in INFO).
#[inline]
pub(crate) fn effective_target(t: &crate::tier::TierState) -> u64 {
    watermark(t.budget)
        .saturating_sub(t.reserved_bytes)
        .saturating_sub(t.overhead_bytes)
        .saturating_sub(t.growth_reserve)
}

/// [`CompactOwner`] over the store map + the rename forward-pointers.
struct StoreOwner<'a> {
    map: &'a mut kevy_map::KevyMap<SmallBytes, Entry>,
    renames: &'a mut std::collections::HashMap<(u32, u64), SmallBytes>,
}

impl StoreOwner<'_> {
    /// The key currently holding the stub for `old` — the record's own
    /// key, or the rename forward-pointer's target. `None` = dead.
    fn resolve(&self, key: &[u8], old: VlogRef) -> Option<SmallBytes> {
        if stub_matches(self.map.get(key), old) {
            return Some(SmallBytes::from_slice(key));
        }
        let fwd = self.renames.get(&(old.file_id, old.offset))?;
        stub_matches(self.map.get(fwd.as_slice()), old).then(|| fwd.clone())
    }
}

fn stub_matches(e: Option<&Entry>, old: VlogRef) -> bool {
    matches!(
        e.map(|e| &e.value),
        Some(Value::Cold(c)) if c.file_id == old.file_id && c.offset == old.offset
    )
}

impl CompactOwner for StoreOwner<'_> {
    fn is_live(&mut self, key: &[u8], old: VlogRef) -> bool {
        self.resolve(key, old).is_some()
    }

    fn moved(&mut self, key: &[u8], old: VlogRef, new: VlogRef) {
        let holder = self.resolve(key, old).expect("moved() only after is_live");
        let e = self.map.get_mut(holder.as_slice()).expect("resolved live");
        let Value::Cold(c) = &mut e.value else { unreachable!("resolved a stub") };
        c.file_id = new.file_id;
        c.offset = new.offset;
        c.len = new.len;
        self.renames.remove(&(old.file_id, old.offset));
        // The re-appended record still carries its original embedded
        // key; if the stub lives elsewhere, keep the forward pointer.
        if holder.as_slice() != key {
            self.renames.insert((new.file_id, new.offset), holder);
        }
    }
}
