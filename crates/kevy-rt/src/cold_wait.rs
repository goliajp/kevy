//! Cold reads off the shard thread, on the io_uring reactor. When a
//! connection's next command names a key of this shard whose value is
//! cold, the command is left unread in the connection's input and the
//! connection is held; the record's read goes to the ring and the shard
//! serves everyone else meanwhile. When the read completes, its bytes are
//! staged in the store and the connection's input is dispatched again, so
//! the same command runs with its value in hand. No sequence number was
//! taken, so the connection's replies stay in order; if the key changed
//! while the read was out, the staged bytes no longer match its stub and
//! the command reads under the shard as it always did.
//!
//! A read whose submission or completion fails stages nothing: the
//! command then reads synchronously, as before.

use kevy_map::KevyMap;
use kevy_store::{ColdBytes, ColdTicket};

use crate::Commands;
use crate::shard::Shard;

/// The hold value of a connection waiting on a cold read: never reached
/// by `next_emit`, so only the read's completion releases it.
pub(crate) const COLD_HOLD: u64 = u64::MAX;

/// The shard's cold reads, from taking a ticket to the re-dispatch.
#[derive(Default)]
pub(crate) struct ColdWaits {
    /// Whether this shard reads cold values off-thread (its reactor has a
    /// ring to submit to).
    pub(crate) on: bool,
    /// Tickets taken, not yet submitted, by read id: a connection id, or
    /// a forwarded batch's id (see `crate::cold_forward`).
    pub(crate) pending: Vec<(u64, ColdTicket)>,
    /// Forwarded messages held behind cold reads, by source shard.
    pub(crate) fwd: Vec<crate::cold_forward::FwdQueue>,
    /// The last forwarded read's number.
    pub(crate) next_read: u32,
    #[cfg_attr(
        not(target_os = "linux"),
        allow(dead_code, reason = "only the io_uring reactor reads cold values off-thread")
    )]
    /// Submitted reads by id, each with the buffer the kernel
    /// writes into; an entry stays until its completion arrives, whether
    /// or not its connection still exists.
    inflight: KevyMap<u64, (ColdTicket, Vec<u8>)>,
    #[cfg_attr(
        not(target_os = "linux"),
        allow(dead_code, reason = "only the io_uring reactor reads cold values off-thread")
    )]
    /// Completed reads, waiting to be staged and re-dispatched.
    done: Vec<(u64, Option<ColdBytes>)>,
    #[cfg_attr(
        not(target_os = "linux"),
        allow(dead_code, reason = "only the io_uring reactor reads cold values off-thread")
    )]
    /// A connection whose read failed: its next command reads under the
    /// shard instead of waiting again.
    bypass: Option<u64>,
}

impl ColdWaits {
    #[cfg_attr(
        not(target_os = "linux"),
        allow(dead_code, reason = "only the io_uring reactor reads cold values off-thread")
    )]
    pub(crate) fn has_done(&self) -> bool {
        !self.done.is_empty()
    }

    #[cfg_attr(
        not(target_os = "linux"),
        allow(dead_code, reason = "only the io_uring reactor reads cold values off-thread")
    )]
    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }
}

impl<C: Commands> Shard<C> {
    /// Whether `conn_id`'s next command, keyed by `key`, waits for its
    /// value to be read from disk; when it does, the connection is held
    /// and the read queued.
    pub(crate) fn cold_wait(&mut self, conn_id: u64, key: &[u8]) -> bool {
        if self.cold.bypass == Some(conn_id) {
            self.cold.bypass = None;
            return false;
        }
        // without a cold tier this is one branch in the store
        let Some(ticket) = self.store.cold_ticket(key) else { return false };
        if ticket.plan().is_none() || self.store.staged_for(key) || !self.key_is_local(key) {
            return false;
        }
        let Some(c) = self.conns.get_mut(&conn_id) else { return false };
        c.hold = Some(COLD_HOLD);
        if !self.held.contains(&conn_id) {
            self.held.push(conn_id);
        }
        self.cold.pending.push((conn_id, ticket));
        true
    }

    /// Whether `key` belongs to this shard's store.
    fn key_is_local(&self, key: &[u8]) -> bool {
        if self.nshards == 1 || self.cluster.is_some() {
            return true;
        }
        match &self.route_hint {
            Some(h) if h.is(key) => h.shard == self.id,
            _ => self.route_of(key).0 == self.id,
        }
    }

    #[cfg_attr(
        not(target_os = "linux"),
        allow(dead_code, reason = "only the io_uring reactor reads cold values off-thread")
    )]
    /// Release a connection whose cold read completed: stage what was
    /// read, then let its input run.
    pub(crate) fn cold_release(&mut self, conn_id: u64, read: Option<ColdBytes>) -> bool {
        let Some(c) = self.conns.get_mut(&conn_id) else { return false };
        if c.hold == Some(COLD_HOLD) {
            c.hold = None;
        }
        self.held.retain(|&id| id != conn_id);
        match read {
            Some(bytes) => self.store.stage_cold(bytes),
            // nothing staged: waiting again would never end
            None => self.cold.bypass = Some(conn_id),
        }
        true
    }

    #[cfg_attr(
        not(target_os = "linux"),
        allow(dead_code, reason = "only the io_uring reactor reads cold values off-thread")
    )]
    /// The completed reads, taken.
    pub(crate) fn cold_take_done(&mut self) -> Vec<(u64, Option<ColdBytes>)> {
        std::mem::take(&mut self.cold.done)
    }
}

#[cfg(target_os = "linux")]
impl<C: Commands> Shard<C> {
    /// Submit the queued reads to `ring`; a read the ring has no room for
    /// completes at once with nothing, and its command reads synchronously.
    #[inline]
    pub(crate) fn uring_submit_cold(&mut self, ring: &mut kevy_uring::IoUring) {
        if !self.cold.has_pending() {
            return;
        }
        for (cid, ticket) in std::mem::take(&mut self.cold.pending) {
            let plan = ticket.plan().expect("only tickets with a plan are queued");
            let mut buf = vec![0u8; plan.len];
            let user_data = crate::uring_ops::OP_COLD_READ | cid;
            // SAFETY: `buf` is `plan.len` writable bytes. It moves into
            // `inflight` below (moving the Vec does not move its heap
            // buffer) and leaves only when this read's completion is
            // reaped, so it outlives the kernel's write; `plan.fd` stays
            // open while `ticket`, kept beside it, pins the file.
            let queued = unsafe {
                ring.prep_read_at(
                    plan.fd,
                    buf.as_mut_ptr(),
                    plan.len as u32,
                    plan.offset,
                    user_data,
                )
            };
            if queued {
                self.cold.inflight.insert(cid, (ticket, buf));
            } else {
                self.cold.done.push((cid, None));
            }
        }
    }

    /// A cold read completed with `res`: the bytes verified and decoded
    /// when the whole record arrived, nothing otherwise.
    pub(crate) fn uring_on_cold_read(&mut self, cid: u64, res: i32) {
        let Some((ticket, buf)) = self.cold.inflight.remove(&cid) else { return };
        let whole = usize::try_from(res).is_ok_and(|n| n == buf.len());
        let read = if whole { ticket.finish(buf).ok() } else { None };
        self.cold.done.push((cid, read));
    }
}
