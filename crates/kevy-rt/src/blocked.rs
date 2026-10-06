// The pieces consumed by the follow-up XREAD BLOCK / XREADGROUP BLOCK
// sprints (`BlockKind::XReadBlock`, `BlockKind::XReadGroupBlock`,
// `BlockHint::XReadBlock`, …) are marked here; once those sprints connect
// callers the corresponding warnings re-fire automatically.
#![expect(dead_code, reason = "stream BlockKind / BlockHint variants land in v2-7d.3 / .4")]

//! Per-shard blocked-client registry, shared by `BLPOP` / `BRPOP` /
//! `XREAD BLOCK` / `XREADGROUP BLOCK`.
//!
//! Design: when a command blocks, the conn's `argv` + `proto` is stashed
//! under every key it watches. A subsequent write to any of those keys wakes
//! the oldest waiter (FIFO per key, matching Redis); a periodic tick sweeps
//! waiters past their `deadline_ms` and fires a nil reply.
//!
//! The registry holds no reactor / socket state — `Shard` owns the wake +
//! reply emission paths. `BlockedClients::pop_*` returns the bookkeeping;
//! the caller decides what RESP frame to write.

use crate::Commands;
use crate::shard::Shard;
use kevy_resp::{Argv, RespVersion};
use std::collections::{HashMap, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

/// Unix wall-clock milliseconds — the time base both the dispatcher (when
/// computing a waiter's `deadline_ms = now_ms + timeout_ms`) and the reactor
/// tick (when checking `deadline_ms <= now_ms`) read. System-time jumps
/// (NTP slew, manual clock change) are accepted: a backwards jump may make
/// a waiter expire late, but BLOCK is not a wall-clock contract.
#[inline]
pub(crate) fn unix_now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Emit the RESP nil reply that a timed-out blocking command returns:
/// RESP3's null `_`, and under RESP2 the null array `*-1` for every kind —
/// the moves (`BRPOPLPUSH`, `BLMOVE`) included, whose served reply is a
/// bulk: Redis answers every blocking timeout the same way.
pub(crate) fn encode_block_timeout(out: &mut Vec<u8>, proto: RespVersion) {
    match proto {
        RespVersion::V3 => out.extend_from_slice(b"_\r\n"),
        _ => out.extend_from_slice(b"*-1\r\n"),
    }
}

/// Which blocking command a waiter is parked in. Drives both timeout-nil
/// shape and wake-retry dispatch.
///
/// ```
/// let kind = kevy_rt::BlockKind::Blpop;
/// assert_ne!(kind, kevy_rt::BlockKind::Brpop);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BlockKind {
    /// `BLPOP key [key ...] timeout` — block until one of the keys has an
    /// element, then pop from the left. On timeout the reply is a nil
    /// ARRAY, not a nil bulk; the shape is part of what this drives.
    ///
    /// ```
    /// use kevy_rt::{BlockHint, BlockKind};
    ///
    /// // `BLPOP jobs 5` parks on `jobs` for at most five seconds.
    /// let hint = BlockHint::Block { kind: BlockKind::Blpop, keys: vec![b"jobs".to_vec()], timeout_ms: 5_000 };
    /// assert!(matches!(hint, BlockHint::Block { kind: BlockKind::Blpop, .. }));
    /// ```
    Blpop,
    /// `BRPOP` — the same, popping from the right.
    ///
    /// ```
    /// use kevy_rt::{BlockHint, BlockKind};
    ///
    /// // `BRPOP a b 0`: two keys, block forever.
    /// let keys = vec![b"a".to_vec(), b"b".to_vec()];
    /// let hint = BlockHint::Block { kind: BlockKind::Brpop, keys, timeout_ms: 0 };
    /// assert!(matches!(hint, BlockHint::Block { kind: BlockKind::Brpop, ref keys, .. } if keys.len() == 2));
    /// ```
    Brpop,
    /// `BZPOPMIN key [key ...] timeout` — block until a sorted set has a
    /// member, then pop the lowest-scored one. Same arm-and-serve flow as
    /// `BLPOP`; the reply shape adds a third bulk (the score).
    ///
    /// ```
    /// use kevy_rt::{BlockHint, BlockKind};
    ///
    /// // `BZPOPMIN leaderboard 1.5` — the timeout arrives in milliseconds.
    /// let hint = BlockHint::Block { kind: BlockKind::Bzpopmin, keys: vec![b"leaderboard".to_vec()], timeout_ms: 1_500 };
    /// assert!(matches!(hint, BlockHint::Block { timeout_ms: 1_500, .. }));
    /// ```
    Bzpopmin,
    /// `BRPOPLPUSH source destination timeout` — atomic blocking
    /// right-pop from `source` + left-push to `destination`. Parks
    /// on `source` only. Reply: single bulk of the moved element on
    /// success, nil bulk on timeout. Deprecated since Redis 6.2 in
    /// favour of BLMOVE, but Bee Queue (and many older clients)
    /// still emit it.
    ///
    /// ```
    /// use kevy_rt::{BlockHint, BlockKind};
    ///
    /// // `BRPOPLPUSH src dst 0` watches only the source.
    /// let hint = BlockHint::Block { kind: BlockKind::Brpoplpush, keys: vec![b"src".to_vec()], timeout_ms: 0 };
    /// assert!(matches!(hint, BlockHint::Block { ref keys, .. } if keys == &[b"src".to_vec()]));
    /// ```
    Brpoplpush,
    /// `XREAD BLOCK` — park until an entry past the given id arrives on
    /// one of the streams. Read-only: no PEL, so a wake serves without
    /// touching group state.
    ///
    /// ```
    /// use kevy_rt::{BlockHint, BlockKind};
    ///
    /// // `XREAD BLOCK 100 STREAMS events $` parks on the STREAMS key.
    /// let hint = BlockHint::Block { kind: BlockKind::XReadBlock, keys: vec![b"events".to_vec()], timeout_ms: 100 };
    /// assert!(matches!(hint, BlockHint::Block { kind: BlockKind::XReadBlock, .. }));
    /// ```
    XReadBlock,
    /// `XREADGROUP BLOCK` — the same wait, but a wake is a WRITE: the
    /// delivery updates the group's pending list and last-delivered id on
    /// the stream's own shard, and is logged there.
    ///
    /// ```
    /// use kevy_rt::BlockKind;
    ///
    /// // Unlike XREAD, the group form's wake writes group state.
    /// let is_group_read = |k: BlockKind| k == BlockKind::XReadGroupBlock;
    /// assert!(is_group_read(BlockKind::XReadGroupBlock));
    /// assert!(!is_group_read(BlockKind::XReadBlock));
    /// ```
    XReadGroupBlock,
    /// `BZPOPMAX key [key ...] timeout` — `BZPOPMIN` from the top.
    ///
    /// ```
    /// use kevy_rt::{BlockHint, BlockKind};
    ///
    /// let hint = BlockHint::Block { kind: BlockKind::Bzpopmax, keys: vec![b"top".to_vec()], timeout_ms: 0 };
    /// assert!(matches!(hint, BlockHint::Block { kind: BlockKind::Bzpopmax, .. }));
    /// ```
    Bzpopmax,
    /// `BZMPOP timeout numkeys key [key ...] MIN|MAX [COUNT n]` — wait
    /// for one of the sorted sets, then pop up to `n` from one end. The
    /// keys start at argument 3.
    ///
    /// ```
    /// use kevy_rt::{BlockHint, BlockKind};
    ///
    /// let keys = vec![b"a".to_vec(), b"b".to_vec()];
    /// let hint = BlockHint::Block { kind: BlockKind::Bzmpop, keys, timeout_ms: 250 };
    /// assert!(matches!(hint, BlockHint::Block { kind: BlockKind::Bzmpop, .. }));
    /// ```
    Bzmpop,
    /// `BLMPOP timeout numkeys key [key ...] LEFT|RIGHT [COUNT n]` — the
    /// list form of `BZMPOP`.
    ///
    /// ```
    /// use kevy_rt::{BlockHint, BlockKind};
    ///
    /// let hint = BlockHint::Block { kind: BlockKind::Blmpop, keys: vec![b"q".to_vec()], timeout_ms: 0 };
    /// assert!(matches!(hint, BlockHint::Block { kind: BlockKind::Blmpop, .. }));
    /// ```
    Blmpop,
    /// `BLMOVE source destination LEFT|RIGHT LEFT|RIGHT timeout` — the
    /// general `BRPOPLPUSH`: parks on `source`, then moves one element
    /// between the named ends.
    ///
    /// ```
    /// use kevy_rt::{BlockHint, BlockKind};
    ///
    /// let hint = BlockHint::Block { kind: BlockKind::Blmove, keys: vec![b"src".to_vec()], timeout_ms: 0 };
    /// assert!(matches!(hint, BlockHint::Block { ref keys, .. } if keys == &[b"src".to_vec()]));
    /// ```
    Blmove,
}

