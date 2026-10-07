//! Which shards' AOF refuses writes or fsyncs. Written once per change by
//! the shard that saw it; read by the write gate after its cached bit
//! fired, and by INFO.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug)]
pub(crate) struct AofFaults {
    shards: Mutex<Vec<Option<String>>>,
    failing: AtomicUsize,
}

impl AofFaults {
    pub(crate) fn new(nshards: usize) -> Self {
        Self { shards: Mutex::new(vec![None; nshards.max(1)]), failing: AtomicUsize::new(0) }
    }

    pub(crate) fn set(&self, shard: usize, fault: Option<&str>) {
        let mut shards = self.shards.lock().expect("aof faults poisoned");
        if let Some(slot) = shards.get_mut(shard) {
            *slot = fault.map(str::to_owned);
        }
        self.failing.store(shards.iter().filter(|f| f.is_some()).count(), Ordering::Relaxed);
    }

    pub(crate) fn any(&self) -> bool {
        self.failing.load(Ordering::Relaxed) > 0
    }

    /// The reply Redis gives a write, and a PING, while its AOF cannot be
    /// written.
    pub(crate) fn refusal(&self) -> Option<Vec<u8>> {
        if !self.any() {
            return None;
        }
        let shards = self.shards.lock().expect("aof faults poisoned");
        let e = shards.iter().flatten().next()?;
        Some(format!("-MISCONF Errors writing to the AOF file: {e}\r\n").into_bytes())
    }
}
