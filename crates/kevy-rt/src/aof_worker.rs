//! The thread behind the epoll/kqueue AOF writer lane (`aof_writer`): it
//! takes appends and fsyncs in submission order on a cloned O_APPEND
//! handle and reports each outcome back to its shard.

#![expect(
    clippy::let_underscore_must_use,
    reason = "a failed wake only delays the reap to the next poller wakeup"
)]

use std::fs::File;
use std::io::Write;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

use kevy_sys::Waker;

/// How long a shard waits after the file refused a write before it
/// offers the refused bytes again.
pub(crate) const RETRY_AFTER: Duration = Duration::from_millis(100);

pub(crate) enum Job {
    Append(Vec<u8>),
    /// The shard has every refused byte back, in order: write again.
    Resume,
    Fsync {
        covers: u64,
    },
    /// Swap the lane onto a fresh handle (post-rewrite reopen). The
    /// old clone points at the renamed-away inode; dropping it here
    /// keeps that close off the reactor.
    Reopen(File),
}

pub(crate) enum Done {
    Appended,
    Synced {
        covers: u64,
    },
    FsyncFailed(std::io::Error),
    /// Bytes the worker did not write, for the shard to queue again in
    /// front of everything newer: the unwritten part of the append the
    /// file refused (`err` set), then each later append whole until a
    /// `Resume`. `file` counts the reopens before the append was taken,
    /// so bytes meant for a log a swap replaced are told apart.
    Refused {
        rest: Vec<u8>,
        err: Option<std::io::Error>,
        file: u64,
    },
    /// An fsync while refusing: it would cover records not in the file.
    SyncSkipped,
}

/// Worker body, in submission order. A write the file refuses is not
/// retried here: what it did not take goes back to the shard, and so does
/// every later append until the shard sends `Resume`, so the bytes stay in
/// order and a swap never waits on a disk that refuses them.
pub(crate) fn run_worker(
    mut file: File,
    jobs: &Receiver<Job>,
    done: &Sender<Done>,
    waker: &Arc<Waker>,
) {
    let (mut refusing, mut reopens) = (false, 0);
    while let Ok(job) = jobs.recv() {
        let d = match job {
            Job::Append(bytes) if refusing => {
                Done::Refused { rest: bytes, err: None, file: reopens }
            }
            Job::Append(mut bytes) => match write_prefix(&mut file, &bytes) {
                (_, None) => Done::Appended,
                (n, Some(e)) => {
                    refusing = true;
                    bytes.drain(..n);
                    Done::Refused { rest: bytes, err: Some(e), file: reopens }
                }
            },
            Job::Fsync { .. } if refusing => Done::SyncSkipped,
            Job::Fsync { covers } => match file.sync_data() {
                Ok(()) => Done::Synced { covers },
                Err(e) => Done::FsyncFailed(e),
            },
            Job::Resume => {
                refusing = false;
                continue;
            }
            Job::Reopen(f) => {
                (file, refusing) = (f, false);
                reopens += 1;
                continue;
            }
        };
        if done.send(d).is_err() {
            return; // shard gone
        }
        // Best-effort: a failed wake only delays the reap to the next
        // natural poller wakeup.
        let _ = waker.wake();
    }
}

/// Write as much of `bytes` as the file takes: how many it took, and the
/// error that stopped it short.
fn write_prefix(file: &mut File, bytes: &[u8]) -> (usize, Option<std::io::Error>) {
    let mut done = 0;
    while done < bytes.len() {
        match file.write(&bytes[done..]) {
            Ok(0) => return (done, Some(std::io::ErrorKind::WriteZero.into())),
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return (done, Some(e)),
        }
    }
    (done, None)
}
