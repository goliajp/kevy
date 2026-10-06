//! The order SAVE, BGSAVE and BGREWRITEAOF take on a shard's one persist
//! worker, and the reply Redis gives in each state: a save waits for a
//! running rewrite and replies once its snapshot is on disk; a background
//! save refuses (or, with `SCHEDULE`, queues) while a rewrite runs; a
//! rewrite queues behind a running save.

use crate::Commands;
use crate::exec_ext::Deliver;
use crate::message::{Inbound, Part, SmallReply};
use crate::shard::Shard;

const SAVE_RUNNING: &[u8] = b"-ERR Background save already in progress\r\n";
const BGSAVE_STARTED: &[u8] = b"+Background saving started\r\n";
const BGSAVE_SCHEDULED: &[u8] = b"+Background saving scheduled\r\n";
const BGSAVE_REFUSED: &[u8] =
    b"-ERR Another child process is active (AOF?): can't BGSAVE right now. \
Use BGSAVE SCHEDULE in order to schedule a BGSAVE whenever possible.\r\n";
const REWRITE_STARTED: &[u8] = b"+Background append only file rewriting started\r\n";
const REWRITE_SCHEDULED: &[u8] = b"+Background append only file rewriting scheduled\r\n";
const REWRITE_RUNNING: &[u8] =
    b"-ERR Background append only file rewriting already in progress\r\n";

/// A shard's queued persistence work and the SAVE replies waiting on it.
#[derive(Default)]
pub(crate) struct PersistQueue {
    /// The job on the worker is a snapshot, not a rewrite.
    pub(crate) save_in_flight: bool,
    /// A snapshot to start once the worker is free.
    save_queued: bool,
    /// A rewrite to start once the running snapshot is done.
    rewrite_queued: bool,
    /// SAVE replies held until the snapshot is on disk.
    waiters: Vec<Deliver>,
    /// Set by the SAVE op just run: its reply goes to `waiters` instead
    /// of out (see [`Shard::take_save_hold`]).
    hold: bool,
}

fn reply(bytes: &[u8]) -> Part {
    Part::Reply(SmallReply::from_slice(bytes))
}

fn error_part(msg: &str) -> Part {
    reply(format!("-ERR {msg}\r\n").as_bytes())
}

impl<C: Commands> Shard<C> {
    /// A rewrite owns the worker or the log. A snapshot also tees the log
    /// (its reset), so the log being mid-rewrite means a rewrite only when
    /// no snapshot runs.
    /// A rewrite waiting for in-flight appends to land before it begins
    /// counts as running.
    fn rewrite_active(&self) -> bool {
        !self.pq.save_in_flight
            && (self.persist.busy()
                || self.aof.as_ref().is_some_and(kevy_persist::Aof::is_rewriting)
                || self.aof_lane.want_restructure
                || self.uring_rewrite_deferred())
    }

    #[cfg(target_os = "linux")]
    fn uring_rewrite_deferred(&self) -> bool {
        self.aof_offload.want_restructure
    }

    #[cfg(not(target_os = "linux"))]
    fn uring_rewrite_deferred(&self) -> bool {
        false
    }

    /// `SAVE`: refused while a snapshot runs; otherwise this shard's
    /// snapshot starts now, or after the running rewrite, and the reply
    /// waits for it to be on disk.
    pub(crate) fn op_save(&mut self) -> Part {
        if self.pq.save_in_flight {
            return reply(SAVE_RUNNING);
        }
        if !self.pq.save_queued && !self.rewrite_active() {
            if let Err(e) = self.start_bg_save() {
                return error_part(&e);
            }
        } else {
            self.pq.save_queued = true;
        }
        self.pq.hold = true;
        Part::Ok
    }

    /// `BGSAVE [SCHEDULE]`.
    pub(crate) fn op_bgsave(&mut self, schedule: bool) -> Part {
        if self.pq.save_in_flight {
            return reply(SAVE_RUNNING);
        }
        if self.pq.save_queued || self.rewrite_active() {
            if !schedule {
                return reply(BGSAVE_REFUSED);
            }
            self.pq.save_queued = true;
            return reply(BGSAVE_SCHEDULED);
        }
        match self.start_bg_save() {
            Ok(()) => reply(BGSAVE_STARTED),
            Err(e) => error_part(&e),
        }
    }

    /// `BGREWRITEAOF`: queued behind a running snapshot.
    pub(crate) fn op_rewrite_aof(&mut self) -> Part {
        if self.rewrite_active() {
            return reply(REWRITE_RUNNING);
        }
        if self.pq.save_in_flight || self.pq.save_queued {
            self.pq.rewrite_queued = true;
            return reply(REWRITE_SCHEDULED);
        }
        self.start_bg_rewrite();
        reply(REWRITE_STARTED)
    }

    /// Whether the op just run was a SAVE whose reply must wait.
    pub(crate) fn take_save_hold(&mut self) -> bool {
        std::mem::take(&mut self.pq.hold)
    }

    /// Hold a SAVE reply until this shard's snapshot is on disk.
    pub(crate) fn hold_save_reply(&mut self, deliver: Deliver) {
        self.pq.waiters.push(deliver);
    }

    /// After a persist job completes: answer the waiting SAVEs if it was
    /// the snapshot (`saved` is its outcome), then start what is queued.
    pub(crate) fn after_persist_done(&mut self, saved: Option<Result<(), String>>) {
        if let Some(outcome) = saved {
            self.pq.save_in_flight = false;
            self.answer_save_waiters(&outcome);
        }
        self.start_queued_persist();
    }

    /// Start the queued snapshot, or else the queued rewrite, once the
    /// worker and the log are free. The tick calls it too: a rewrite's
    /// last step can land without a completion of its own.
    pub(crate) fn start_queued_persist(&mut self) {
        if !self.pq.save_queued && !self.pq.rewrite_queued {
            return;
        }
        if self.pq.save_in_flight || self.rewrite_active() {
            return;
        }
        if std::mem::take(&mut self.pq.save_queued) {
            if let Err(e) = self.start_bg_save() {
                self.answer_save_waiters(&Err(e));
            }
        } else if std::mem::take(&mut self.pq.rewrite_queued) {
            self.start_bg_rewrite();
        }
    }

    fn answer_save_waiters(&mut self, outcome: &Result<(), String>) {
        for d in std::mem::take(&mut self.pq.waiters) {
            let part = match outcome {
                Ok(()) => Part::Ok,
                Err(e) => error_part(e),
            };
            match d {
                Deliver::Local { conn, seq, .. } => {
                    self.fold(conn, seq, part);
                    self.mark_pending_write_dirty(conn);
                }
                Deliver::Remote { origin, w0, conn, seq, .. } => {
                    self.send_or_hold_response(w0, origin, Inbound::Response { conn, seq, part });
                }
            }
        }
    }
}
