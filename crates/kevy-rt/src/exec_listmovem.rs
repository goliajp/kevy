//! `LMOVEM` with its source and destination on different shards
//! ([`crate::Route::ListMoveMany`]): the elements are taken from the source,
//! pushed onto the destination, and put back on the source in their order
//! if the destination refuses them (WRONGTYPE). Each step is recorded by
//! the shard it ran on, in forms every reader of the log takes; the move's
//! events go out from its origin once the push holds, as Redis orders them.
//!
//! **Not atomic across the shards**: between the take and the push the
//! elements are in neither list. Keep both keys on one shard with a
//! `{hashtag}` for the atomic form, which runs as one command there.

use kevy_resp::ArgvView;
use kevy_store::{ListEnd, ListMoveMany};

use crate::Commands;
use crate::message::{Inbound, Op, Part, PendingSlot, SmallReply};
use crate::message_agg::Agg;
use crate::reduce::drain_front;
use crate::shard::Shard;

/// Which step a cross-shard `LMOVEM` waits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ManyStep {
    Take,
    Push,
    Restore,
}

/// A cross-shard `LMOVEM` between its steps.
pub(crate) struct ManyMove {
    pub(crate) step: ManyStep,
    /// Serving a parked `BLMOVEM`: the reply goes back through the block
    /// arbiter, and nothing to move keeps the caller parked.
    blocking: bool,
    src: Vec<u8>,
    dst: Vec<u8>,
    src_shard: usize,
    dst_shard: usize,
    from: ListEnd,
    to: ListEnd,
    how: ListMoveMany,
    /// What the take answered: the elements in the order they were taken,
    /// `None` for nothing to move, `Err` for a source that is not a list.
    pub(crate) taken: Option<Result<Option<Vec<Vec<u8>>>, ()>>,
    /// The take emptied the source, whose `del` waits for the move's end.
    pub(crate) emptied: bool,
    pub(crate) pushed: Option<bool>,
}

impl<C: Commands> Shard<C> {
    pub(crate) fn start_list_move_many<A: ArgvView + ?Sized>(
        &mut self,
        conn_id: u64,
        seq: u64,
        args: &A,
    ) {
        // routed here only when it parses; were one not to, it gets the
        // refusal the command answers
        let (from, to, how) = match kevy_verbs::lmovem::parse_lmovem(args, 5) {
            Ok(p) => p,
            Err(e) => {
                self.push_pending_single(conn_id, false);
                let reply = SmallReply::from_vec(format!("-{e}\r\n").into_bytes());
                return self.fold(conn_id, seq, Part::Reply(reply));
            }
        };
        let keys = (args[1].to_vec(), args[2].to_vec());
        self.start_list_move_many_inner(conn_id, seq, keys, (from, to), how, false);
    }

    /// Shared body; `blocking` = serving a parked `BLMOVEM`.
    pub(crate) fn start_list_move_many_inner(
        &mut self,
        conn_id: u64,
        seq: u64,
        (src, dst): (Vec<u8>, Vec<u8>),
        (from, to): (ListEnd, ListEnd),
        how: ListMoveMany,
        blocking: bool,
    ) {
        let (src_shard, dst_shard) = (self.shard_of(&src), self.shard_of(&dst));
        let take = Op::ListMoveManyTake {
            key: src.clone(),
            from_left: from == ListEnd::Left,
            count: how.count,
            exact: how.exact,
        };
        let m = ManyMove {
            step: ManyStep::Take,
            blocking,
            src,
            dst,
            src_shard,
            dst_shard,
            from,
            to,
            how,
            taken: None,
            emptied: false,
            pushed: None,
        };
        if let Some(c) = self.conns.get_mut(&conn_id) {
            let proto = c.proto;
            let agg = crate::message_agg::slot_agg(Agg::ListMoveMany(Box::new(m)));
            c.pending.push_back(PendingSlot { remaining: 1, agg, done: None, proto });
        }
        self.many_send(conn_id, seq, src_shard, take);
    }

