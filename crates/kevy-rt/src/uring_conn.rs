//! io_uring per-connection / park state — the byte buffers and flags whose
//! addresses in-flight SQEs point at. Split from [`crate::uring_reactor`]
//! to keep that file under the 500-LOC house rule.

use kevy_uring::{Iovec, KernelTimespec};
use std::sync::Arc;

/// Per-conn state for the
/// BigBulk frame-stitch ingest path.
///
/// When the parser sees a `*<argc> <supported-verb> … $N` frame whose
/// LAST bulk has `N ≥ BIG_ARG_PROMOTE_THRESHOLD` and whose body isn't
/// fully present in the current recv chunk, the reactor:
///
/// 1. Walks the frame header to compute the total RESP frame length
///    (header + every bulk's body + every CRLF).
/// 2. Allocates `frame = Vec::with_capacity(total)` — exactly the
///    expected frame size so subsequent `extend_from_slice` calls never
///    reallocate (no 0→16→32→48→64K realloc storm in `conn.input`).
/// 3. Copies all already-received bytes (slab head past the parsed
///    prefix) into `frame`.
/// 4. Routes every subsequent multishot-recv CQE on this conn into
///    `frame` until `frame.len() == total`.
/// 5. Re-dispatches the assembled frame through the normal parser
///    (`Shard::dispatch_batch`). Every existing command handler (SET,
///    SETEX, PSETEX, APPEND, GETSET, MSET, …) runs unchanged — same
///    routing, same AOF, same reply emission.
///
/// Eliminates the conn.input realloc storm. The final `Arc::from(&[u8])`
/// memcpy at SET adoption remains (the handlers take borrowed slices)
/// — a lever to revisit once frame stitching is proven. The
/// originally-shipped bare-SET zero-copy adoption was retired
/// because it bypassed cross-shard routing (`self.store.set` writes
/// directly to the connection's owning shard rather than the key's
/// owning shard — a silent data-loss bug on multi-shard setups when
/// the key hashes off-shard).
///
/// Variants supported (last bulk must be the big one):
/// - `SET key <BIG>` (plain 3-arg)
/// - `SETEX key ttl <BIG>`
/// - `PSETEX key ms <BIG>`
/// - `APPEND key <BIG>`
/// - `GETSET key <BIG>`
/// - `MSET k1 v1 … kn <BIG>` (only when LAST value is big)
///
/// Out of scope (possible follow-up): `SET k <BIG> EX 10` (big value not
/// last); `MSET k1 <BIG> k2 v2` (big value not last). These keep the
/// borrowed-slice path.
pub(crate) enum BigArgState {
    /// Frame-stitch path — SETEX / PSETEX / APPEND / GETSET / MSET,
    /// OR cross-shard bare-SET, OR (defensive) bare-SET probe that
    /// failed shard-affinity at promote time. Frame Vec accumulates
    /// the whole RESP message via slab→memcpy; on completion runs
    /// through `dispatch_batch`. Byte-identical to the pre-fast-path
    /// behavior.
    Frame {
        /// Capacity equals `total`; subsequent `extend_from_slice`
        /// never reallocates.
        frame: Vec<u8>,
        /// Total expected RESP frame length. Frame complete when
        /// `frame.len() == total`.
        total: usize,
    },
    /// Local-shard bare-SET, mid-cancel of the
    /// multishot recv. Both flag fields start `false`; the kernel
    /// emits two CQEs in either order:
    /// - `OP_BIG_CANCEL` CQE: handler sets `cancel_acked = true`.
    /// - Terminal `OP_RECV` CQE with `res = -ECANCELED`: handler in
    ///   `uring_on_recv` sets `target_canceled = true`.
    ///
    /// When BOTH flip, the state transitions to [`Self::BareSetReading`]
    /// and a single-shot `prep_read` SQE is submitted directly into
    /// `body` for the remaining bytes.
    ///
    /// In-flight multishot CQEs carrying actual data may also arrive
    /// during this phase (after cancel was queued but before kernel
    /// processed it). They land in `uring_on_recv`'s normal path and
    /// `extend_from_slice` into `body` — same slab→
    /// body memcpy cost as the frame-stitch path for those bytes. The
    /// kernel-direct win is on
    /// the bytes that arrive AFTER ECANCELED, via the single-shot read.
    BareSetCancelling {
        /// Pre-extracted SET key (small alloc at promote).
        key: Vec<u8>,
        /// Body Vec. **Capacity is fixed at `body_len` EXACTLY** so
        /// `Vec::into_boxed_slice` (called inside
        /// `pick_value_for_set_owned`'s `Arc::new(bytes.into_boxed_slice())`)
        /// is a zero-copy allocation reuse — the zero-copy win
        /// hinges on `len == capacity` at hand-off (else shrink_to_fit
        /// triggers a realloc + memcpy). Trailing CRLF is tracked in
        /// `crlf_seen` and never enters this Vec.
        body: Vec<u8>,
        /// Target value length (the N from `$<N>\r\n`).
        body_len: usize,
        /// Count of trailing CRLF bytes consumed from the wire. `0` at
        /// promote, `2` when the trailing `\r\n` has been seen. Body
        /// Vec stays at `len == capacity == body_len`.
        crlf_seen: u8,
        /// `OP_BIG_CANCEL` CQE seen yet.
        cancel_acked: bool,
        /// Terminal `OP_RECV` CQE seen with `res = -ECANCELED`.
        target_canceled: bool,
    },
    /// Single-shot `prep_read` is in flight; kernel
    /// writes recv bytes directly into `body` (no userspace memcpy).
    /// On `OP_BIG_READ` CQE: advance `body.set_len(body.len() + res)`;
    /// if `body.len() < body.capacity()`, re-submit another
    /// `prep_read` for the remaining bytes; if `body.len() ==
    /// body.capacity()`, finalize via the local-shard fast path and
    /// re-arm the multishot for pipelined commands.
    BareSetReading {
        key: Vec<u8>,
        /// Capacity = `body_len` exactly (same invariant as
        /// `BareSetCancelling`).
        body: Vec<u8>,
        body_len: usize,
        /// CRLF bytes already consumed (carried over from
        /// `BareSetCancelling` at transition). Body Vec is complete
        /// when `body.len() == body_len && crlf_seen == 2`.
        crlf_seen: u8,
    },
}

