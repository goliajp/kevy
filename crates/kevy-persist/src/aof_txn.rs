//! Transaction brackets for the AOF: the begin/commit markers that make
//! a group of appends replay all-or-nothing, plus the group-commit
//! window they pair with.
//!
//! Why markers and not just group commit: group commit defers the
//! *fsync*, but the AOF writes through a 256 KiB buffer, so a longer
//! transaction still hands whole, valid frames to the kernel as that
//! buffer fills — and `kill -9` leaves them there. The markers move "did this transaction finish" out of "how much
//! got flushed" and into the log itself, so a transaction replays whole
//! or not at all.

use super::Aof;
use crate::Fsync;
use std::io::{self, Write};
use std::time::Instant;

impl Aof {
    /// The two markers that make a group of appends replay atomically.
    ///
    /// Group commit alone only defers the *fsync*; the frames still reach
    /// the kernel whenever the write buffer fills, so a `kill -9` during
    /// a transaction larger than that buffer would leave a durably
    /// half-applied block. Bracketing the frames means replay can tell a completed
    /// transaction from a torn one regardless of size:
    /// [`crate::replay_aof`] buffers everything after a begin marker and
    /// applies it only on seeing the matching commit marker, discarding
    /// the buffer at EOF.
    ///
    /// They ride as ordinary v2 records holding a one-element multibulk,
    /// so the on-disk format is unchanged and older readers see a command
    /// they will reject rather than a corrupt frame. The names start with
    /// a NUL, which no RESP verb can.
    pub const TXN_BEGIN: &'static [u8] = b"\0KEVYTXNBEGIN";
    /// See [`Self::TXN_BEGIN`].
    pub const TXN_COMMIT: &'static [u8] = b"\0KEVYTXNCOMMIT";

    /// Append one of the transaction markers as a bare one-element frame.
    fn append_marker(&mut self, name: &'static [u8]) -> io::Result<()> {
        let mut owed = Ok(());
        let mut frame = Vec::with_capacity(name.len() + 24);
        frame.extend_from_slice(b"*1\r\n$");
        frame.extend_from_slice(name.len().to_string().as_bytes());
        frame.extend_from_slice(b"\r\n");
        frame.extend_from_slice(name);
        frame.extend_from_slice(b"\r\n");
        match self.format {
            crate::AofFormat::V2 => {
                // Queued-append mode (AOF offload): the marker rides the
                // queue like every other record — writing it straight to
                // the file here would interleave with in-flight
                // positioned writes and corrupt the log.
                self.ensure_mapped()?;
                if let Some(q) = &mut self.queue {
                    q.extend_from_slice(&(frame.len() as u32).to_le_bytes());
                    q.extend_from_slice(&crate::crc32c::crc32c(&frame).to_le_bytes());
                    q.extend_from_slice(&frame);
                    self.queued_seq += 1;
                } else if let Some(m) = &mut self.mapped {
                    crate::record::write_record(m, &frame)?;
                } else if !self.stage_marker(&frame)? {
                    self.file.write_all(&(frame.len() as u32).to_le_bytes())?;
                    self.file.write_all(&crate::crc32c::crc32c(&frame).to_le_bytes())?;
                    self.file.write_all(&frame)?;
                    owed = self.stage_bypassed().and_then(|()| self.file.take_error());
                }
                // A concurrent rewrite's diff buffer must carry the
                // markers too, or the post-rewrite log would replay the
                // bracketed run as independent commands.
                if let Some(tee) = &mut self.rewrite_tee {
                    crate::record::write_record(tee, &frame)?;
                }
                self.size_bytes = self
                    .size_bytes
                    .saturating_add((crate::record::RECORD_HEADER + frame.len()) as u64);
            }
            // v1 has no envelope, so it cannot express a torn-transaction
            // boundary; a v1 log stays exactly as atomic as it was. The
            // first rewrite upgrades it to v2 and it gains this.
            crate::AofFormat::V1 => {}
        }
        owed
    }

    /// Open a group-commit window (no-op unless the policy is `Always`):
    /// subsequent `append`s buffer instead of fsyncing per command, and
    /// the run is bracketed by transaction markers so replay applies it
    /// all-or-nothing. Pair with [`Self::end_group`] **before** sending
    /// the batch's replies.
    #[inline]
    pub fn begin_group(&mut self) {
        self.begin_fsync_window();
        self.in_txn = self.append_marker(Self::TXN_BEGIN).is_ok();
    }

