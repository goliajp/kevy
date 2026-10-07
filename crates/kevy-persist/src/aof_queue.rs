//! The queued-append half of [`Aof`] — the driver-facing drain API plus
//! the synchronous fallback the structural entry points call. The mode's
//! contract lives on the `queue` field's doc.

use std::io::{self, Write};
use std::time::Instant;

use super::aof::Aof;

impl Aof {
    /// Switch this log to queued-append mode (see the `queue` field
    /// doc). Idempotent. The uring reactor calls this once at setup;
    /// nothing else should.
    pub fn enable_queued_appends(&mut self) {
        if self.queue.is_none() {
            self.queue = Some(Vec::new());
        }
    }

    /// Queued mode's drain: the accumulated record bytes since the last
    /// take (`None` when empty or not in queued mode), paired with the
    /// file offset the chunk must be written at. Offsets advance per
    /// take, so overlapping in-flight chunks stay disjoint.
    pub fn take_pending(&mut self) -> Option<(u64, Vec<u8>)> {
        let q = self.queue.as_mut()?;
        if q.is_empty() {
            return None;
        }
        let chunk = std::mem::take(q);
        let at = self.queued_offset;
        self.queued_offset += chunk.len() as u64;
        Some((at, chunk))
    }

    /// `always` reply-gate watermark: how many records have ever been queued.
    /// Monotone for the life of this log (never resets on rewrite), so
    /// the driver can compare it against its fsync-proven durable
    /// watermark without wedging held replies across a file swap.
    #[must_use]
    pub fn queued_watermark(&self) -> u64 {
        self.queued_seq
    }

    /// Whether queued-append (offload) mode is on — the discriminant
    /// for protocol choices that are only safe when the driver can
    /// hold the append stream (e.g. the off-thread swap).
    #[must_use]
    pub fn queued_mode(&self) -> bool {
        self.queue.is_some()
    }

    /// Nothing waiting in the queue (always true outside queued mode).
    /// The offload driver's restructure gate checks this alongside its
    /// in-flight set, so a rewrite's `begin` never has bytes to flush.
    #[must_use]
    pub fn queued_is_empty(&self) -> bool {
        self.queue.as_ref().is_none_or(Vec::is_empty)
    }

    /// The fd queued chunks are written to (the driver's SQE target).
    /// Unix-only — the driver is the io_uring reactor (Linux); wasm and
    /// other fd-less targets never enable queued appends.
    #[cfg(unix)]
    #[must_use]
    pub fn queued_fd(&self) -> Option<std::os::fd::RawFd> {
        use std::os::fd::AsRawFd;
        self.queue.as_ref().map(|_| self.file.get_ref().as_raw_fd())
    }

    /// Put a taken-but-unwritten chunk BACK at the queue's front (the
    /// dead-writer reclaim path): the chunk's records precede anything
    /// queued since it was taken, so order is preserved and the honest
    /// synchronous fallbacks (`flush_queued`/`sync_now`) then land
    /// every byte exactly once.
    pub fn requeue_front(&mut self, bytes: Vec<u8>) {
        if let Some(q) = &mut self.queue {
            // Undo the take's offset advance — the next take (or
            // flush_queued) re-counts these bytes.
            self.queued_offset = self.queued_offset.saturating_sub(bytes.len() as u64);
            if self.swap_hold {
                self.stale_front += bytes.len();
            }
            if q.is_empty() {
                *q = bytes;
            } else {
                let mut joined = bytes;
                joined.extend_from_slice(q);
                *q = joined;
            }
        }
    }

    /// Cut the live log back to `len` bytes. For a driver with several
    /// chunks in flight: when one comes back short or refused, the later
    /// ones may have landed after it, and those bytes go again, in order,
    /// once the file ends where the in-order bytes do. Call it with nothing
    /// in flight.
    ///
    /// # Errors
    ///
    /// Returns the I/O error from truncating the log file.
    pub fn cut_queued_tail(&mut self, len: u64) -> io::Result<()> {
        self.file.get_ref().set_len(len)
    }

    /// A cloned handle to the live log file (the writer-thread lane's
    /// target). The clone shares the O_APPEND file description,
    /// so the thread's sequential `write_all`s land exactly where the
    /// synchronous path's would; after a rewrite swap the caller must
    /// hand the lane a FRESH clone (the old one points at the
    /// renamed-away inode). `None` outside queued mode.
    pub fn queued_file_clone(&self) -> Option<std::io::Result<std::fs::File>> {
        self.queue.as_ref().map(|_| self.file.get_ref().try_clone())
    }

    /// Honest fallback for the structural entry points (truncate,
    /// rewrite finish, Always upgrade): synchronously write whatever is
    /// still queued HERE so the file is self-consistent before the
    /// operation. In-flight chunks already taken are the driver's to
    /// order — the contract on the `queue` field.
    pub(crate) fn flush_queued(&mut self) -> io::Result<()> {
        self.drain_stage()?;
        let Some(q) = &mut self.queue else {
            return Ok(());
        };
        if q.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::take(q);
        let (n, err) = crate::log_writer::write_prefix(self.file.get_mut(), &chunk);
        self.queued_offset += n as u64;
        match err {
            None => Ok(()),
            Some(e) => {
                // the queue now starts where the file stopped taking bytes
                let rest = chunk[n..].to_vec();
                let q = self.queue.as_mut().expect("queued mode");
                let mut joined = rest;
                joined.extend_from_slice(q);
                *q = joined;
                Err(e)
            }
        }
    }

    /// Durability barrier: flush + `fdatasync` NOW, regardless
    /// of the fsync policy. On return, every append made so far is on
    /// stable storage. Lets an `EverySec` deployment make individual
    /// critical writes durable-on-ack (Postgres
    /// `synchronous_commit`-per-transaction genre) without paying
    /// `Always` on every op. No-op cost when nothing is dirty.
    ///
    /// # Errors
    ///
    /// Returns the I/O error from writing queued or buffered records to the
    /// file, or from the fsync.
    pub fn sync_now(&mut self) -> io::Result<()> {
        self.flush_queued()?;
        if self.dirty || self.sync_unconfirmed() {
            self.file.flush()?;
            self.sync_file()?;
            self.dirty = false;
            self.last_sync = Instant::now();
            self.confirm_started_syncs();
        }
        Ok(())
    }
}
