//! AOF offload: the io_uring reactor's side of
//! queued-append mode — take chunks off [`kevy_persist::Aof`]'s queue,
//! submit them as positioned `write` SQEs on the shard's own ring, and
//! keep every byte alive until its CQE. The reactor never traps into a
//! synchronous `write(2)` on the hot path, where dirty-page throttling
//! under GB/s ingest would park it for seconds.
//!
//! Policies: `everysec` / `no` replies never wait on the AOF. `always`
//! holds each write's reply bytes in `conn.output` until a
//! DATASYNC CQE proves its records durable — the reactor never blocks
//! on an fsync, and concurrent conns' writes share one fsync round
//! (group commit). The epoll/kqueue reactors do the same through their
//! writer-thread lane (`aof_writer`), whose fsync completions release
//! held replies by the same watermark.
//!
//! Ordering contract (the `queue` field's doc in kevy-persist): chunks
//! carry explicit non-overlapping offsets, so in-flight writes never
//! race each other's file position. Structural file operations
//! (rewrite begin/finish, truncate) must not run while a chunk is in
//! flight — [`Shard::uring_aof_restructure_ready`] gates them and the
//! tick retries once the ring drains (write CQEs are µs-scale).

#![expect(
    clippy::let_underscore_must_use,
    reason = "the exit drain's wait result is read back through the completions it reaps"
)]
#![cfg(target_os = "linux")]

use std::collections::VecDeque;
use std::time::Instant;

use crate::Commands;
use crate::aof_worker::RETRY_AFTER;
use crate::aof_writer::queue_settled;
use crate::shard::Shard;
use crate::uring_ops::{OP_AOF, OP_SHIFT};
use kevy_uring::IoUring;

/// One submitted-but-uncompleted append chunk. The bytes MUST outlive
/// the CQE (the SQE holds a raw pointer into them).
struct InflightChunk {
    seq: u64,
    offset: u64,
    bytes: Vec<u8>,
    /// Bytes already acknowledged by short-write CQEs; the remainder is
    /// resubmitted at `offset + written`.
    written: u32,
    /// The remainder still needs an SQE (fresh chunk, or a short write
    /// came back, or the SQ was full last attempt).
    needs_submit: bool,
    /// Meant for a log a rewrite swap replaced, whose image holds these
    /// records: dropped instead of written again if the write fails.
    stale: bool,
    /// Fully written, and kept until every chunk before it is: a chunk
    /// ahead of it that comes back short sends it again.
    done: bool,
}

impl InflightChunk {
    /// Not in the kernel: waiting to go (again), or written and waiting
    /// for the chunks ahead of it.
    fn out_of_kernel(&self) -> bool {
        self.needs_submit || self.done
    }
}

/// Per-shard offload state. Lives on [`Shard`]; all methods are no-ops
/// unless [`Self::enabled`].
pub(crate) struct AofOffload {
    pub(crate) enabled: bool,
    inflight: VecDeque<InflightChunk>,
    next_seq: u64,
    fsync_inflight: bool,
    /// A write CQE completed since the last fsync completion.
    dirty_since_sync: bool,
    last_sync: Instant,
    /// Records ever queued that are fsync-proven durable: the
    /// Always reply-gate releases a held conn once this passes the
    /// [`kevy_persist::Aof::queued_watermark`] value stamped on it.
    pub(crate) durable_watermark: u64,
    /// What the in-flight fsync will prove durable when its CQE lands.
    fsync_covers: u64,
    /// A structural operation (BGREWRITEAOF, auto-rewrite) arrived while
    /// chunks were in flight; the tick retries it after the drain.
    pub(crate) want_restructure: bool,
    /// The file refused a write: resubmit from then on.
    retry_at: Option<Instant>,
    /// A chunk came back short or refused, and later ones may have been
    /// appended after its written part: `uring_aof_rewind` puts the file
    /// back in order before anything goes out again.
    torn: bool,
}