    /// Open ONLY the group-fsync half of the window: `Fsync::Always`
    /// appends buffer until [`Self::end_group`] fsyncs once — no
    /// transaction markers. This is the reactor-batch bracket: a
    /// pipelined read batch is not a transaction (Redis pipelining is
    /// explicitly non-atomic), so bracketing it with BEGIN/COMMIT
    /// records over-promised at ~65 B per single-command batch — the
    /// dominant shape for every non-pipelining client. Real atomic
    /// units (embedded `atomic()`, EXEC) call [`Self::begin_group`].
    #[inline]
    pub fn begin_fsync_window(&mut self) {
        if matches!(self.fsync, Fsync::Always) {
            self.deferred = true;
        }
    }

    /// Close the group-commit window: one `flush()+sync_data()` for the
    /// whole batch (if anything was buffered), then resume per-command
    /// fsync. Must be called before the batch's replies leave the shard.
    ///
    /// # Errors
    ///
    /// Returns the I/O error from writing the commit marker, or from the
    /// flush and fsync that close the window.
    #[inline]
    pub fn end_group(&mut self) -> io::Result<()> {
        // Commit marker BEFORE the sync: replay treats a transaction as
        // committed only once this record is present and intact, so it
        // must be inside the same durable run as the frames it closes.
        // Still inside the transaction while its marker is written: a drain
        // the marker forces then sends the marker to the file after the
        // records it closes, never alone into the ring.
        if self.in_txn {
            self.append_marker(Self::TXN_COMMIT)?;
            self.in_txn = false;
            self.stage_txn_closed();
        }
        if self.deferred {
            self.deferred = false;
            // Queued bytes are in the driver's chunk — syncing the file
            // here would durabilize nothing. Leave `dirty` set; the ring
            // fsync is the durability point for queued appends.
            if self.dirty && self.queue.is_none() {
                self.file.flush()?;
                self.file.get_ref().sync_data()?;
                self.dirty = false;
                self.last_sync = Instant::now();
            }
        }
        Ok(())
    }

    /// Close a window opened by [`Self::begin_fsync_window`] without the
    /// fsync: what was appended in it stays unsynced until
    /// [`Self::sync_now`] or the next fsync of the file. For a caller that
    /// spreads one batch over several lock holds and fsyncs once at the
    /// end; appends after this fsync per command again.
    ///
    /// ```
    /// use kevy_persist::{Aof, Argv, Fsync};
    ///
    /// let dir = kevy_tmpdir::TmpDir::new("aof-window-doc");
    /// let mut aof = Aof::open(&dir.path().join("a.aof"), Fsync::Always)?;
    /// let set = Argv::from(vec![b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()]);
    /// aof.begin_fsync_window();
    /// aof.append(&set)?;
    /// aof.close_fsync_window();
    /// assert!(aof.unsynced());
    /// aof.sync_now()?;
    /// assert!(!aof.unsynced());
    /// aof.begin_fsync_window();
    /// aof.append(&set)?;
    /// aof.close_fsync_window();
    /// aof.append(&set)?; // outside a window: its fsync covers both
    /// assert!(!aof.unsynced());
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[inline]
    pub fn close_fsync_window(&mut self) {
        self.deferred = false;
    }

    /// Whether this log holds appends it has not fsynced yet: under
    /// `Fsync::Always`, those made inside a window; under the other
    /// policies, any made since the last sync. See
    /// [`Self::close_fsync_window`].
    #[inline]
    pub fn unsynced(&self) -> bool {
        self.dirty
    }

    /// Stage an enveloped marker frame; `false` when it goes to the file.
    fn stage_marker(&mut self, frame: &[u8]) -> io::Result<bool> {
        let crc = crate::crc32c::crc32c(frame);
        self.stage_record(crate::record::RECORD_HEADER + frame.len(), |slot| {
            slot[..4].copy_from_slice(&(frame.len() as u32).to_le_bytes());
            slot[4..8].copy_from_slice(&crc.to_le_bytes());
            slot[8..].copy_from_slice(frame);
        })
    }
}
