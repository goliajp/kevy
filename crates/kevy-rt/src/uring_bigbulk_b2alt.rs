//! Bare-SET local-shard cancel/single-shot/re-arm cycle handlers. Every
//! method here is on the same `impl<C: Commands> Shard<C>` as
//! [`crate::uring_bigbulk`].
//!
//! Flow per local-shard bare-`SET key <BIG>`:
//!
//! 1. `try_promote_bigbulk` (in `uring_bigbulk.rs`) installs
//!    `BigArgState::BareSetCancelling` + sets `big_arg_cancel_pending`.
//! 2. `uring_arm_conns` (in `uring_arm.rs`) submits the
//!    `IORING_OP_ASYNC_CANCEL` SQE targeting the multishot recv.
//! 3. Two CQEs flip the cancel flags (any order):
//!    - `OP_BIG_CANCEL` → [`Shard::uring_on_big_arg_cancel`] sets
//!      `cancel_acked`.
//!    - Terminal `OP_RECV` with `res = -ECANCELED` →
//!      [`Shard::uring_on_big_arg_target_canceled`] sets
//!      `target_canceled`.
//! 4. Both flags set → [`Shard::transition_to_reading`] flips the
//!    state to `BareSetReading` + sets `big_arg_read_pending`.
//! 5. `uring_arm_conns` submits the single-shot `prep_read` SQE
//!    pointing at `body.as_mut_ptr().add(body.len())` for the
//!    remaining bytes. Kernel writes recv bytes directly into the
//!    body Vec — no userspace memcpy.
//! 6. `OP_BIG_READ` CQE → [`Shard::uring_on_big_arg_read`] advances
//!    body via `set_len`. If incomplete, re-schedule prep_read; if
//!    complete, [`Shard::dispatch_bareset_owned`] runs the
//!    SET + sets `big_arg_rearm_recv`.
//! 7. `uring_arm_conns` re-arms the multishot for the next request.

use crate::Commands;
use crate::shard::Shard;
use crate::uring_conn::{BigArgState, UringConn};
use kevy_map::KevyMap;

impl<C: Commands> Shard<C> {
    /// Handler for `OP_BIG_READ` CQE: extend the
    /// body Vec by the kernel-reported byte count (the kernel wrote
    /// directly into `body.as_mut_ptr().add(body.len())` for `res`
    /// bytes). If body still incomplete, mark the conn for another
    /// `prep_read` on the next arm pass; if complete, dispatch + mark
    /// for multishot re-arm.
    // LOC-WAIVER: kernel-direct big-arg read completion state machine
    // — body fill / CRLF account / dispatch+re-arm, one unit.
    pub(crate) fn uring_on_big_arg_read(
        &mut self,
        cid: u64,
        res: i32,
        io: &mut KevyMap<u64, UringConn>,
    ) {
        let Some(uc) = io.get_mut(&cid) else { return };
        // The completion IS the kernel handing the buffer back, on every
        // path below including error and EOF — so this clears first and
        // unconditionally rather than once per branch.
        uc.big_read_inflight = false;
        if res <= 0 {
            // EOF or error mid-body — drop the conn (mirrors
            // `uring_on_recv` semantics; partial-body state is
            // unrecoverable here).
            uc.pending_big_arg = None;
            uc.big_arg_read_pending = false;
            uc.big_arg_rearm_recv = false;
            self.uring_mark_closing(cid, io);
            return;
        }
        let Some(state) = uc.pending_big_arg.as_mut() else { return };
        let BigArgState::BareSetReading { body, body_len, crlf_seen, .. } = state.as_mut() else {
            // Not in reading phase — defensive ignore.
            return;
        };
        // The kernel-direct read landed `n` bytes; route into body
        // first (preserving `body.len() ≤ body.capacity() == body_len`),
        // then bump `crlf_seen` for any trailing CRLF bytes that
        // arrived in the same CQE.
        let n = res as usize;
        let body_room = *body_len - body.len();
        let body_n = n.min(body_room);
        if body_n > 0 {
            // SAFETY: kernel wrote into `body.as_mut_ptr().add(body.len())`
            // for at most `body_room` bytes (the arm-pass `prep_read`
            // submission caps the SQE length).
            unsafe {
                body.set_len(body.len() + body_n);
            }
        }
        let crlf_n = ((n - body_n).min(2 - *crlf_seen as usize)) as u8;
        *crlf_seen += crlf_n;
        if body.len() == *body_len {
            // Body fully received. Trailing CRLF (if not yet seen) is
            // still in the TCP buffer — set `pending_crlf_skip` so the
            // re-armed multishot's slab head gets sliced before
            // dispatch. Dispatch + re-arm multishot now (body Vec is
            // zero-copy-adoptable: len == capacity == body_len).
            let crlf_pending_after_dispatch = 2 - *crlf_seen as usize;
            if let Some(boxed) = uc.pending_big_arg.take()
                && let BigArgState::BareSetReading { key, body, body_len, .. } = *boxed
            {
                self.dispatch_bareset_owned(cid, key, body, body_len, io);
            }
            if let Some(uc) = io.get_mut(&cid) {
                uc.big_arg_read_pending = false;
                uc.big_arg_rearm_recv = true;
                uc.pending_crlf_skip = crlf_pending_after_dispatch as u8;
            }
            self.mark_arm_pending(cid, io);
        } else {
            // More body bytes pending — schedule another prep_read.
            uc.big_arg_read_pending = true;
            self.mark_arm_pending(cid, io);
        }
    }