    fn many_send(&mut self, conn_id: u64, seq: u64, shard: usize, op: Op) {
        if shard == self.id {
            self.exec_local(conn_id, seq, op);
        } else {
            self.send_to(shard, Inbound::Request { origin: self.id, conn: conn_id, seq, op });
        }
    }

    /// A step's answer has landed: the next step, or the reply.
    pub(crate) fn finalize_list_move_many(&mut self, conn_id: u64, seq: u64, m: ManyMove) {
        match m.step {
            ManyStep::Take => self.many_after_take(conn_id, seq, m),
            ManyStep::Push => self.many_after_push(conn_id, seq, m),
            ManyStep::Restore => self.many_finish(conn_id, seq, &m, wrongtype()),
        }
    }

    fn many_after_take(&mut self, conn_id: u64, seq: u64, mut m: ManyMove) {
        let taken = match m.taken.take() {
            Some(Ok(Some(t))) => t,
            Some(Err(())) => return self.many_finish(conn_id, seq, &m, wrongtype()),
            // a parked caller that lost the race keeps waiting: an empty reply
            _ if m.blocking => return self.many_finish(conn_id, seq, &m, Vec::new()),
            _ => return self.many_finish(conn_id, seq, &m, b"*-1\r\n".to_vec()),
        };
        let values = m.how.push_order(taken.clone(), m.from, m.to);
        let push =
            Op::ListMoveManyPush { key: m.dst.clone(), values, to_left: m.to == ListEnd::Left };
        let shard = m.dst_shard;
        m.taken = Some(Ok(Some(taken)));
        m.step = ManyStep::Push;
        self.many_rearm(conn_id, seq, m);
        self.many_send(conn_id, seq, shard, push);
    }

    fn many_after_push(&mut self, conn_id: u64, seq: u64, mut m: ManyMove) {
        // entered only holding the taken elements
        let taken = match m.taken.take() {
            Some(Ok(Some(t))) => t,
            _ => return self.many_finish(conn_id, seq, &m, b"*-1\r\n".to_vec()),
        };
        if m.pushed == Some(true) {
            self.notify_list_event(&m.dst, m.to == ListEnd::Left, false);
            self.notify_list_event(&m.src, m.from == ListEnd::Left, true);
            if m.emptied && self.notify_flags.contains(crate::NotificationFlags::GENERIC) {
                self.notify_keyspace_event(b"del", &m.src);
            }
            let mut landed = m.how.push_order(taken, m.from, m.to);
            if m.to == ListEnd::Left {
                landed.reverse();
            }
            let mut out = Vec::new();
            kevy_resp::encode_array_len(&mut out, landed.len() as i64);
            landed.iter().for_each(|v| kevy_resp::encode_bulk(&mut out, v));
            return self.many_finish(conn_id, seq, &m, out);
        }
        // the destination refused them: back onto the source, in their order
        let mut values = taken;
        values.reverse();
        let restore = Op::ListMoveManyRestore {
            key: m.src.clone(),
            values,
            from_left: m.from == ListEnd::Left,
        };
        let shard = m.src_shard;
        m.step = ManyStep::Restore;
        self.many_rearm(conn_id, seq, m);
        self.many_send(conn_id, seq, shard, restore);
    }

    fn many_rearm(&mut self, conn_id: u64, seq: u64, m: ManyMove) {
        if let Some(c) = self.conns.get_mut(&conn_id)
            && let Some(slot) = c.pending.get_mut(seq.wrapping_sub(c.next_emit) as usize)
        {
            slot.remaining = 1;
            slot.agg = crate::message_agg::slot_agg(Agg::ListMoveMany(Box::new(m)));
        }
    }

