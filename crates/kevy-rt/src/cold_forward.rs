//! Forwarded requests on cold keys, on the io_uring reactor. A batch of
//! single-key requests from another shard that names cold keys of this
//! shard is held while their records are read on the ring, and every
//! later message from that shard queues behind it, so each source's
//! messages still run in the order it sent them (a connection's pipeline,
//! a transaction's commands). When the batch's reads are in, they are
//! staged and the batch runs; the messages behind it follow, until one
//! waits on reads of its own. A read that fails stages nothing, and its
//! request reads under the shard as before.

use std::collections::VecDeque;

use kevy_store::{ColdBytes, STAGED_MAX};

use crate::Commands;
use crate::message::{Inbound, ReqBatch};
use crate::shard::Shard;

/// Marks the id of a read for a forwarded batch, apart from the connection
/// ids of local reads; bits 32..48 carry the source shard.
pub(crate) const FWD_READ: u64 = 1 << 59;

/// One source shard's messages held behind cold reads. The front message
/// is the one whose reads are counted in `waiting`.
#[derive(Default)]
pub(crate) struct FwdQueue {
    msgs: VecDeque<Inbound>,
    /// Reads the front message still waits for.
    waiting: u32,
    #[cfg_attr(
        not(target_os = "linux"),
        allow(dead_code, reason = "only the io_uring reactor reads cold values off-thread")
    )]
    /// The front message's reads that are in.
    got: Vec<ColdBytes>,
}

impl<C: Commands> Shard<C> {
    /// `msg` from shard `src` to run now, or `None` when it was queued:
    /// behind messages from `src` still held, or on reads of its own keys.
    pub(crate) fn cold_defer(&mut self, src: usize, msg: Inbound) -> Option<Inbound> {
        if self.cold.fwd.get(src).is_some_and(|q| !q.msgs.is_empty()) {
            self.cold.fwd[src].msgs.push_back(msg);
            return None;
        }
        if let Inbound::RequestBatch { reqs, .. } = &msg
            && self.cold_scan(src, reqs)
        {
            self.cold.fwd[src].msgs.push_back(msg);
            return None;
        }
        Some(msg)
    }

    /// Queue reads for the cold keys `reqs` names, as `src`'s front
    /// message; whether any was queued. At most [`STAGED_MAX`] are read
    /// ahead, so all of them stay staged until the batch runs.
    fn cold_scan(&mut self, src: usize, reqs: &ReqBatch) -> bool {
        let mut n = 0u32;
        for (_, _, argv, _, meta) in reqs {
            if n as usize == STAGED_MAX {
                break;
            }
            // without a cold tier this is one branch in the store
            let Some(key) = meta.key_idx.and_then(|i| argv.get(usize::from(i))) else { continue };
            let Some(ticket) = self.store.cold_ticket(key) else { continue };
            if ticket.plan().is_none() || self.store.staged_for(key) {
                continue;
            }
            self.cold.next_read = self.cold.next_read.wrapping_add(1);
            let id = FWD_READ | (src as u64) << 32 | u64::from(self.cold.next_read);
            self.cold.pending.push((id, ticket));
            n += 1;
        }
        if n == 0 {
            return false;
        }
        if self.cold.fwd.len() <= src {
            self.cold.fwd.resize_with(src + 1, FwdQueue::default);
        }
        self.cold.fwd[src].waiting = n;
        true
    }
}

#[cfg(target_os = "linux")]
impl<C: Commands> Shard<C> {
    /// A forwarded batch's read `id` is in, with what it read.
    pub(crate) fn cold_fwd_done(&mut self, id: u64, read: Option<ColdBytes>) {
        let q = &mut self.cold.fwd[(id >> 32 & 0xFFFF) as usize];
        q.waiting -= 1;
        q.got.extend(read);
    }

    /// Run every source's front message whose reads are all in, then the
    /// messages behind it, until one waits on reads of its own.
    pub(crate) fn cold_run_forwarded(&mut self) {
        for src in 0..self.cold.fwd.len() {
            let q = &mut self.cold.fwd[src];
            if q.waiting > 0 || q.msgs.is_empty() {
                continue;
            }
            for read in std::mem::take(&mut q.got) {
                self.store.stage_cold(read);
            }
            while let Some(msg) = self.cold.fwd[src].msgs.pop_front() {
                self.handle_inbound::<false>(src, msg)
                    .expect("DIRECT_FLUSH=false dispatch has no fallible step");
                let Some(next) = self.cold.fwd[src].msgs.pop_front() else { break };
                let waits = matches!(&next, Inbound::RequestBatch { reqs, .. } if self.cold_scan(src, reqs));
                self.cold.fwd[src].msgs.push_front(next);
                if waits {
                    break;
                }
            }
        }
    }
}
