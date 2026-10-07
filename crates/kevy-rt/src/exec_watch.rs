//! `WATCH` / `UNWATCH` dispatch and the `EXEC` pre-execution fan-out it
//! enables. Every method here is on the same `impl Shard` as
//! [`crate::exec`].
//!
//! Design:
//! - `WATCH k1 k2 ...` groups keys by owning shard, fans out
//!   [`Op::CollectWatchVersions`], collects the returned `(key, version)`
//!   pairs into the connection's `watched` set (folded through
//!   [`Agg::WatchCollect`]), then replies `+OK`.
//! - `UNWATCH` clears the conn's watched set in place and replies `+OK`.
//! - `EXEC` with a non-empty watched set holds a slot for its header,
//!   holds the connection's later commands, fans out [`Op::CheckWatch`]
//!   grouped by shard, and folds the dirty bit through [`Agg::ExecPrep`].
//!   On dirty the header becomes `*-1\r\n` and nothing runs; on clean the
//!   header becomes `*N\r\n` and the queued commands run as an unwatched
//!   `EXEC` runs them, through `start_command`, each taking the next seq.

use crate::Commands;
use crate::message::{Agg, Inbound, Op, Part, PendingSlot, SmallReply};
use crate::reduce::drain_front;
use crate::shard::Shard;
use kevy_resp::{Argv, ArgvView, RespVersion, encode_array_len};
use std::collections::HashMap;

impl<C: Commands> Shard<C> {
    /// `WATCH key [key ...]` — group by owning shard, fan
    /// [`Op::CollectWatchVersions`] out, fold each shard's
    /// `(key, version)` reply into the conn's `watched` set + emit `+OK`.
    pub(crate) fn do_watch<A: ArgvView + ?Sized>(&mut self, conn_id: u64, seq: u64, args: &A) {
        let mut by_shard: HashMap<usize, Vec<Vec<u8>>> = HashMap::new();
        for i in 1..args.len() {
            let key = &args[i];
            by_shard.entry(self.shard_of(key)).or_default().push(key.to_vec());
        }
        let targets: Vec<(usize, Op)> =
            by_shard.into_iter().map(|(s, ks)| (s, Op::CollectWatchVersions(ks))).collect();
        let remaining = targets.len().max(1) as u32;
        if let Some(c) = self.conns.get_mut(&conn_id) {
            let proto = c.proto;
            c.pending.push_back(PendingSlot {
                remaining,
                agg: crate::message_agg::slot_agg(Agg::WatchCollect { pairs: Vec::new() }),
                done: None,
                proto,
            });
        }
        if targets.is_empty() {
            // Defensive — `Route::Watch` requires args.len() >= 2.
            self.fold(conn_id, seq, Part::WatchVersions(Vec::new()));
            return;
        }
        for (shard, op) in targets {
            if shard == self.id {
                self.exec_local(conn_id, seq, op);
            } else {
                self.send_to(shard, Inbound::Request { origin: self.id, conn: conn_id, seq, op });
            }
        }
    }

    /// `UNWATCH` — clear the conn's watched set in place and reply `+OK`.
    /// Local-only; no cross-shard work (the registry entries on owning
    /// shards stay until overwritten — see the `watch_versions` field
    /// doc in `kevy-store`).
    pub(crate) fn do_unwatch(&mut self, conn_id: u64, seq: u64) {
        if let Some(c) = self.conns.get_mut(&conn_id) {
            c.watched.clear();
            c.pending.push_back(PendingSlot {
                remaining: 1,
                agg: None,
                done: None,
                proto: c.proto,
            });
        }
        self.fold(conn_id, seq, Part::Reply(SmallReply::from_slice(b"+OK\r\n")));
    }