/// How a command wants to block, if at all. Returned by
/// [`Commands::resolve`] inside [`crate::ResolvedCmd`] so the verb-table
/// lookup happens once per command. `None` is the zero-cost default for
/// every non-blocking verb (≥ 99.9 % of dispatches in steady state).
///
/// `keys` is every key the conn watches (≥ 1). The dispatcher picks the
/// park strategy from them:
/// - **single key on the conn's own shard** → the in-shard fast path
///   (`BlockedClients`): register + wake without any cross-core hop.
/// - **single remote key, or any multi-key form** → the cross-shard
///   arbiter (`block_xshard`): the conn parks on its origin
///   shard and watch registrations fan out to each key's owning shard.
///
/// For `BLPOP` / `BRPOP` the keys are list keys; for `XREAD BLOCK` /
/// `XREADGROUP BLOCK` they are the STREAMS keys (in request order).
///
/// ```
/// use kevy_rt::{BlockHint, BlockKind};
///
/// let blpop = BlockHint::Block { kind: BlockKind::Blpop, keys: vec![b"q".to_vec()], timeout_ms: 0 };
/// assert_ne!(blpop, BlockHint::default());
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BlockHint {
    #[default]
    /// The command does not block — every verb but the handful above.
    ///
    /// ```
    /// use kevy_rt::{BlockHint, ResolvedCmd, Route};
    ///
    /// // What a `GET` resolves to: nothing to park on.
    /// assert_eq!(ResolvedCmd::new(Route::Single(1)).block_hint, BlockHint::None);
    /// ```
    None,
    /// The command parks until one of `keys` is served or the deadline
    /// passes.
    ///
    /// ```
    /// use kevy_rt::{BlockHint, BlockKind};
    ///
    /// let hint = BlockHint::Block { kind: BlockKind::Blpop, keys: vec![b"q".to_vec()], timeout_ms: 0 };
    /// assert_ne!(hint, BlockHint::None);
    /// ```
    Block {
        /// Which blocking verb, which decides both the timeout reply shape
        /// and how a wake is retried.
        ///
        /// ```
        /// use kevy_rt::{BlockHint, BlockKind};
        ///
        /// let hint = BlockHint::Block { kind: BlockKind::Brpop, keys: vec![b"q".to_vec()], timeout_ms: 0 };
        /// let BlockHint::Block { kind, .. } = hint else { unreachable!() };
        /// assert_eq!(kind, BlockKind::Brpop);
        /// ```
        kind: BlockKind,
        /// The keys to arm on, in the order the caller gave them — a wake
        /// serves the earliest-listed key that has data, not the first to
        /// receive it.
        ///
        /// ```
        /// use kevy_rt::{BlockHint, BlockKind};
        ///
        /// // `BLPOP high low 0`: `high` is served first when both have data.
        /// let keys = vec![b"high".to_vec(), b"low".to_vec()];
        /// let hint = BlockHint::Block { kind: BlockKind::Blpop, keys, timeout_ms: 0 };
        /// let BlockHint::Block { keys, .. } = hint else { unreachable!() };
        /// assert_eq!(keys[0], b"high");
        /// ```
        keys: Vec<Vec<u8>>,
        /// `0` = block forever (Redis convention). Anything else is the
        /// wall-clock millis the dispatcher will add to `unix_now_ms()` to
        /// derive the waiter's `deadline_ms`.
        ///
        /// ```
        /// use kevy_rt::{BlockHint, BlockKind};
        ///
        /// // `BLPOP q 0` blocks forever; `BLPOP q 2` gives up after 2000 ms.
        /// let hint = BlockHint::Block { kind: BlockKind::Blpop, keys: vec![b"q".to_vec()], timeout_ms: 2_000 };
        /// let BlockHint::Block { timeout_ms, .. } = hint else { unreachable!() };
        /// assert_eq!(timeout_ms, 2_000);
        /// ```
        timeout_ms: u64,
    },
}

