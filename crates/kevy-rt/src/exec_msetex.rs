//! `MSETEX` with its keys on more than one shard ([`crate::Route::MSetEx`]):
//! the deadline is made absolute once, here; with `NX` / `XX` every shard
//! is first asked how many of its keys exist, and only when the condition
//! holds for all of them are the pairs written, shard by shard. Between
//! the question and the writes another client may change one of the keys;
//! co-locate them with a `{hashtag}` for the atomic form.

use std::collections::HashMap;

use kevy_resp::ArgvView;
use kevy_verbs::msetex::{MsetCond, MsetTtl, parse_msetex};

use crate::Commands;
use crate::message::{Agg, KvPairs, Op, Part, SmallReply};
use crate::reduce::drain_front;
use crate::shard::Shard;

impl<C: Commands> Shard<C> {
    pub(crate) fn start_msetex<A: ArgvView + ?Sized>(
        &mut self,
        conn_id: u64,
        seq: u64,
        args: &A,
        is_quit: bool,
        cluster_conn: bool,
    ) {
        if cluster_conn {
            self.push_pending_single(conn_id, is_quit);
            let e = b"-CROSSSLOT Keys in request don't hash to the same slot\r\n";
            return self.fold(conn_id, seq, Part::Reply(SmallReply::from_slice(e)));
        }
        // a call that does not parse was routed to run where it came; were
        // one to get here, it is answered the same refusal
        let m = match parse_msetex(args) {
            Ok(m) => m,
            Err(e) => {
                self.push_pending_single(conn_id, is_quit);
                let reply = SmallReply::from_vec(format!("-{e}\r\n").into_bytes());
                return self.fold(conn_id, seq, Part::Reply(reply));
            }
        };
        let mut by_shard: HashMap<usize, KvPairs> = HashMap::new();
        for i in m.pairs.clone().step_by(2) {
            by_shard
                .entry(self.shard_of(&args[i]))
                .or_default()
                .push((args[i].to_vec(), args[i + 1].to_vec()));
        }
        let pairs: Vec<(usize, KvPairs)> = by_shard.into_iter().collect();
        if m.cond == MsetCond::Always {
            return self.msetex_write(conn_id, seq, pairs, m.ttl, is_quit);
        }
        let asks: Vec<(usize, Op)> = pairs
            .iter()
            .map(|(s, p)| (*s, Op::Exists(p.iter().map(|(k, _)| k.clone()).collect())))
            .collect();
        let keys = (m.pairs.len() / 2) as i64;
        let agg = Agg::MSetEx { pairs, ttl: m.ttl, cond: m.cond, keys, existing: 0 };
        self.push_pending_slot(conn_id, asks.len() as u32, agg, is_quit);
        for (shard, op) in asks {
            self.msetnx_send(conn_id, seq, shard, op);
        }
    }

    /// The write step: each shard sets its pairs, the reply `:1`.
    fn msetex_write(
        &mut self,
        conn_id: u64,
        seq: u64,
        pairs: Vec<(usize, KvPairs)>,
        ttl: MsetTtl,
        is_quit: bool,
    ) {
        let one = Agg::First(Some(SmallReply::from_slice(b":1\r\n")));
        self.push_pending_slot(conn_id, pairs.len() as u32, one, is_quit);
        for (shard, p) in pairs {
            self.msetnx_send(conn_id, seq, shard, Op::MSetEx(p, ttl));
        }
    }

    /// The write step on this shard: the pairs written, recorded in the
    /// frames the shared command layer gives, and announced.
    pub(crate) fn msetex_here(&mut self, pairs: &KvPairs, ttl: MsetTtl) -> Part {
        let refs: Vec<(&[u8], &[u8])> =
            pairs.iter().map(|(k, v)| (k.as_slice(), v.as_slice())).collect();
        let frames = kevy_verbs::msetex::write_msetex(&mut self.store, &refs, ttl);
        for (k, _) in pairs {
            self.note_key_mutated(k);
        }
        for f in frames {
            self.log_effect(&kevy_resp::Argv::from(f));
        }
        self.maybe_notify_msetex(pairs, ttl);
        Part::Ok
    }

    /// Every shard has answered how many of its keys exist: `:0` when the
    /// condition fails, else the writes.
    pub(crate) fn finalize_msetex(
        &mut self,
        conn_id: u64,
        seq: u64,
        agg: (Vec<(usize, KvPairs)>, MsetTtl, MsetCond, i64, i64),
    ) {
        let (pairs, ttl, cond, keys, existing) = agg;
        let Some(c) = self.conns.get_mut(&conn_id) else { return };
        let Some(slot) = c.pending.get_mut((seq - c.next_emit) as usize) else { return };
        let holds = match cond {
            MsetCond::Nx => existing == 0,
            MsetCond::Xx => existing == keys,
            _ => true,
        };
        if !holds {
            slot.done = Some(SmallReply::from_slice(b":0\r\n"));
            return drain_front(c);
        }
        slot.remaining = pairs.len() as u32;
        slot.agg = Some(Box::new(Agg::First(Some(SmallReply::from_slice(b":1\r\n")))));
        for (shard, p) in pairs {
            self.msetnx_send(conn_id, seq, shard, Op::MSetEx(p, ttl));
        }
    }
}