    /// Handler for `OP_BIG_CANCEL` CQE: mark the
    /// cancel side ack'd. If the target ECANCELED has also been seen,
    /// transition to `BareSetReading` + schedule the single-shot read.
    pub(crate) fn uring_on_big_arg_cancel(
        &mut self,
        cid: u64,
        _res: i32,
        io: &mut KevyMap<u64, UringConn>,
    ) {
        // res may be 0 (matched-cancel), -ENOENT (target already gone),
        // or -EALREADY (target executing). All three end the cancel
        // side — proceed to transition checks.
        let Some(uc) = io.get_mut(&cid) else { return };
        // The multishot recv can self-terminate (buffer-ring ENOBUFS /
        // EOF) in the window between the cancel submission and this ack.
        // Its terminal CQE is then NOT -ECANCELED, so the
        // `target_canceled` path never fires and the cancel completes
        // -ENOENT. `recv_armed == false` is the authoritative "multishot
        // is gone" signal — `uring_on_recv` clears it on EVERY terminal
        // (cancel or not), and that terminal always precedes the -ENOENT
        // ack, so it is already false here. Treat it as the target side
        // being done; waiting only on `target_canceled` would leave the
        // conn in BareSetCancelling forever.
        let multishot_gone = !uc.recv_armed;
        let Some(state) = uc.pending_big_arg.as_mut() else {
            // The body completed via multishot slabs while the cancel
            // was in flight — request a multishot re-arm so the conn
            // returns to normal mode.
            uc.big_arg_rearm_recv = true;
            self.mark_arm_pending(cid, io);
            return;
        };
        let BigArgState::BareSetCancelling { cancel_acked, target_canceled, .. } = state.as_mut()
        else {
            return;
        };
        *cancel_acked = true;
        if *cancel_acked && (*target_canceled || multishot_gone) {
            self.transition_to_reading(cid, io);
        }
    }

    /// Called by `uring_on_recv` when the multishot
    /// recv's terminal CQE arrives with `res == -ECANCELED`. Mirrors
    /// [`Self::uring_on_big_arg_cancel`] on the target-side flag.
    pub(crate) fn uring_on_big_arg_target_canceled(
        &mut self,
        cid: u64,
        io: &mut KevyMap<u64, UringConn>,
    ) {
        let Some(uc) = io.get_mut(&cid) else { return };
        let Some(state) = uc.pending_big_arg.as_mut() else {
            uc.big_arg_rearm_recv = true;
            self.mark_arm_pending(cid, io);
            return;
        };
        let BigArgState::BareSetCancelling { cancel_acked, target_canceled, .. } = state.as_mut()
        else {
            return;
        };
        *target_canceled = true;
        // Multishot is gone — caller (`uring_on_recv`) already sets
        // `recv_armed = false` on !has_more; redundant here for clarity.
        uc.recv_armed = false;
        if *cancel_acked && *target_canceled {
            self.transition_to_reading(cid, io);
        }
    }

    /// `BareSetCancelling` → `BareSetReading`
    /// transition: the multishot is fully drained; queue the
    /// single-shot `prep_read` for any remaining body bytes. If the
    /// body completed via in-flight multishot CQEs BEFORE the
    /// transition fired, dispatch immediately and request re-arm.
    pub(crate) fn transition_to_reading(&mut self, cid: u64, io: &mut KevyMap<u64, UringConn>) {
        let Some(uc) = io.get_mut(&cid) else { return };
        let Some(state) = uc.pending_big_arg.take() else { return };
        let BigArgState::BareSetCancelling { key, body, body_len, crlf_seen, .. } = *state else {
            return;
        };
        if body.len() == body_len && crlf_seen == 2 {
            // Body already complete (last multishot CQE finished it
            // before transition fired) — dispatch + re-arm.
            self.dispatch_bareset_owned(cid, key, body, body_len, io);
            if let Some(uc) = io.get_mut(&cid) {
                uc.big_arg_rearm_recv = true;
            }
            self.mark_arm_pending(cid, io);
            return;
        }
        uc.pending_big_arg =
            Some(Box::new(BigArgState::BareSetReading { key, body, body_len, crlf_seen }));
        uc.big_arg_read_pending = true;
        self.mark_arm_pending(cid, io);
    }