    /// `EXEC` with a non-empty `watched` set: hold a slot for the header,
    /// fan [`Op::CheckWatch`] grouped by shard, stash queued cmds in
    /// [`Agg::ExecPrep`]. The fold path resumes in [`Self::finalize_watch_agg`].
    pub(crate) fn exec_transaction_watched(
        &mut self,
        conn_id: u64,
        queued: Vec<Argv>,
        watched: Vec<(Vec<u8>, u64)>,
    ) {
        let by_shard = self.group_watched_pairs(watched);
        let groups = by_shard.len().max(1) as u32;
        let Some(c) = self.conns.get_mut(&conn_id) else { return };
        let header_seq = c.next_seq;
        c.next_seq += 1;
        let proto = c.proto;
        c.pending.push_back(PendingSlot {
            remaining: groups,
            agg: crate::message_agg::slot_agg(Agg::ExecPrep { dirty: false, queued, header_seq }),
            done: None,
            proto,
        });
        if by_shard.is_empty() {
            // non-empty `watched` always groups into at least one entry
            self.fold(conn_id, header_seq, Part::Int(0));
            return;
        }
        for (shard, pairs) in by_shard {
            self.send_check_watch(conn_id, header_seq, shard, pairs);
        }
        // the queued commands must take the seqs right after the header,
        // so the conn's later commands wait until the check has answered
        self.hold_if_pending(conn_id, header_seq);
    }

    /// Group `(key, version)` pairs by the key's owning shard.
    fn group_watched_pairs(
        &self,
        watched: Vec<(Vec<u8>, u64)>,
    ) -> HashMap<usize, Vec<(Vec<u8>, u64)>> {
        let mut by_shard: HashMap<usize, Vec<(Vec<u8>, u64)>> = HashMap::new();
        for (k, v) in watched {
            by_shard.entry(self.shard_of(&k)).or_default().push((k, v));
        }
        by_shard
    }

    /// Run one shard's `CheckWatch` inline (local) or ship it cross-core.
    fn send_check_watch(
        &mut self,
        conn_id: u64,
        seq: u64,
        shard: usize,
        pairs: Vec<(Vec<u8>, u64)>,
    ) {
        let op = Op::CheckWatch(pairs);
        if shard == self.id {
            self.exec_local(conn_id, seq, op);
        } else {
            self.send_to(shard, Inbound::Request { origin: self.id, conn: conn_id, seq, op });
        }
    }

    /// Called from [`Shard::fold`] when an `Agg::WatchCollect` /
    /// `Agg::ExecPrep` slot's last sub-reply has arrived. Handles the
    /// conn-state mutation + downstream dispatch that those accumulators
    /// can't express as a pure RESP materialisation.
    pub(crate) fn finalize_watch_agg(&mut self, conn_id: u64, seq: u64, agg: Agg) {
        match agg {
            Agg::WatchCollect { pairs } => self.finalize_watch_collect(conn_id, seq, pairs),
            Agg::ExecPrep { dirty, queued, header_seq } => {
                self.finalize_exec_prep(conn_id, header_seq, dirty, queued)
            }
            // Unreachable — `fold` only sends WatchCollect/ExecPrep here.
            _ => {}
        }
    }

    /// `WATCH` completion: move the collated pairs into `conn.watched`,
    /// fill the slot's `done` with `+OK`, drain.
    fn finalize_watch_collect(&mut self, conn_id: u64, seq: u64, pairs: Vec<(Vec<u8>, u64)>) {
        let Some(c) = self.conns.get_mut(&conn_id) else { return };
        c.watched.extend(pairs);
        let idx = (seq - c.next_emit) as usize;
        if let Some(slot) = c.pending.get_mut(idx) {
            slot.done = Some(SmallReply::from_slice(b"+OK\r\n"));
        }
        drain_front(c);
    }

    /// `EXEC` pre-check completion. Dirty → the header is `*-1` and
    /// nothing runs. Clean → the header is `*N`, then the queued commands
    /// run as an unwatched `EXEC` runs them.
    fn finalize_exec_prep(
        &mut self,
        conn_id: u64,
        header_seq: u64,
        dirty: bool,
        queued: Vec<Argv>,
    ) {
        let Some(c) = self.conns.get_mut(&conn_id) else { return };
        let idx = (header_seq - c.next_emit) as usize;
        let Some(h) = c.pending.get_mut(idx) else { return };
        if dirty {
            let nil: &[u8] = if h.proto == RespVersion::V3 { b"_\r\n" } else { b"*-1\r\n" };
            h.done = Some(SmallReply::from_slice(nil));
            drain_front(c);
            return;
        }
        let mut header = Vec::with_capacity(8);
        encode_array_len(&mut header, queued.len() as i64);
        h.done = Some(SmallReply::from_vec(header));
        drain_front(c);
        self.run_queued(conn_id, queued);
    }
}
