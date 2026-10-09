//! Shard-lock + AOF-commit glue, re-exported from `store.rs`.

use crate::KevyResult;
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

#[cfg(feature = "persist")]
use kevy_persist::Aof;
use kevy_store::StoreError;

use crate::store::Inner;

/// Write-lock an `Inner`, recovering from poison (short critical sections; a
/// panic in one doesn't corrupt the keyspace).
pub(crate) fn lock_write(shard: &RwLock<Inner>) -> RwLockWriteGuard<'_, Inner> {
    shard.write().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Read-lock an `Inner`, recovering from poison.
/// Read `ticket`'s record with `shard` unlocked, then lock it again and
/// stage the bytes for the command. A failed read stages nothing: the
/// command reads under the lock, and reports, as it did before.
#[cfg(all(feature = "tier", not(target_arch = "wasm32")))]
#[cold]
#[inline(never)]
pub(crate) fn read_unlocked<'a>(
    shard: &'a RwLock<Inner>,
    g: RwLockWriteGuard<'a, Inner>,
    ticket: kevy_store::ColdTicket,
) -> RwLockWriteGuard<'a, Inner> {
    drop(g);
    let read = ticket.read();
    let mut g = lock_write(shard);
    if let Ok(bytes) = read {
        g.store.stage_cold(bytes);
    }
    g
}

pub(crate) fn lock_read(shard: &RwLock<Inner>) -> RwLockReadGuard<'_, Inner> {
    shard.read().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The caller's argument slices as an argv, so the log encodes from them
/// without an owned copy.
#[cfg(feature = "persist")]
struct Parts<'a, 'b>(&'a [&'b [u8]]);

#[cfg(feature = "persist")]
impl core::ops::Index<usize> for Parts<'_, '_> {
    type Output = [u8];
    fn index(&self, i: usize) -> &[u8] {
        self.0[i]
    }
}

#[cfg(feature = "persist")]
impl kevy_resp::ArgvView for Parts<'_, '_> {
    fn len(&self) -> usize {
        self.0.len()
    }
    fn get(&self, i: usize) -> Option<&[u8]> {
        self.0.get(i).copied()
    }
}

#[cfg(feature = "persist")]
fn log_argv(aof: &mut Option<Aof>, parts: &[&[u8]]) -> KevyResult<()> {
    if let Some(aof) = aof {
        if DEFER_FSYNC.get() {
            // the window closes before the shard lock is released, so a
            // writer that takes the lock next still fsyncs its own append
            aof.begin_fsync_window();
            let r = aof.append(&Parts(parts));
            aof.close_fsync_window();
            r?;
        } else {
            aof.append(&Parts(parts))?;
        }
    }
    Ok(())
}