pub(crate) struct BlockedClient {
    pub(crate) conn_id: u64,
    pub(crate) kind: BlockKind,
    /// Unix-ms wall clock when this waiter expires. `u64::MAX` = block forever.
    pub(crate) deadline_ms: u64,
    pub(crate) argv: Argv,
    pub(crate) proto: RespVersion,
}

/// FIFO per key; secondary index by conn for O(1) cleanup on wake / close.
#[derive(Default)]
pub(crate) struct BlockedClients {
    by_key: HashMap<Vec<u8>, VecDeque<BlockedClient>>,
    by_conn: HashMap<u64, Vec<Vec<u8>>>,
}

impl BlockedClients {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Was a write on `key` watched by any blocker? `is_empty()` short-circuit
    /// keeps the hot push/xadd path free of map lookups when nothing's parked.
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }

    /// Connections parked here right now. `by_conn` is keyed by
    /// connection, so its length is the count — a conn blocked on
    /// several keys at once appears once, which is what `blocked_clients`
    /// means.
    #[inline]
    pub(crate) fn blocked_conns(&self) -> usize {
        self.by_conn.len()
    }

    #[inline]
    pub(crate) fn is_watched(&self, key: &[u8]) -> bool {
        self.by_key.contains_key(key)
    }

    /// Register one waiter on each of `keys`. The same waiter is cloned into
    /// every key's FIFO; the wake path drops the surviving copies via
    /// `drop_for_conn` once any one fires (so a multi-key BLPOP woken by key
    /// A does not also fire on a later push to key B).
    pub(crate) fn add(
        &mut self,
        conn_id: u64,
        keys: &[Vec<u8>],
        kind: BlockKind,
        deadline_ms: u64,
        argv: Argv,
        proto: RespVersion,
    ) {
        for key in keys {
            let bc = BlockedClient { conn_id, kind, deadline_ms, argv: argv.clone(), proto };
            self.by_key.entry(key.clone()).or_default().push_back(bc);
        }
        self.by_conn.insert(conn_id, keys.to_vec());
    }

    /// Pop and return the oldest waiter on `key`. Caller must then call
    /// `drop_for_conn(waiter.conn_id)` to scrub copies on this conn's other
    /// watched keys (multi-key BLPOP), then retry `waiter.argv`.
    pub(crate) fn pop_oldest_on_key(&mut self, key: &[u8]) -> Option<BlockedClient> {
        let queue = self.by_key.get_mut(key)?;
        let waiter = queue.pop_front();
        if queue.is_empty() {
            self.by_key.remove(key);
        }
        waiter
    }

    /// Put a waiter popped from `key` back at the head of its queue, as
    /// it was: its retry found nothing to serve.
    pub(crate) fn push_back_oldest(&mut self, key: &[u8], waiter: BlockedClient) {
        self.by_key.entry(key.to_vec()).or_default().push_front(waiter);
    }

    /// Drop every waiter copy belonging to `conn_id`. Called on (a) successful
    /// wake (purge stale copies on other keys), and (b) connection close.
    pub(crate) fn drop_for_conn(&mut self, conn_id: u64) {
        let Some(keys) = self.by_conn.remove(&conn_id) else {
            return;
        };
        for key in keys {
            let Some(queue) = self.by_key.get_mut(&key) else {
                continue;
            };
            queue.retain(|w| w.conn_id != conn_id);
            if queue.is_empty() {
                self.by_key.remove(&key);
            }
        }
    }

    /// Pop one representative waiter per conn whose `deadline_ms <= now_ms`.
    /// All copies on the conn's other watched keys are removed too, so each
    /// expired conn fires exactly one timeout reply.
    pub(crate) fn pop_expired(&mut self, now_ms: u64) -> Vec<BlockedClient> {
        let conns = self.expired_conn_ids(now_ms);
        let mut out = Vec::with_capacity(conns.len());
        for conn_id in conns {
            if let Some(rep) = self.representative(conn_id) {
                out.push(rep);
            }
            self.drop_for_conn(conn_id);
        }
        out
    }

    fn expired_conn_ids(&self, now_ms: u64) -> Vec<u64> {
        let mut seen: Vec<u64> = Vec::new();
        for queue in self.by_key.values() {
            for w in queue {
                if w.deadline_ms <= now_ms && !seen.contains(&w.conn_id) {
                    seen.push(w.conn_id);
                }
            }
        }
        seen
    }

    fn representative(&self, conn_id: u64) -> Option<BlockedClient> {
        let keys = self.by_conn.get(&conn_id)?;
        let first_key = keys.first()?;
        let queue = self.by_key.get(first_key)?;
        queue.iter().find(|w| w.conn_id == conn_id).map(|w| BlockedClient {
            conn_id: w.conn_id,
            kind: w.kind,
            deadline_ms: w.deadline_ms,
            argv: w.argv.clone(),
            proto: w.proto,
        })
    }
}