impl Default for AofOffload {
    fn default() -> Self {
        Self {
            enabled: false,
            inflight: VecDeque::new(),
            next_seq: 1,
            fsync_inflight: false,
            dirty_since_sync: false,
            last_sync: Instant::now(),
            durable_watermark: 0,
            fsync_covers: 0,
            want_restructure: false,
            retry_at: None,
            torn: false,
        }
    }
}

impl<C: Commands> Shard<C> {
    /// Queued-append mode at reactor setup — DEFAULT ON for the
    /// io_uring reactor with an AOF (appends, fsyncs, tee, folds, swap
    /// and frees all off the reactor). Under `always` the
    /// replies are CQE-gated instead of fsync-blocking: held in
    /// `conn.output` until the ring fsync proves their records
    /// durable. `KEVY_AOF_OFFLOAD=0/off/no/false` opts back into the
    /// classic synchronous path (fsync on the reactor before reply).
    pub(crate) fn uring_aof_setup(&mut self) {
        let Some(aof) = &mut self.aof else { return };
        if matches!(std::env::var("KEVY_AOF_OFFLOAD").as_deref(), Ok("0" | "off" | "no" | "false"))
        {
            return;
        }
        aof.enable_queued_appends();
        self.aof_offload.enabled = true;
    }

    /// Per-iteration pump, replacing the synchronous `maybe_sync` when
    /// offload is on: submit queued chunks (and short-write remainders),
    /// then schedule the everysec fsync once the ring is empty of
    /// writes. When offload is off this falls back to the synchronous
    /// `maybe_sync` — byte-identical to the pre-offload reactor.
    pub(crate) fn uring_aof_tick(&mut self, ring: &mut IoUring) {
        if !self.aof_offload.enabled {
            self.aof_sync_tick();
            return;
        }
        // New queue contents become an in-flight chunk — except in a swap
        // hold, when the fd still names the log being renamed away.
        if let Some(aof) = &mut self.aof
            && !aof.swap_holding()
            && let Some((offset, bytes)) = aof.take_pending()
        {
            let seq = self.aof_offload.next_seq;
            self.aof_offload.next_seq += 1;
            self.aof_offload.inflight.push_back(InflightChunk {
                seq,
                offset,
                bytes,
                written: 0,
                needs_submit: true,
                stale: false,
                done: false,
            });
        }
        self.uring_aof_submit_pending(ring);
        self.uring_aof_maybe_fsync(ring);
    }

    /// Submit every chunk (or remainder) still waiting for an SQE. SQ
    /// full is fine — the flag stays set and the next iteration retries.
    fn uring_aof_submit_pending(&mut self, ring: &mut IoUring) {
        let Some(fd) = self.aof.as_ref().and_then(kevy_persist::Aof::queued_fd) else {
            return;
        };
        if let Some(at) = self.aof_offload.retry_at {
            // a swap that needs the kernel clear of chunks holds the retry
            if Instant::now() < at || self.aof_swap_pending() {
                return;
            }
            self.aof_offload.retry_at = None;
        }
        if self.aof_offload.torn && !self.uring_aof_rewind() {
            return;
        }
        for c in self.aof_offload.inflight.iter_mut().filter(|c| c.needs_submit) {
            let rest = &c.bytes[c.written as usize..];
            let ud = OP_AOF | c.seq;
            // SAFETY: `rest` points into `c.bytes`, which lives in
            // `inflight` until this chunk's final CQE is reaped.
            let ok = unsafe {
                ring.prep_write_at(
                    fd,
                    rest.as_ptr(),
                    rest.len() as u32,
                    c.offset + u64::from(c.written),
                    ud,
                )
            };
            if !ok {
                return; // SQ full; retry next iter (order preserved: we stop at the first miss)
            }
            c.needs_submit = false;
        }
    }