/// io_uring-specific per-connection state (the byte buffers that must outlive
/// their in-flight SQEs). The command-level state stays in the shard's [`Conn`].
pub(crate) struct UringConn {
    // Fields are pub(crate) for the reap loop in [`crate::uring_inbox`].
    /// A multishot recv SQE is armed for this conn (re-fires per arrival, drawing
    /// from the shard's provided-buffer ring). Re-armed only when it terminates.
    pub(crate) recv_armed: bool,
    /// Stable buffer for an in-flight write (swapped in from `Conn::output`).
    pub(crate) write_buf: Vec<u8>,
    pub(crate) write_off: usize,
    pub(crate) write_inflight: bool,
    /// Arc-backed value bytes pinned for the in-flight
    /// `writev`. Each `(pos, arc)` means "insert `arc.as_ref()` after byte
    /// `pos` in `write_buf` when building the iovec list". Sorted by `pos`
    /// (encode pushes in order so they're naturally sorted). The Arcs keep
    /// the bytes alive across the SQE→CQE window even if the keyspace
    /// mutates. Empty in the steady-state small-reply path → reactor stays
    /// on `prep_write` (no overhead).
    pub(crate) write_arcs: Vec<(usize, Arc<Box<[u8]>>)>,
    /// Reusable iovec scratch for `prep_writev` — sized to hold the iovecs
    /// for one writev submission. Lives in `UringConn` rather than on the
    /// stack so the kernel's async iovec read sees a stable address until
    /// the matching CQE fires.
    pub(crate) write_iovecs: Vec<Iovec>,
    /// How many leading entries of `write_arcs` are
    /// covered by the currently in-flight `writev` SQE. A pipelined
    /// pub/sub flood (`BATCH = 1024` publishes × 50 subs) accumulates
    /// thousands of arcs per conn; one writev is capped by Linux
    /// `IOV_MAX = 1024`, so a single SQE can only cover a prefix. The
    /// reactor submits one chunk per arm_conns iter and drops the
    /// processed prefix on CQE. Zero in the small-output / non-arc
    /// path.
    pub(crate) arcs_in_flight: usize,
    /// Byte position in `write_buf` where the current
    /// in-flight writev submission stops including header bytes (i.e.
    /// the right edge of the last write_buf range packed into the
    /// iovec). On CQE we advance `write_off` to this value. When the
    /// submission covers all arcs and the full tail this equals
    /// `write_buf.len()`. Zero when no chunked writev is in flight.
    pub(crate) write_byte_cap: usize,
    /// Total bytes the kernel was asked to write for
    /// the in-flight writev (sum of all iovec lens). On CQE compared
    /// against `res` to distinguish full vs short writes for the
    /// chunked-writev state machine. Zero when no writev is in flight.
    pub(crate) write_inflight_bytes: usize,
    /// This conn is already on the shard's
    /// `arm_pending` queue this iter. Dedupes wake-up pushes from the
    /// recv / write / accept / dispatch / publish paths so a single
    /// `arm_conns` visit covers all of them. Cleared in `arm_conns`
    /// right before processing.
    pub(crate) arm_queued: bool,
    /// The conn needs a cancel SQE for its in-flight
    /// multishot recv on the next [`Shard::uring_arm_conns`] visit (the
    /// big-arg state machine is transitioning to single-shot `prep_read`
    /// for the remaining body bytes). Cleared once the cancel SQE is
    /// queued.
    pub(crate) big_arg_cancel_pending: bool,
    /// The conn needs a single-shot `prep_read` SQE
    /// on the next [`Shard::uring_arm_conns`] visit. Set when the
    /// cancel/target cancellation pair completes, OR after a partial
    /// `prep_read` CQE leaves body bytes still pending. Cleared once
    /// the SQE is queued.
    pub(crate) big_arg_read_pending: bool,
    /// A kernel-direct `prep_read` SQE is in flight: the kernel holds a
    /// pointer into `pending_big_arg`'s body Vec and may write to it
    /// until the matching `OP_BIG_READ` completion is reaped.
    ///
    /// This is NOT `big_arg_read_pending` inverted, and that distinction
    /// is the whole point. That flag means "queue an SQE next arm pass"
    /// and is cleared the moment the SQE is submitted — so it is FALSE
    /// for exactly the window in which the kernel owns the buffer. Reap
    /// used the three flags it had and none of them covered this, so a
    /// `CLIENT KILL` against a client stalled mid-body dropped the
    /// `UringConn`, freed the body, and left the kernel writing into it.
    ///
    /// Set on a successful submit, cleared when the completion arrives —
    /// including the error and EOF paths, where the completion is still
    /// the kernel handing the buffer back.
    pub(crate) big_read_inflight: bool,
    /// The conn needs its multishot recv re-armed
    /// on the next [`Shard::uring_arm_conns`] visit (the big-arg body
    /// is fully received and the conn returns to normal recv mode).
    /// Cleared once the recv SQE is queued.
    pub(crate) big_arg_rearm_recv: bool,
    /// Count of leading bytes to discard from the
    /// next multishot recv slab(s) before resuming normal RESP
    /// dispatch. Set to 2 after the kernel-direct `prep_read` finishes
    /// the body without consuming the trailing `\r\n` (which is still
    /// in the TCP buffer and arrives via the re-armed multishot).
    /// `uring_recv_dispatch` checks this counter and slices the slab
    /// head before parsing.
    pub(crate) pending_crlf_skip: u8,
    /// Consecutive `res == 0` multishot-recv completions that carried
    /// `IORING_CQE_F_SOCK_NONEMPTY` (the kernel says "more data, re-arm
    /// me", not EOF — see [`crate::uring_io`]). Normally the very next
    /// re-armed recv drains the data and this resets to 0 on the first
    /// `res > 0`. A guard against a kernel that livelocks the re-arm
    /// (posting the same zero-length completion forever): after too
    /// many in a row with no progress, the conn is closed rather than
    /// spun on.
    pub(crate) recv_zero_streak: u16,
    /// EOF/error seen on the socket — close once writes drain.
    pub(crate) closing: bool,
    /// When `Some`, the multishot recv handler
    /// routes every byte of the next CQE batch(es) into the owned
    /// `BigArgState::buf` instead of the conn's `input` Vec. Cleared on
    /// completion (full body + CRLF received) or on connection close.
    /// See [`BigArgState`] for the full state machine.
    pub(crate) pending_big_arg: Option<Box<BigArgState>>,
    /// S2 Always reply gate: `Some(w)` = this conn's pending output
    /// answers writes queued up to record-watermark `w`, and must not
    /// be swapped into a write SQE until the shard's fsync-proven
    /// durable watermark reaches `w` (see `uring_aof`).
    pub(crate) held_watermark: Option<u64>,
}

