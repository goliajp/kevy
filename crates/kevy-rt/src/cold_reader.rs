//! Cold reads for a reactor without a ring (epoll, kqueue). A few threads
//! per shard read records for it: the shard hands over where a record is
//! and a buffer to read it into, a thread reads it and hands the buffer
//! back, and wakes the shard if it is parked; the shard stages the bytes
//! and runs the command exactly as the io_uring reactor does with its
//! completions.
//! The threads start with the shard's first cold read, so a server
//! without a cold tier runs none, and only when the process may use more
//! cores than it has shards; otherwise the shard reads synchronously.

use std::fs::File;
use std::mem::ManuallyDrop;
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::fs::FileExt;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use kevy_sys::Waker;

use crate::park_fence::{self, ParkFlag};
use crate::shard::CachePadded;

use crate::Commands;
use crate::shard::Shard;

/// Reads a shard has going at once: enough that a device serving many
/// requests in parallel is kept busy.
const READERS: usize = 4;

struct Job {
    id: u64,
    fd: RawFd,
    offset: u64,
    buf: Vec<u8>,
}

struct Done {
    id: u64,
    buf: Vec<u8>,
    whole: bool,
}

/// One shard's reader threads; they exit when this drops.
pub(crate) struct ColdReader {
    jobs: Sender<Job>,
    done: Receiver<Done>,
}

impl ColdReader {
    fn spawn(
        shard: usize,
        waker: &Arc<Waker>,
        parked: &Arc<CachePadded<ParkFlag>>,
    ) -> std::io::Result<ColdReader> {
        let (jobs, job_rx) = channel::<Job>();
        let (done_tx, done) = channel::<Done>();
        let job_rx = Arc::new(Mutex::new(job_rx));
        for n in 0..READERS {
            let (rx, tx) = (Arc::clone(&job_rx), done_tx.clone());
            let (waker, parked) = (Arc::clone(waker), Arc::clone(parked));
            std::thread::Builder::new()
                .name(format!("kevy-cold-{shard}-{n}"))
                .spawn(move || read_loop(&rx, &tx, &waker, &parked))?;
        }
        Ok(ColdReader { jobs, done })
    }
}

fn read_loop(jobs: &Mutex<Receiver<Job>>, done: &Sender<Done>, waker: &Waker, parked: &ParkFlag) {
    loop {
        let Ok(mut job) = jobs.lock().expect("no reader panics holding the lock").recv() else {
            return; // shard gone
        };
        // SAFETY: the shard keeps the ticket that holds `fd` open until
        // this job's `Done` is taken, and `ManuallyDrop` leaves the
        // closing to that ticket.
        let file = ManuallyDrop::new(unsafe { File::from_raw_fd(job.fd) });
        let whole = file.read_exact_at(&mut job.buf, job.offset).is_ok();
        if done.send(Done { id: job.id, buf: job.buf, whole }).is_err() {
            return;
        }
        // a spinning shard takes the read on its next turn; a parked one
        // looks once more after publishing that it parks (see
        // `crate::park_fence`), so one of the two sees this send
        park_fence::fence_before_wake_scan();
        if park_fence::peer_is_parked(parked) {
            // a failed wake only delays the reap to the park timeout
            let _ = waker.wake();
        }
    }
}

/// Whether the process may run on more cores than it has shards, the
/// count taking CPU affinity and cgroup quotas into account.
pub(crate) fn spare_core(shards: usize) -> bool {
    std::thread::available_parallelism().is_ok_and(|n| n.get() > shards)
}

impl<C: Commands> Shard<C> {
    /// Hand the queued reads to the reader threads, starting them first
    /// if this is the shard's first cold read. If they cannot start, the
    /// reads complete with nothing and their commands read synchronously,
    /// now and from then on; the completions go through the same queue,
    /// so held connections and forwarded batches resume in order.
    fn cold_submit_threaded(&mut self) {
        if self.cold.reader.is_none() && !self.cold.threads_failed {
            match ColdReader::spawn(self.id, &self.waker, &self.parked[self.id]) {
                Ok(r) => self.cold.reader = Some(r),
                Err(e) => {
                    eprintln!("kevy: shard {} cold reader threads failed to start: {e}", self.id);
                    self.cold.threads_failed = true;
                }
            }
        }
        if self.cold.threads_failed {
            for (id, _) in std::mem::take(&mut self.cold.pending) {
                self.cold.done.push((id, None));
            }
            return;
        }
        let reader = self.cold.reader.as_ref().expect("started above");
        for (id, ticket) in std::mem::take(&mut self.cold.pending) {
            let plan = ticket.plan().expect("only tickets with a plan are queued");
            let job = Job { id, fd: plan.fd, offset: plan.offset, buf: vec![0u8; plan.len] };
            reader.jobs.send(job).expect("the reader threads outlive the shard's sender");
            self.cold.inflight.insert(id, (ticket, Vec::new()));
        }
    }

    /// Whether reads are waiting to be run, the threads' finished ones
    /// taken first: the last look before the reactor parks.
    pub(crate) fn cold_ready(&mut self) -> bool {
        if !self.cold.inflight.is_empty() {
            self.cold_reap_threaded();
        }
        self.cold.has_done()
    }

    /// Take the reads the threads finished.
    fn cold_reap_threaded(&mut self) {
        let Some(reader) = &self.cold.reader else { return };
        let mut back = Vec::new();
        while let Ok(d) = reader.done.try_recv() {
            back.push(d);
        }
        for d in back {
            let Some((ticket, _)) = self.cold.inflight.remove(&d.id) else { continue };
            let read = if d.whole { ticket.finish(d.buf).ok() } else { None };
            self.cold.done.push((d.id, read));
        }
    }

    /// The epoll / kqueue reactor's turn at cold reads: take finished
    /// reads, run what waited on them, and hand over new ones.
    pub(crate) fn cold_poll(&mut self) -> std::io::Result<()> {
        if !self.cold.inflight.is_empty() {
            self.cold_reap_threaded();
        }
        if self.cold.has_done() {
            let mut forwarded = false;
            for (id, read) in self.cold_take_done() {
                if id & crate::cold_forward::FWD_READ != 0 {
                    self.cold_fwd_done(id, read);
                    forwarded = true;
                } else if self.cold_release(id, read) {
                    self.run_released_polled(id)?;
                }
            }
            if forwarded {
                self.cold_run_forwarded::<true>()?;
            }
        }
        if self.cold.has_pending() {
            self.cold_submit_threaded();
        }
        Ok(())
    }
}