    /// One DATASYNC SQE at a time, submitted only when no write is in
    /// flight (ordering without a ring-wide drain — the fsync must not
    /// overtake a write it is meant to cover). everysec: one per
    /// elapsed window. Always: as soon as every queued record's
    /// bytes are completed into the file and any of them is not yet
    /// fsync-proven — held replies are waiting on exactly this CQE.
    fn uring_aof_maybe_fsync(&mut self, ring: &mut IoUring) {
        let o = &mut self.aof_offload;
        if o.fsync_inflight || !o.inflight.is_empty() {
            return;
        }
        let Some(aof) = &mut self.aof else { return };
        if aof.swap_holding() {
            return;
        }
        let due = match aof.fsync_policy() {
            kevy_persist::Fsync::EverySec => {
                o.dirty_since_sync && o.last_sync.elapsed().as_secs() >= 1
            }
            kevy_persist::Fsync::No => false,
            // always, and any policy this writer cannot name: prove every
            // record, the choice that never loses an acknowledged write
            _ => aof.queued_is_empty() && aof.queued_watermark() > o.durable_watermark,
        };
        if !due {
            return;
        }
        let Some(fd) = aof.queued_fd() else { return };
        if ring.prep_fsync(fd, OP_AOF) {
            o.fsync_inflight = true;
            // Under Always the due-check required queue empty + ring
            // empty, so every queued record's bytes are in the file
            // and this fsync proves them all. (everysec may submit
            // with records still queued — its covers value is never
            // consulted: stamps only exist under Always, and a policy
            // upgrade to Always syncs everything synchronously first.)
            o.fsync_covers = aof.queued_watermark();
        }
    }

    /// The fsync's CQE: whether it moved the durable watermark.
    fn uring_aof_on_fsync_cqe(&mut self, res: i32) -> bool {
        self.aof_offload.fsync_inflight = false;
        if res < 0 {
            // the watermark stays put, so held replies stay held; the
            // next try waits out the everysec window
            self.aof_offload.last_sync = Instant::now();
            self.aof_fsync_failed(&std::io::Error::from_raw_os_error(-res));
            return false;
        }
        self.aof_fsync_ok();
        self.aof_offload.dirty_since_sync = false;
        self.aof_offload.last_sync = Instant::now();
        let before = self.aof_offload.durable_watermark;
        self.aof_offload.durable_watermark =
            self.aof_offload.durable_watermark.max(self.aof_offload.fsync_covers);
        self.flush_held_responses();
        self.aof_offload.durable_watermark > before
    }

    /// CQE for an offload SQE: `user_data` low bits carry the chunk seq
    /// (0 = the fsync). Errors mirror the synchronous path's
    /// best-effort contract (`Shard::log` eprintlns and carries on).
    ///
    /// Returns whether the durable watermark moved — which the reactor
    /// counts as work. It has to: under `always` a reply's bytes wait in
    /// `conn.output` behind `UringConn::held_watermark` and are released by
    /// the NEXT arming pass, so an iteration that advances the watermark has
    /// a pending consequence and must not be the one that parks. At a single
    /// client nothing else can wake the shard — the only client is waiting
    /// for exactly that reply — so the park would run to its timeout.
    pub(crate) fn uring_aof_on_cqe(&mut self, user_data: u64, res: i32) -> bool {
        let seq = user_data & !(0xF << OP_SHIFT);
        if seq == 0 {
            return self.uring_aof_on_fsync_cqe(res);
        }
        let Some(pos) = self.aof_offload.inflight.iter().position(|c| c.seq == seq) else {
            return false; // already reaped (defensive)
        };
        let o = &mut self.aof_offload;
        let c = &mut o.inflight[pos];
        c.written += res.max(0) as u32;
        if (c.written as usize) < c.bytes.len() {
            // the remainder goes again, after the rewind, once any retry is
            // due; a chunk for a log a swap replaced just goes
            if c.stale {
                o.inflight.remove(pos);
                return false;
            }
            (c.needs_submit, o.torn) = (true, true);
            if res < 0 {
                o.retry_at = Some(Instant::now() + RETRY_AFTER);
                self.aof_write_failed(&std::io::Error::from_raw_os_error(-res));
            }
            return false;
        }
        c.done = true;
        self.uring_aof_retire();
        // An append completion does not release anything: the fsync it
        // leads to does. The reactor keeps treating this one as idle.
        false
    }