#[cfg(feature = "persist")]
std::thread_local! {
    static DEFER_FSYNC: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// While alive, this thread's writes under `appendfsync always` leave
/// their fsync to whoever ends the scope, which then calls
/// `Store::sync_deferred_aof`.
#[cfg(feature = "persist")]
pub(crate) struct DeferFsync(bool);

#[cfg(feature = "persist")]
impl DeferFsync {
    pub(crate) fn enter() -> Self {
        Self(DEFER_FSYNC.replace(true))
    }
}

#[cfg(feature = "persist")]
impl Drop for DeferFsync {
    fn drop(&mut self) {
        DEFER_FSYNC.set(self.0);
    }
}

/// Whether a write on this shard is recorded anywhere a frame of it
/// would reach: the AOF, the embed-as-writer replication source, the
/// change feed, or a recorded dispatch's caller.
pub(crate) fn records_writes(inner: &Inner) -> bool {
    #[cfg(feature = "persist")]
    if inner.aof.is_some() {
        return true;
    }
    #[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
    if inner.writer_source.is_some() || inner.feed.is_some() {
        return true;
    }
    #[cfg(feature = "host-log")]
    if crate::host_log::active() {
        return true;
    }
    let _ = inner;
    false
}

/// Complete a write on one shard: AOF-log the canonical RESP command,
/// publish to the embed-as-writer replication source (if configured),
/// then run that shard's post-write eviction sweep.
#[cfg_attr(
    not(any(feature = "persist", feature = "replicate", feature = "index")),
    allow(unused_variables) // `parts` feeds the AOF / feed / index hooks
)]
pub(crate) fn commit_write(inner: &mut Inner, parts: &[&[u8]]) -> KevyResult<()> {
    #[cfg(feature = "persist")]
    if inner.aof.is_some()
        && let Some(f) = clock_due(&inner.store, &mut inner.clock_marks[0], parts)
    {
        log_argv(&mut inner.aof, &f.iter().map(Vec::as_slice).collect::<Vec<_>>())?;
    }
    #[cfg(feature = "persist")]
    log_argv(&mut inner.aof, parts)?;
    #[cfg(feature = "host-log")]
    crate::host_log::push(parts);
    #[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
    if inner.writer_source.is_some() || inner.feed.is_some() {
        let clock = clock_due(&inner.store, &mut inner.clock_marks[1], parts);
        let clock: Option<Vec<&[u8]>> =
            clock.as_ref().map(|f| f.iter().map(Vec::as_slice).collect());
        for frame in clock.iter().map(Vec::as_slice).chain([parts]) {
            if let Some(src) = &inner.writer_source {
                crate::replica_source::push_into(src, frame);
            }
            if let Some(feed) = &inner.feed {
                crate::store::Store::feed_push(feed, frame);
            }
        }
    }
    if let Some(b) = &inner.blocker {
        b.wake_all();
    }
    #[cfg(feature = "index")]
    if let Some(reg) = inner.idx_reg.clone() {
        let inner = &mut *inner;
        crate::ops_index::on_commit(&reg, &mut inner.idx_segs, &mut inner.store, parts);
    }
    #[cfg(feature = "index")]
    if let Some(vreg) = inner.view_reg.clone() {
        let inner = &mut *inner;
        crate::ops_view::on_commit(&vreg, &mut inner.view_segs, &mut inner.idx_segs, parts);
    }
    inner.store.try_evict_after_write();
    // The demotion twin (tiering): one budgeted spill batch when past
    // the watermark; a cheap not-taken branch when tiering is off.
    inner.store.try_demote_after_write();
    Ok(())
}

/// Record the absolute deadline `key` has now (`PEXPIREAT`), so a
/// relative TTL set a moment ago replays to the same instant. Nothing is
/// recorded when the key has no deadline.
pub(crate) fn commit_deadline(inner: &mut Inner, key: &[u8]) -> KevyResult<()> {
    let Some(f) = kevy_verbs::aof::deadline_frame(&inner.store, key) else {
        return Ok(());
    };
    let parts: Vec<&[u8]> = (0..f.len()).map(|i| &f[i]).collect();
    commit_write(inner, &parts)
}

pub(crate) fn store_err(e: StoreError) -> kevy_store::KevyError {
    kevy_store::KevyError::Store(e)
}

/// The clock record due on a stream ahead of `parts`, given the second and
/// prefix epoch its last one carried (`mark`, updated): `XINTERNAL.CLOCK
/// ms`, with the prefixes too when the stream has not had these. None
/// without stamps, or when `parts` is itself a clock record.
#[cfg(any(feature = "persist", all(feature = "replicate", not(target_arch = "wasm32"))))]
#[inline]
pub(crate) fn clock_due(
    store: &kevy_store::Store,
    mark: &mut (u32, u32),
    parts: &[&[u8]],
) -> Option<Vec<Vec<u8>>> {
    // every logged write asks; without stamps the answer is here
    let secs = store.stamp_clock()?;
    clock_due_stamped(store, mark, parts, secs)
}

#[cfg(any(feature = "persist", all(feature = "replicate", not(target_arch = "wasm32"))))]
#[cold]
#[inline(never)]
fn clock_due_stamped(
    store: &kevy_store::Store,
    mark: &mut (u32, u32),
    parts: &[&[u8]],
    secs: u32,
) -> Option<Vec<Vec<u8>>> {
    let (prefixes, epoch) = store.stamped_prefixes()?;
    if (secs, epoch) == *mark {
        return None;
    }
    let carry = epoch != mark.1;
    *mark = (secs, epoch);
    let clock = kevy_resp::ops_table::CLOCK.as_bytes();
    if parts.first().is_some_and(|v| *v == clock) {
        return None;
    }
    let mut frame = vec![clock.to_vec(), (u64::from(secs) * 1000).to_string().into_bytes()];
    if carry {
        frame.push(b"PREFIXES".to_vec());
        frame.extend(prefixes.iter().cloned());
    }
    Some(frame)
}
