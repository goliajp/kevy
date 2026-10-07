//! MULTI/EXEC — the server-side transaction face of [`Shard`]: queueing
//! inside MULTI, EXECABORT, and the EXEC dispatch loop with its AOF
//! marker bracket (the queued commands replay all-or-nothing on the
//! connection's shard; cross-shard fan-out is per-shard — see
//! docs/persistence.md).

use crate::shard::Shard;
use crate::{Commands, Route, TxnKind};
use kevy_resp::{Argv, ArgvView, encode_array_len};
use std::collections::VecDeque;

impl<C: Commands> Shard<C> {
    /// Transaction-state arms of `handle_command` (rare next to the
    /// dispatch path there); each re-probes internally / via
    /// `immediate_reply`.
    pub(crate) fn handle_txn_state<A: ArgvView + ?Sized>(
        &mut self,
        conn_id: u64,
        in_multi: bool,
        txn_kind: &TxnKind,
        args: &A,
    ) {
        match (in_multi, txn_kind) {
            (false, TxnKind::Multi) => {
                if let Some(c) = self.conns.get_mut(&conn_id) {
                    c.multi = Some(Vec::new());
                    c.multi_dirty = false;
                }
                self.immediate_reply(conn_id, b"+OK\r\n".to_vec());
            }
            (false, TxnKind::Exec) => {
                self.immediate_reply(conn_id, b"-ERR EXEC without MULTI\r\n".to_vec());
            }
            (false, TxnKind::Discard) => {
                self.immediate_reply(conn_id, b"-ERR DISCARD without MULTI\r\n".to_vec());
            }
            (true, TxnKind::Multi) => {
                self.immediate_reply(conn_id, b"-ERR MULTI calls can not be nested\r\n".to_vec());
            }
            (true, TxnKind::Discard) => {
                // DISCARD drops the queued cmds AND any `WATCH`-ed keys
                // (Redis semantics — see https://redis.io/commands/discard).
                if let Some(c) = self.conns.get_mut(&conn_id) {
                    c.multi = None;
                    c.multi_dirty = false;
                    c.watched.clear();
                }
                self.immediate_reply(conn_id, b"+OK\r\n".to_vec());
            }
            (true, TxnKind::Exec) => self.exec_transaction(conn_id),
            (true, TxnKind::Watch) => self
                .immediate_reply(conn_id, b"-ERR WATCH inside MULTI is not allowed\r\n".to_vec()),
            (true, TxnKind::Other) => self.queue_in_multi(conn_id, args),
            (_, TxnKind::Reset) => self.do_reset(conn_id),
            // (false, Other | Watch) dispatched on the early path above.
            (false, TxnKind::Other | TxnKind::Watch) => {}
        }
    }

    /// Queue one command inside an open `MULTI`. Redis validates the
    /// verb + arity at queue time: an unknown verb or too-few args is
    /// answered with the error (not `+QUEUED`) and poisons the
    /// transaction so `EXEC` returns `-EXECABORT`.
    fn queue_in_multi<A: ArgvView + ?Sized>(&mut self, conn_id: u64, args: &A) {
        let refused = self.commands.queue_error(args).or_else(|| {
            // the store's own gates (maxmemory) weigh only a command that
            // runs here; the shard a command goes to answers it at EXEC
            if self.runs_here(args) {
                self.commands.queue_refusal(&mut self.store, args)
            } else {
                None
            }
        });
        if let Some(err) = refused {
            if let Some(c) = self.conns.get_mut(&conn_id) {
                c.multi_dirty = true;
            }
            self.immediate_reply(conn_id, err);
            return;
        }
        if let Some(q) = self.conns.get_mut(&conn_id).and_then(|c| c.multi.as_mut()) {
            q.push(args.to_argv());
        }
        self.immediate_reply(conn_id, b"+QUEUED\r\n".to_vec());
    }

    fn runs_here<A: ArgvView + ?Sized>(&self, args: &A) -> bool {
        match self.commands.route(args) {
            Route::Local => true,
            Route::Single(i) => args.get(i).is_some_and(|k| self.shard_of(k) == self.id),
            _ => self.nshards == 1,
        }
    }

    /// A command failed to queue (unknown verb / bad arity): abort the
    /// whole transaction, running nothing (Redis EXECABORT). Returns
    /// whether the abort happened.
    fn exec_abort_if_dirty(&mut self, conn_id: u64) -> bool {
        let dirty = self.conns.get(&conn_id).is_some_and(|c| c.multi_dirty);
        if dirty {
            if let Some(c) = self.conns.get_mut(&conn_id) {
                c.multi = None;
                c.multi_dirty = false;
                c.watched.clear();
            }
            self.immediate_reply(
                conn_id,
                b"-EXECABORT Transaction discarded because of previous errors.\r\n".to_vec(),
            );
        }
        dirty
    }

    /// `EXEC` — emit a `*N` array header, then run the queued commands in order.
    /// The seq-ordered ring concatenates their replies into one valid array.
    /// If the conn has any `WATCH`-ed keys, delegate to the pre-check fan-out
    /// path in [`crate::exec_watch`] (aborts if any watched key is dirty).
    fn exec_transaction(&mut self, conn_id: u64) {
        if self.exec_abort_if_dirty(conn_id) {
            return;
        }
        let (queued, watched) = match self.conns.get_mut(&conn_id) {
            Some(c) => (c.multi.take().unwrap_or_default(), std::mem::take(&mut c.watched)),
            None => return,
        };
        if !watched.is_empty() {
            self.exec_transaction_watched(conn_id, queued, watched);
            return;
        }
        let mut header = Vec::new();
        encode_array_len(&mut header, queued.len() as i64);
        self.immediate_reply(conn_id, header);
        self.run_queued(conn_id, queued);
    }

    /// Run a transaction's queued commands in order, each taking the
    /// conn's next seq, so their replies follow the `*N` header.
    pub(crate) fn run_queued(&mut self, conn_id: u64, queued: Vec<Argv>) {
        self.resume_queued(conn_id, queued.into());
    }

    /// Run `rest` until it is empty or a command leaves the conn held — a
    /// multi-step cross-shard command (COPY, RENAME, LMOVE …) whose later
    /// steps must land before the next queued command reads them. Then
    /// the rest waits on the conn and [`Self::dispatch_held_input`]
    /// resumes it once that command is answered.
    pub(crate) fn resume_queued(&mut self, conn_id: u64, mut rest: VecDeque<Argv>) {
        // bracket the queued commands' local AOF appends with transaction
        // markers so replay applies them all-or-nothing; a transaction that
        // waits for a held command is bracketed in parts, since other
        // connections' writes may land in between
        let marked = rest.len() > 1;
        if marked {
            self.aof_begin_group();
        }
        while let Some(cmd) = rest.pop_front() {
            let resolved = self.commands.resolve(&cmd);
            // EXEC's queued cmds inherit the conn's proto at execution
            // time (same per-cmd capture as the live dispatch path).
            let Some(c) = self.conns.get_mut(&conn_id) else { break };
            let seq = c.next_seq;
            c.next_seq += 1;
            let proto = c.proto;
            // cluster_conn = false: queued transactions execute with full
            // cross-shard fan-out even on a cluster conn (superset
            // behaviour — the redirect already happened, or never will).
            self.start_command(conn_id, seq, proto, &cmd, resolved, false);
            if !rest.is_empty() && self.held_unanswered(conn_id) {
                if let Some(c) = self.conns.get_mut(&conn_id) {
                    c.txn_rest = Some(rest);
                }
                break;
            }
        }
        if marked {
            self.aof_end_group_logged();
        }
    }
}