    /// A structural operation (rewrite swap, SAVE truncate) just made
    /// everything appended so far durable by other means — the worker
    /// fsyncs the image before the rename, and both run only with the
    /// queue and ring drained. Advance the reply-gate watermark so any
    /// held conns release without waiting for a redundant fsync.
    pub(crate) fn uring_aof_mark_all_durable(&mut self) {
        // records queued in a swap hold are not in the image; the next
        // fsync covers them
        if let Some(aof) = self.aof.as_ref().filter(|a| a.queued_is_empty()) {
            let w = aof.queued_watermark();
            let o = &mut self.aof_offload;
            o.durable_watermark = o.durable_watermark.max(w);
        }
        self.flush_held_responses();
    }

    /// If the dispatch bracketed by `w0` (see
    /// [`Self::always_hold_w0`]) appended queued records, mark the
    /// conn's pending output as held until the fsync CQE covers them.
    /// A conn holding replies for several batches keeps the highest
    /// watermark — release only when everything it answered is durable.
    pub(crate) fn uring_stamp_hold(
        &mut self,
        w0: Option<u64>,
        cid: u64,
        io: &mut kevy_map::KevyMap<u64, crate::uring_conn::UringConn>,
    ) {
        let Some(w0) = w0 else { return };
        let Some(aof) = self.aof.as_ref() else { return };
        let w1 = aof.queued_watermark();
        if w1 > w0
            && let Some(uc) = io.get_mut(&cid)
        {
            uc.held_watermark = Some(uc.held_watermark.map_or(w1, |h| h.max(w1)));
        }
    }

    /// No append chunk is in flight on the ring (a queued backlog is
    /// fine — the caller's owner-handle flush handles the queue; only
    /// IN-FLIGHT writes can interleave with it).
    pub(crate) fn uring_aof_appends_drained(&self) -> bool {
        self.aof_offload.inflight.is_empty()
    }

    /// May a structural file operation (rewrite begin/finish, truncate)
    /// run right now? False while any chunk is in flight — the caller
    /// sets `want_restructure` and the tick retries after the drain.
    /// During a swap hold the queue is not drained, so a write that
    /// arrives in the hold must not keep the swap from finishing.
    /// While the file refuses writes, chunks it refused may wait outside
    /// the kernel (see `epoll_aof_restructure_ready`).
    pub(crate) fn uring_aof_restructure_ready(&self) -> bool {
        let o = &self.aof_offload;
        !o.enabled
            || (o.inflight.is_empty() && self.aof.as_ref().is_none_or(queue_settled))
            || (self.aof_fault.write_failing()
                && o.inflight.iter().all(InflightChunk::out_of_kernel))
    }

    /// Drop the written chunks at the front: the file holds them in order.
    fn uring_aof_retire(&mut self) {
        let o = &mut self.aof_offload;
        let mut retired = false;
        while o.inflight.front().is_some_and(|c| c.done) {
            o.inflight.pop_front();
            retired = true;
        }
        if retired {
            o.dirty_since_sync = true;
            self.aof_write_ok();
        }
    }

