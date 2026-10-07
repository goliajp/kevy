//! Background-I/O thread: frees heavy values off the reactor cores, the
//! same job valkey's `bio.c` / `lazyfree.c` does.
//!
//! Dropping an overwritten large value (a multi-KB `Value::ArcBulk`, a big
//! collection) can stall in the allocator's `madvise`/`munmap` for tens of
//! microseconds to milliseconds. Deferring the drop on the same thread only
//! batches that cost into a bigger periodic stall; a separate thread takes
//! it off the reactor's CPU budget.
//!
//! - One global thread for the whole `Runtime`, spawned in
//!   [`crate::Runtime::run`] before the shards, so a shard's first
//!   overwrite already has a live consumer.
//! - Each shard installs a clone of the sender on its `Store` via
//!   [`kevy_store::Store::set_bio_drop_sender`]. The store's overwrite
//!   paths collect values for which [`kevy_store::Value::is_heap_heavy`]
//!   is true, and the reactor sends the batch once per loop iteration
//!   (`Store::flush_pending_drops`). On a closed channel the values drop
//!   inline.
//! - Shutdown: once the runtime's sender and every shard's clone are
//!   dropped, the channel closes, `recv()` returns `Err` and the thread
//!   exits. `Runtime::run` joins it, so the process does not exit while a
//!   free is in flight.
//!
//! The thread blocks on `recv()`, so it costs no idle CPU.

use kevy_store::{BioDropSender, Value};
use std::sync::mpsc;
use std::thread;

/// Spawn the global bio thread and return `(sender, join_handle)`.
/// `Runtime::run` holds both: the sender is cloned into every shard's
/// `Store` via [`kevy_store::Store::set_bio_drop_sender`]; the handle
/// is `join()`-ed after the shard threads exit so the process doesn't
/// tear down while a free is still in flight. The channel carries
/// `Vec<Value>`: one batch of heavy values per shard flush, so the
/// per-send cost is paid once per batch.
pub(crate) fn spawn() -> (BioDropSender, thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel::<Vec<Value>>();
    let handle = thread::Builder::new()
        .name("kevy-bio".to_string())
        .spawn(move || {
            // Blocking recv = zero idle CPU. Loop until every Sender
            // clone has been dropped (shards joined + runtime exits),
            // at which point `recv()` returns `Err` and we fall out.
            while let Ok(batch) = rx.recv() {
                // The interesting work is the implicit `Drop` of each
                // Box<Value> as the Vec is consumed (Box → Value →
                // ArcBulk → Box<[u8]> → free). Naming the binding
                // (rather than `drop(batch)` in one shot) keeps the
                // per-item Drop intent legible: we are the off-reactor
                // `free` for every item the shard handed us.
                for boxed in batch {
                    drop(boxed);
                }
            }
        })
        .expect("spawn kevy-bio thread");
    (tx, handle)
}