    /// Dispatch a bare `SET key <BIG>` command with
    /// an owned body Vec. Strips the trailing CRLF, runs all post-write
    /// hooks (AOF / replication / keyspace notify / BLOCK wake / WATCH
    /// bump / Lua wake bridge) on a borrowed three-slice argv view,
    /// then hands the Vec to `store.set` (consumed). Reply `+OK\r\n`
    /// goes to `conn.output`; caller marks arm-pending for the write
    /// SQE.
    pub(crate) fn dispatch_bareset_owned(
        &mut self,
        cid: u64,
        key: Vec<u8>,
        body: Vec<u8>,
        body_len: usize,
        io: &mut KevyMap<u64, UringConn>,
    ) {
        // body's capacity invariant: `len == capacity == body_len` (CRLF
        // was sunk into `crlf_seen`, never appended). That's the
        // requirement for `pick_value_for_set_owned`'s
        // `Vec::into_boxed_slice` to be zero-copy.
        debug_assert_eq!(body.len(), body_len);
        debug_assert_eq!(body.capacity(), body_len);
        let view = ThreeSliceView { verb: b"SET", key: &key, body: &body };
        if !self.bareset_is_plain(cid, &key) {
            // the command layer has work to do, or a reply is owed first:
            // run it as any SET, paying the copy of the value
            let w0 = self.always_hold_w0();
            self.handle_command(cid, &view);
            self.uring_stamp_hold(w0, cid, io);
            self.mark_arm_pending(cid, io);
            return;
        }
        self.commands.on_command();
        // No propagation-override take here (cf. post_write_housekeeping):
        // this path records a literal `SET` it built itself — deterministic,
        // never SPOP — and none can be pending anyway: every other dispatch
        // consumes its own override before this runs.
        let w0 = self.always_hold_w0();
        if self.aof.is_some() {
            self.log_write(&view);
        }
        self.push_replicated(&view);
        self.maybe_notify_dispatch(&view, None);
        self.wake_key(&key);
        let _ok = self.store.set(&key, body, None, kevy_store::SetCondition::Always);
        self.note_key_mutated(&key);
        let lua_wakes = crate::lua_wake_bridge::drain_lua_wake_buffer();
        for k in lua_wakes {
            self.wake_key(&k);
        }
        self.deliver_script_publishes();
        if let Some(c) = self.conns.get_mut(&cid) {
            c.output.extend_from_slice(b"+OK\r\n");
        }
        self.uring_stamp_hold(w0, cid, io);
        self.mark_arm_pending(cid, io);
    }
}

impl<C: Commands> Shard<C> {
    /// The value may go straight into the store: the conn owes no earlier
    /// reply and is not in a transaction or subscribed, and the command
    /// layer says a SET there would do nothing but write the value.
    fn bareset_is_plain(&self, cid: u64, key: &[u8]) -> bool {
        self.conns.get(&cid).is_some_and(|c| {
            c.multi.is_none() && c.pending.is_empty() && c.sub.is_empty() && c.psub.is_empty()
        }) && self.commands.plain_set(&self.store, key)
    }
}

// =====================================================================
// Three-slice borrowed ArgvView for the bareset fast
// path. Implements `kevy_resp::ArgvView` so AOF / replication /
// keyspace-notification hooks accept it without materialising an owned
// `Argv` (which would memcpy the 64 KiB body).
// =====================================================================

pub(crate) struct ThreeSliceView<'a> {
    pub(crate) verb: &'a [u8],
    pub(crate) key: &'a [u8],
    pub(crate) body: &'a [u8],
}

impl<'a> core::ops::Index<usize> for ThreeSliceView<'a> {
    type Output = [u8];
    #[expect(clippy::panic, reason = "Index's contract is to panic")]
    fn index(&self, i: usize) -> &[u8] {
        match i {
            0 => self.verb,
            1 => self.key,
            2 => self.body,
            // `Index::index` has no fallible form — panicking out of range
            // is the trait's contract, the same one `[T]` and `Vec` keep.
            _ => panic!("ThreeSliceView index oob: {i}"),
        }
    }
}

impl<'a> kevy_resp::ArgvView for ThreeSliceView<'a> {
    fn len(&self) -> usize {
        3
    }
    fn get(&self, i: usize) -> Option<&[u8]> {
        match i {
            0 => Some(self.verb),
            1 => Some(self.key),
            2 => Some(self.body),
            _ => None,
        }
    }
}