/// The key a served blocking command gave data to, if it feeds one.
fn fed_key(argv: &Argv) -> Option<Vec<u8>> {
    let verb = String::from_utf8_lossy(argv.get(0)?).to_ascii_uppercase();
    let idx = kevy_resp::ops_table::spec(&verb)?.wake_idx?;
    kevy_resp::ops_table::wake_key(argv, idx).map(<[u8]>::to_vec)
}

impl<C: Commands> Shard<C> {
    /// Periodic reactor tick: fire one timeout reply per blocked waiter whose
    /// `deadline_ms <= now`. Cheap when no one is parked (`is_empty()` short-
    /// circuit). Called from both the epoll and io_uring reactor loops on the
    /// same cadence as the active-TTL reaper.
    pub(crate) fn tick_blocked_timeouts(&mut self) {
        if self.blocked.is_empty() {
            return;
        }
        let now_ms = unix_now_ms();
        for w in self.blocked.pop_expired(now_ms) {
            let Some(conn) = self.conns.get_mut(&w.conn_id) else {
                continue;
            };
            conn.blocked = false;
            encode_block_timeout(&mut conn.output, w.proto);
            // The parked command's seq was never retired: `try_inline_local`
            // returns early on the park-on-miss branch WITHOUT bumping
            // `next_emit`, precisely because the reply is deferred to here.
            // Retiring it now is what keeps `seq - next_emit` a valid index
            // into `conn.pending` for every later command. Without it the
            // conn runs one behind forever, and the first command that takes
            // the pending path (a cross-shard forward, or anything queued
            // behind another) folds its reply into a slot that does not
            // exist — the reply is dropped and the connection wedges with
            // the request dispatched and no response. The wake path
            // (`wake_blocked_on_key`) and both cross-shard paths
            // (`block_xshard::deliver_block` / the xshard timeout sweep)
            // already do this; this one was the odd sibling out.
            conn.next_emit += 1;
            self.dirty.push(w.conn_id);
        }
    }