impl UringConn {
    pub(crate) fn new() -> Self {
        UringConn {
            recv_armed: false,
            write_buf: Vec::new(),
            write_off: 0,
            write_inflight: false,
            write_arcs: Vec::new(),
            write_iovecs: Vec::new(),
            arcs_in_flight: 0,
            write_byte_cap: 0,
            write_inflight_bytes: 0,
            arm_queued: false,
            big_arg_cancel_pending: false,
            big_arg_read_pending: false,
            big_read_inflight: false,
            big_arg_rearm_recv: false,
            pending_crlf_skip: 0,
            recv_zero_streak: 0,
            closing: false,
            pending_big_arg: None,
            held_watermark: None,
        }
    }
}

/// Parked-wait state: the waker-pipe read buffer and timeout payload that
/// in-flight park SQEs point at. Lives on `run_uring`'s stack for the
/// reactor's whole life, so the kernel-side pointers stay valid across
/// iterations (a wake may reap only one of the two CQEs; the other SQE
/// stays in flight into later parks).
#[derive(Default)]
pub(crate) struct ParkState {
    /// A read SQE on the waker pipe is in flight.
    pub(crate) waker_armed: bool,
    /// A timeout SQE is in flight (bounds the blocking wait; a leftover
    /// one from an earlier park just shortens the next park — harmless).
    pub(crate) timeout_inflight: bool,
    pub(crate) wake_buf: [u8; 8],
    pub(crate) ts: KernelTimespec,
}

