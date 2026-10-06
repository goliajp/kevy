//! Reading a cold value with the store's lock released. Under the lock a
//! caller takes a [`ColdTicket`] — where the record is, with its file
//! pinned against compaction — drops the lock, reads the record, takes the
//! lock again and stages the bytes. The read the command then makes finds
//! them staged and does not touch the disk. If the key changed in between,
//! its stub no longer names the same record, the staged bytes do not match
//! and the read goes to disk under the lock as it would have anyway.

use std::io;
use std::sync::Arc;

use kevy_vlog::{VlogFile, VlogRef};

use crate::Store;
use crate::value::{ColdRef, Value};

/// Where a cold record is, comparable across a lock release: the stub's
/// location fields, not its probation mark or weight.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Loc {
    offset: u64,
    file_id: u32,
    len: u32,
    type_tag: u8,
}

impl Loc {
    fn of(c: ColdRef) -> Loc {
        Loc { offset: c.offset, file_id: c.file_id, len: c.len, type_tag: c.type_tag }
    }
}

enum Source {
    Vlog(Arc<VlogFile>, VlogRef),
    Seg(Arc<kevy_seg::Seg>),
}

/// A cold value located for reading outside the store's lock; the file it
/// lives in stays readable until the ticket is dropped.
pub struct ColdTicket {
    key: Vec<u8>,
    loc: Loc,
    src: Source,
}

impl std::fmt::Debug for ColdTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ColdTicket").field("key", &self.key).field("loc", &self.loc).finish()
    }
}

/// A cold record read under a [`ColdTicket`], ready to stage.
#[derive(Debug)]
pub struct ColdBytes {
    key: Vec<u8>,
    loc: Loc,
    payload: Vec<u8>,
}

/// The most records staged at once: a batch of forwarded requests stages
/// every cold key it names before it runs.
pub const STAGED_MAX: usize = 64;

/// Bytes staged for the next read of one record.
#[derive(Debug)]
pub(crate) struct Staged {
    key: Vec<u8>,
    loc: Loc,
    payload: Vec<u8>,
}

/// The one positioned read a [`ColdTicket`] needs, for a reader that
/// submits it itself (an io_uring ring): read `len` bytes at `offset` of
/// `fd`, then hand the bytes to [`ColdTicket::finish`]. The descriptor
/// stays open while the ticket lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ColdReadPlan {
    /// The file to read.
    pub fd: std::os::fd::RawFd,
    /// Where the record starts.
    pub offset: u64,
    /// The record's length on disk.
    pub len: usize,
}

impl ColdTicket {
    /// The single read this ticket needs, when it is one: `None` for a
    /// row-segment record, which [`read`](Self::read) reads page by page.
    pub fn plan(&self) -> Option<ColdReadPlan> {
        use std::os::fd::AsRawFd;
        match &self.src {
            Source::Vlog(file, r) => {
                Some(ColdReadPlan { fd: file.as_raw_fd(), offset: r.offset, len: r.disk_len() })
            }
            Source::Seg(_) => None,
        }
    }

    /// The record from the bytes read under [`plan`](Self::plan),
    /// verified and decoded as [`read`](Self::read) would.
    ///
    /// # Errors
    ///
    /// When the image fails its checksum or does not decode, or the
    /// ticket has no plan.
    pub fn finish(self, image: Vec<u8>) -> io::Result<ColdBytes> {
        let Source::Vlog(file, r) = &self.src else {
            return Err(io::Error::other("a segment record has no single read"));
        };
        let (_, frame) = kevy_vlog::verify_image(*r, image)?;
        let payload = file.decompress(&frame)?;
        Ok(ColdBytes { key: self.key, loc: self.loc, payload })
    }

    /// Read the record; the store's lock need not be held.
    ///
    /// # Errors
    ///
    /// When the file read fails or the record does not verify.
    pub fn read(self) -> io::Result<ColdBytes> {
        let payload = match &self.src {
            Source::Vlog(file, r) => file.read(*r)?.1,
            Source::Seg(seg) => seg
                .get(&self.key)
                .map_err(|e| io::Error::other(e.to_string()))?
                .ok_or_else(|| io::Error::other("segment no longer holds the key"))?,
        };
        Ok(ColdBytes { key: self.key, loc: self.loc, payload })
    }
}

impl Store {
    /// The cold value under `key`, located for reading with the lock
    /// released; `None` when the key is absent, expired or hot, or tiering
    /// is off.
    ///
    /// ```
    /// let s = kevy_store::Store::new();
    /// assert!(s.cold_ticket(b"k").is_none(), "nothing is cold without tiering");
    /// ```
    pub fn cold_ticket(&self, key: &[u8]) -> Option<ColdTicket> {
        if !self.cold_backing {
            return None;
        }
        let (uc, cn) = (self.cached_clock, self.cached_ns);
        let live = self.map.get(key).filter(|e| e.expire_at_ns.is_none() || !e.is_expired(uc, cn));
        let Some(Value::Cold(c)) = live.map(|e| &e.value) else {
            return None;
        };
        let src = match c.seg_parts() {
            Some((seq, _)) => Source::Seg(self.segrows.as_ref()?.seg_of(seq)?),
            None => {
                let r = c.vref();
                Source::Vlog(self.tier.as_ref()?.vlog.pin(r.file_id)?, r)
            }
        };
        Some(ColdTicket { key: key.to_vec(), loc: Loc::of(*c), src })
    }

    /// Stage `read` for the next read of its record. At most
    /// [`STAGED_MAX`] records wait at once; staging one more drops the
    /// oldest, whose read then goes to disk as it would have anyway.
    pub fn stage_cold(&mut self, read: ColdBytes) {
        if self.tier_staged.len() == STAGED_MAX {
            self.tier_staged.remove(0);
        }
        self.tier_staged.push(Staged { key: read.key, loc: read.loc, payload: read.payload });
    }

    /// Whether bytes are staged for `key`: its command can run without
    /// waiting for another read.
    pub fn staged_for(&self, key: &[u8]) -> bool {
        self.tier_staged.iter().any(|s| s.key == key)
    }

    /// The staged payload for `key`'s record at `c`, taken. A stage for
    /// `key` naming another record is stale (the key changed after its
    /// ticket) and is dropped.
    pub(crate) fn take_staged(&mut self, key: &[u8], c: ColdRef) -> Option<Vec<u8>> {
        let at = self.tier_staged.iter().position(|s| s.key == key)?;
        // `remove`, not `swap_remove`: the vector stays oldest first, which
        // is what `stage_cold` drops from when it is full
        let s = self.tier_staged.remove(at);
        (s.loc == Loc::of(c)).then_some(s.payload)
    }
}