    /// Serve the waiters on `key` oldest first (FIFO, matching Redis),
    /// each by retrying its command, for as long as a retry answers: one
    /// `LPUSH q a b c` serves three `BLPOP q` clients, one `XADD` every
    /// `XREAD BLOCK` on the stream. Called by the dispatcher after a write
    /// that may have given blocked readers data. A retry that answers
    /// nothing (the write added nothing, or the data is already taken)
    /// leaves that waiter parked as it was, deadline included, and stops.
    /// A served command that itself feeds a key (`BLMOVE src dst` pushes
    /// onto `dst`) wakes that key's waiters in turn.
    pub(crate) fn wake_blocked_on_key(&mut self, key: &[u8]) {
        let mut fed: Vec<Vec<u8>> = Vec::new();
        while !self.blocked.is_empty() {
            let Some(waiter) = self.blocked.pop_oldest_on_key(key) else {
                break;
            };
            let Some(conn) = self.conns.get_mut(&waiter.conn_id) else {
                self.blocked.drop_for_conn(waiter.conn_id);
                continue;
            };
            let before = conn.output.len();
            match waiter.proto {
                RespVersion::V2 => {
                    self.commands.dispatch_into(&mut self.store, &waiter.argv, &mut conn.output)
                }
                RespVersion::V3 => self.commands.dispatch_into_resp3(
                    &mut self.store,
                    &waiter.argv,
                    &mut conn.output,
                ),
            }
            let ran = conn.output.len() > before;
            let key_idx = crate::exec_propagate::served_key_idx(waiter.kind, waiter.argv.len());
            if !ran {
                self.record_served(&waiter.argv, key_idx, false);
                self.blocked.push_back_oldest(key, waiter);
                break;
            }
            conn.blocked = false;
            conn.next_emit += 1;
            self.dirty.push(waiter.conn_id);
            self.blocked.drop_for_conn(waiter.conn_id);
            self.record_served(&waiter.argv, key_idx, true);
            if let Some(dst) = fed_key(&waiter.argv) {
                fed.push(dst);
            }
        }
        for dst in fed {
            self.wake_key(&dst);
        }
    }
}
