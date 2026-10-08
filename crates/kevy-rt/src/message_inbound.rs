//! The messages one shard sends another.

use crate::BlockKind;
use kevy_resp::{Argv, RespVersion};

use crate::message::{Op, Part, PubMsg, ReqBatch, RespBatch};

/// Inter-core message (each core has one inbound queue carrying both).
pub(crate) enum Inbound {
    Request {
        origin: usize,
        conn: u64,
        seq: u64,
        op: Op,
    },
    Response {
        conn: u64,
        seq: u64,
        part: Part,
    },
    /// Batched single-key dispatches to this (owning) shard; replied as one
    /// `ResponseBatch`. The hot -c50 path: amortizes the cross-core ring/fold
    /// overhead that drags 16 shards below 1 (single-shard is 2.1M GET).
    /// `spare` is an empty envelope for the replies (see [`crate::batch_lane::BatchLane`]).
    RequestBatch {
        origin: usize,
        reqs: ReqBatch,
        spare: RespBatch,
    },
    /// Batched replies for a `RequestBatch`, folded by seq on the origin;
    /// `spare` is the request envelope, emptied, going home.
    ResponseBatch {
        resps: RespBatch,
        spare: ReqBatch,
    },
    /// A batch of pub/sub messages `(channel, payload)` to deliver to this
    /// shard's subscribers — fire-and-forget (no reply; the publisher already
    /// replied with the receiver count from the registry). Batched per drain so
    /// a flood of PUBLISHes costs one cross-core send per target shard, not one
    /// per message. `Arc` so the same payload fanned to many shards is shared,
    /// not cloned per target.
    DeliverPublish(Vec<PubMsg>),
    /// A shared-port connection the accepting shard passed here, its turn
    /// being this shard's (see [`crate::accept_balance`]).
    Adopt {
        sock: kevy_sys::Socket,
        unix: bool,
    },

    // ── Cross-shard BLOCK arbiter (see [`crate::block_xshard`]) ──
    // A conn parks on its origin shard; watch registrations fan out to the
    // shards owning each watched key. The origin is the single arbiter that
    // decides which ready key serves the conn, so no target ever pops
    // speculatively (which would lose data when two keys go ready at once).
    /// origin → target: "watch `key` for `(origin, conn)`; if a replay of
    /// `serve_argv` would yield data now, send back [`Inbound::BlockReady`]".
    /// Re-sent verbatim to re-arm after a raced-empty serve (idempotent —
    /// the target dedups by `(origin, conn, key)`).
    BlockArm {
        origin: usize,
        conn: u64,
        key: Vec<u8>,
        kind: BlockKind,
        serve_argv: Argv,
        /// The origin conn's RESP version, so the target shapes the served
        /// reply (V2 array / V3 map) correctly without a round-trip.
        proto: RespVersion,
    },
    /// target → origin: a watched `key` may now satisfy `conn`. The origin
    /// arbitrates (ignores if `conn` already served / serving).
    BlockReady {
        conn: u64,
        key: Vec<u8>,
    },
    /// origin → target: "serve `key` for `(origin, conn)` now" — the target
    /// replays the armed `serve_argv` (popping / consuming) and returns the
    /// reply via [`Inbound::BlockServeResp`].
    BlockServeReq {
        origin: usize,
        conn: u64,
        key: Vec<u8>,
    },
    /// target → origin: the serve result. Empty `reply` = raced (another
    /// client drained the key between ready and serve) → the origin re-arms.
    BlockServeResp {
        conn: u64,
        key: Vec<u8>,
        reply: Vec<u8>,
    },
    /// origin → target: the serve landed on a live client — release the
    /// undo the target is holding for `(origin, conn)`.
    BlockServeAck {
        origin: usize,
        conn: u64,
    },
    /// A command layer's hook message for this shard
    /// ([`crate::Commands::apply_ext`]); a nonzero `token` is acknowledged
    /// with [`Inbound::ExtAck`] once applied.
    ExtDelta {
        from: usize,
        token: u64,
        payload: Vec<u8>,
    },
    /// A shard applied an [`Inbound::ExtDelta`] this shard waits on.
    ExtAck {
        token: u64,
    },
    /// origin → src's shard: a cross-shard RENAME's put committed on the
    /// destination, so the source may now record its half (the delete).
    /// Sent only after the put succeeded — see
    /// `Shard::log_rename_source_committed` for why not before.
    RenameCommitted {
        src: Vec<u8>,
    },
    /// origin → target: the serve could NOT be delivered (the client
    /// disconnected while it was in flight) — apply the held undo, so
    /// the popped element goes back instead of vanishing.
    BlockServeAbort {
        origin: usize,
        conn: u64,
    },
    /// origin → target: drop every waiter for `(origin, conn)` — sent on
    /// successful serve, timeout, or disconnect.
    BlockCancel {
        origin: usize,
        conn: u64,
    },

    // ── Replication waiters (see [`crate::exec_replwait`]) ──
    // WAIT / REPL.WAIT arm-and-defer messages ride their own Inbound
    // lane rather than `Op`/`Response`: the reply may come seconds
    // later (ACK arrival / apply progress / deadline), and it must NOT
    // participate in `xshard_inflight` accounting — a parked waiter
    // would otherwise pin the origin core in the busy-poll rung for
    // the whole wait.
    /// origin → target: `WAIT` — answer with the number of
    /// replicas that acked this shard's `master_repl_offset` (frozen
    /// at arm receipt), as soon as that count reaches `need` or
    /// `deadline_ms` passes. Reply: [`Inbound::ReplDone`].
    ReplWaitArm {
        origin: usize,
        conn: u64,
        seq: u64,
        need: u32,
        deadline_ms: u64,
    },
    /// origin → target: `REPL.WAIT` — answer 1 once this
    /// shard's replication-apply position reaches `min_offset`, or 0
    /// when `deadline_ms` passes. Reply: [`Inbound::ReplDone`].
    ReplApplyArm {
        origin: usize,
        conn: u64,
        seq: u64,
        min_offset: u64,
        deadline_ms: u64,
    },
    /// target → origin: one shard's WAIT / REPL.WAIT answer, folded as
    /// `Part::Int(n)` into the pending slot ([`Agg::MinInt`] /
    /// [`Agg::ReplBarrier`]).
    ReplDone {
        conn: u64,
        seq: u64,
        n: i64,
    },
}