    /// The reply: out through the pending slot, or — serving a parked
    /// `BLMOVEM` — back to the block arbiter, the slot dropped.
    fn many_finish(&mut self, conn_id: u64, seq: u64, m: &ManyMove, bytes: Vec<u8>) {
        let Some(c) = self.conns.get_mut(&conn_id) else { return };
        if m.blocking {
            let at = seq.wrapping_sub(c.next_emit) as usize;
            if at < c.pending.len() {
                c.pending.remove(at);
            }
            return self.origin_on_serve_resp(conn_id, m.src.clone(), bytes);
        }
        if let Some(slot) = c.pending.get_mut(seq.wrapping_sub(c.next_emit) as usize) {
            slot.remaining = 0;
            let reply = SmallReply::from_vec(bytes);
            let v3 = slot.proto == kevy_resp::RespVersion::V3;
            slot.done = Some(if v3 { reply.resp3_nulls() } else { reply });
        }
        drain_front(c);
    }

    /// One step of a cross-shard `LMOVEM`, on the shard that holds its key.
    pub(crate) fn op_list_move_many(&mut self, op: Op) -> Part {
        match op {
            Op::ListMoveManyTake { key, from_left, count, exact } => {
                self.op_list_move_many_take(&key, from_left, count, exact)
            }
            Op::ListMoveManyPush { key, values, to_left } => {
                Part::ListMoveManyPushed(self.op_list_move_many_push(&key, &values, to_left))
            }
            Op::ListMoveManyRestore { key, values, from_left } => {
                self.op_list_move_many_push(&key, &values, from_left);
                Part::Ok
            }
            // routed here for the three steps alone
            _ => Part::Ok,
        }
    }

    /// `Op::ListMoveManyTake`: up to `count` elements off `key`'s end —
    /// none when `exact` asks for more than it holds — recorded as the
    /// `LPOP` / `RPOP` that took them.
    pub(crate) fn op_list_move_many_take(
        &mut self,
        key: &[u8],
        from_left: bool,
        count: usize,
        exact: bool,
    ) -> Part {
        let len = match self.store.llen(key) {
            Ok(n) => n,
            Err(_) => return Part::ListMoveManyTaken(Err(()), false),
        };
        if len == 0 || (exact && len < count) {
            return Part::ListMoveManyTaken(Ok(None), false);
        }
        let mut taken = Vec::new();
        // the type was judged just above; a refusal here is answered as one
        if self
            .store
            .list_pop_each(
                key,
                count,
                if from_left { kevy_store::ListEnd::Left } else { kevy_store::ListEnd::Right },
                |e| taken.push(e.into_owned()),
            )
            .is_err()
        {
            return Part::ListMoveManyTaken(Err(()), false);
        }
        self.note_key_mutated(key);
        if self.aof.is_some() || self.replicate.is_some() {
            let n = taken.len().to_string();
            let pop: &[u8] = if from_left { b"LPOP" } else { b"RPOP" };
            self.log_effect(&kevy_resp::Argv::from(vec![
                pop.to_vec(),
                key.to_vec(),
                n.into_bytes(),
            ]));
        }
        let emptied = self.hold_emptied(key);
        Part::ListMoveManyTaken(Ok(Some(taken)), emptied)
    }

    /// `Op::ListMoveManyPush` / `Op::ListMoveManyRestore`: `values` pushed
    /// onto `key`'s end one by one, recorded as the push that did it.
    /// `false` when `key` holds something that is not a list.
    pub(crate) fn op_list_move_many_push(
        &mut self,
        key: &[u8],
        values: &[Vec<u8>],
        left: bool,
    ) -> bool {
        let refs: Vec<&[u8]> = values.iter().map(Vec::as_slice).collect();
        let pushed = if left { self.store.lpush(key, &refs) } else { self.store.rpush(key, &refs) };
        if pushed.is_err() {
            return false;
        }
        self.note_key_mutated(key);
        self.wake_after_op(key);
        if self.aof.is_some() || self.replicate.is_some() {
            let verb: &[u8] = if left { b"LPUSH" } else { b"RPUSH" };
            let mut frame = vec![verb.to_vec(), key.to_vec()];
            frame.extend(values.iter().cloned());
            self.log_effect(&kevy_resp::Argv::from(frame));
        }
        true
    }
}

fn wrongtype() -> Vec<u8> {
    b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n".to_vec()
}