    /// Once no chunk is in the kernel, cut the file back to the end of the
    /// bytes written in order and mark every later chunk to go again from
    /// its start. Whether the chunks may go out now.
    fn uring_aof_rewind(&mut self) -> bool {
        let o = &self.aof_offload;
        if !o.inflight.iter().all(InflightChunk::out_of_kernel) {
            return false;
        }
        let Some(first) = o.inflight.front() else {
            self.aof_offload.torn = false;
            return true;
        };
        let end = first.offset + u64::from(first.written);
        if o.inflight.iter().skip(1).any(|c| c.written > 0) {
            let Some(aof) = &mut self.aof else { return false };
            if let Err(e) = aof.cut_queued_tail(end) {
                self.aof_write_failed(&e);
                return false;
            }
            for c in self.aof_offload.inflight.iter_mut().skip(1) {
                (c.written, c.done, c.needs_submit) = (0, false, true);
            }
        }
        self.aof_offload.torn = false;
        true
    }

    fn uring_aof_requeue_inflight(&mut self) {
        if self.aof_offload.torn {
            // a tail that cannot be cut stays as it is; the bytes still go
            // back in order
            self.uring_aof_rewind();
        }
        let mut rest = Vec::new();
        for c in self.aof_offload.inflight.drain(..).filter(|c| !c.stale) {
            rest.extend_from_slice(&c.bytes[c.written as usize..]);
        }
        if !rest.is_empty()
            && let Some(aof) = &mut self.aof
        {
            aof.requeue_front(rest);
        }
    }

    /// A rewrite swap replaced the log: chunks still owed to the old one
    /// are in the new one's image. Those not in the kernel go now; those
    /// in it complete as they will, and are not written again.
    pub(crate) fn uring_aof_on_swap(&mut self) {
        let o = &mut self.aof_offload;
        o.inflight.retain(|c| !c.needs_submit);
        o.inflight.iter_mut().for_each(|c| c.stale = true);
        (o.retry_at, o.torn) = (None, false);
    }

    /// Tick wrapper for the persistence trio under offload: structural
    /// work (applying a finished rewrite, starting a new one) only runs
    /// with the ring drained of append chunks; a deferred explicit
    /// BGREWRITEAOF fires here too.
    pub(crate) fn uring_tick_persist(&mut self) {
        // The tee overrun check is a safety valve and must run even
        // while the ring is busy: the structural gate below stays
        // closed for exactly as long as saturating ingest keeps the
        // queue non-empty — which is exactly when the tee grows
        // unchecked. The check itself does
        // no structural file ops: the abort is memory-only and the
        // unlinks ship to the worker.
        self.check_tee_overrun();
        if self.uring_aof_restructure_ready() {
            if self.aof_offload.want_restructure {
                self.aof_offload.want_restructure = false;
                self.start_bg_rewrite();
            }
            self.tick_persist();
        }
        // else: chunks in flight — CQEs land µs later; the next tick
        // (≤100 ms) retries. Stats/gauges skip one beat, nothing more.
    }

    /// Reactor-exit drain: block until no chunk is in the kernel, then
    /// hand the file back to the synchronous path (a final `sync_now`
    /// runs in the shard's shutdown sequence). Chunks the file refused go
    /// back to the queue, in order, for that sequence's retries.
    pub(crate) fn uring_aof_drain_exit(&mut self, ring: &mut IoUring) {
        while !self.aof_offload.inflight.is_empty() {
            self.uring_aof_submit_pending(ring);
            if self.aof_offload.inflight.iter().all(InflightChunk::out_of_kernel) {
                if self.aof_offload.retry_at.is_some() {
                    self.uring_aof_requeue_inflight();
                    return;
                }
                continue;
            }
            let _ = ring.submit_and_wait(1);
            let mut aof_cqes: Vec<(u64, i32)> = Vec::with_capacity(8);
            ring.for_each_completion(|c| {
                if c.user_data & (0xF << OP_SHIFT) == OP_AOF {
                    aof_cqes.push((c.user_data, c.res));
                }
                // Non-AOF completions at exit (conn I/O on a stopping
                // shard) are dropped with their conns — same as the
                // pre-offload shutdown behavior.
            });
            for (ud, res) in aof_cqes {
                self.uring_aof_on_cqe(ud, res);
            }
        }
    }
}