impl<C: crate::Commands> crate::shard::Shard<C> {
    /// Take a freshly accepted socket into the shard: give it an id, a
    /// [`Conn`], a [`UringConn`], and a place in the arm queue.
    ///
    /// One call rather than a run of statements in the reactor loop
    /// because the order matters and is easy to get half-right: the
    /// `UringConn` must exist before the id reaches `arm_pending`, and
    /// `arm_queued` must be set with it, or the first arm visit sees a
    /// conn with no state and drops it.
    ///
    /// `is_unix` skips `TCP_NODELAY`, which AF_UNIX does not have.
    /// Install the connections other shards passed here since the last drain.
    #[cold]
    pub(crate) fn install_adopted_uring(&mut self, io: &mut kevy_map::KevyMap<u64, UringConn>) {
        for (sock, unix) in self.balance.take_adopted() {
            if self.max_clients_per_shard > 0 && self.conns.len() >= self.max_clients_per_shard {
                self.rejected_connections = self.rejected_connections.saturating_add(1);
                self.balance.left(self.id);
                continue;
            }
            self.install_accepted(io, sock, false, unix);
        }
    }

    pub(crate) fn install_accepted(
        &mut self,
        io: &mut kevy_map::KevyMap<u64, UringConn>,
        sock: kevy_sys::Socket,
        cluster: bool,
        is_unix: bool,
    ) {
        if !is_unix {
            // Nagle off is a latency choice, not a correctness one: a
            // kernel that declines it leaves a connection that still
            // serves, with small writes coalesced.
            #[expect(clippy::let_underscore_must_use, reason = "nodelay is advisory")]
            let _ = sock.set_nodelay();
        }
        let ncid = self.next_conn_id;
        self.next_conn_id += self.conn_id_step;
        let mut conn = crate::conn::Conn::new(sock);
        conn.cluster = cluster;
        if !cluster {
            self.clients.open(ncid, conn.peer);
        }
        self.conns.insert(ncid, conn);
        let mut uc = UringConn::new();
        uc.arm_queued = true;
        io.insert(ncid, uc);
        self.arm_pending.push(ncid);
        // Client connections only — the cluster bus is internal.
        if !cluster {
            self.commands.on_connection();
        }
    }
}
