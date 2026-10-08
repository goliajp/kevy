//! Whether this shard's AOF is taking writes and fsyncs. The two halves
//! clear separately, as Redis keeps them: a write that lands clears the
//! write error, only an fsync that lands clears the fsync error. Changes
//! are logged and handed to [`Commands::on_aof_fault`], once per change.

use std::io;
use std::time::{Duration, Instant};

use crate::Commands;
use crate::shard::Shard;

#[derive(Debug, Default)]
pub(crate) struct AofFault {
    write: Option<String>,
    fsync: Option<String>,
    reported: Option<String>,
}

impl AofFault {
    pub(crate) fn write_failing(&self) -> bool {
        self.write.is_some()
    }

    pub(crate) fn any(&self) -> bool {
        self.write.is_some() || self.fsync.is_some()
    }
}

/// The C library's text for the error, without the `(os error N)` that
/// Rust appends, so the reply reads like Redis's.
fn error_text(e: &io::Error) -> String {
    let s = e.to_string();
    match (e.raw_os_error(), s.rfind(" (os error ")) {
        (Some(_), Some(at)) => s[..at].to_owned(),
        _ => s,
    }
}

impl<C: Commands> Shard<C> {
    pub(crate) fn aof_write_failed(&mut self, e: &io::Error) {
        self.aof_fault.write = Some(error_text(e));
        self.publish_aof_fault();
    }

    pub(crate) fn aof_fsync_failed(&mut self, e: &io::Error) {
        self.aof_fault.fsync = Some(error_text(e));
        self.publish_aof_fault();
    }

    #[inline]
    pub(crate) fn aof_write_ok(&mut self) {
        if self.aof_fault.write.is_some() {
            self.aof_fault.write = None;
            self.publish_aof_fault();
        }
    }

    #[inline]
    pub(crate) fn aof_fsync_ok(&mut self) {
        if self.aof_fault.fsync.is_some() {
            self.aof_fault.fsync = None;
            self.publish_aof_fault();
        }
    }

    /// Every record so far is on disk: a synchronous-path tick landed
    /// (that path cannot tell its write from the fsync after it), or a
    /// rewrite or snapshot swap installed an fsynced image of them all.
    #[inline]
    pub(crate) fn aof_all_ok(&mut self) {
        if self.aof_fault.any() {
            self.aof_fault.write = None;
            self.aof_fault.fsync = None;
            self.publish_aof_fault();
        }
    }

    /// A rewrite or snapshot is in flight or waits to start: one that
    /// swaps the log in.
    pub(crate) fn aof_swap_pending(&self) -> bool {
        #[cfg(target_os = "linux")]
        if self.aof_offload.want_restructure {
            return true;
        }
        self.persist.busy()
            || self.aof_lane.want_restructure
            || self.aof.as_ref().is_some_and(kevy_persist::Aof::is_rewriting)
    }

    /// The synchronous path's per-tick write and everysec fsync.
    pub(crate) fn aof_sync_tick(&mut self) {
        match self.aof.as_mut().map(kevy_persist::Aof::maybe_sync) {
            Some(Ok(())) => self.aof_all_ok(),
            Some(Err(e)) => self.aof_write_failed(&e),
            None => {}
        }
    }

    /// The shutdown's last write and fsync. Records the file refuses are
    /// not dropped: this waits until it takes them, saying so every ten
    /// seconds; a SIGKILL stops it, and the log replays what it holds.
    pub(crate) fn sync_aof_on_shutdown(&mut self) {
        let id = self.id;
        let Some(aof) = &mut self.aof else { return };
        let mut said: Option<Instant> = None;
        while let Err(e) = aof.sync_now() {
            if said.is_none_or(|t| t.elapsed() >= Duration::from_secs(10)) {
                eprintln!("kevy: shard {id} cannot write its AOF at shutdown ({e}); retrying");
                said = Some(Instant::now());
            }
            std::thread::sleep(crate::aof_worker::RETRY_AFTER);
        }
    }

    #[cold]
    fn publish_aof_fault(&mut self) {
        let now = self.aof_fault.write.clone().or_else(|| self.aof_fault.fsync.clone());
        if now == self.aof_fault.reported {
            return;
        }
        match &now {
            Some(e) => eprintln!(
                "kevy: shard {} cannot write its AOF ({e}); writes are refused until it can",
                self.id
            ),
            None => eprintln!("kevy: shard {} AOF writes and fsyncs succeed again", self.id),
        }
        self.commands.on_aof_fault(now.as_deref());
        self.aof_fault.reported = now;
    }
}
