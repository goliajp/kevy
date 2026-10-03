//! The script cache every shard shares: `SCRIPT LOAD` and `EVAL` add to
//! it, `EVALSHA` reads it, and a script compiled on any shard can run on
//! every other.
//!
//! As in Redis, a script `EVAL` brought in is kept only while it is among
//! the 500 most recently used; a script `SCRIPT LOAD` brought in stays
//! until `SCRIPT FLUSH`. Each shard compares two counters with what it
//! saw last to know when to drop its VMs (a flush) or the compiled
//! functions of scripts no longer here (an eviction).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// How many `EVAL` scripts Redis keeps.
const EVAL_KEPT: usize = 500;

#[derive(Debug)]
struct Entry {
    source: Arc<[u8]>,
    /// Brought in by `EVAL` and not since by `SCRIPT LOAD`: may be evicted.
    evictable: bool,
    last_use: AtomicU64,
}

#[derive(Debug, Default)]
struct Scripts {
    map: HashMap<[u8; 20], Entry>,
    evictable: usize,
}

#[derive(Debug, Default)]
pub(crate) struct ScriptCatalog {
    inner: RwLock<Scripts>,
    clock: AtomicU64,
    flushes: AtomicU64,
    evictions: AtomicU64,
}

impl ScriptCatalog {
    // A poisoned lock is taken rather than refused: every write below
    // leaves the map whole, so an unrelated panic must not turn into a
    // dead EVALSHA for the life of the process.
    fn read(&self) -> RwLockReadGuard<'_, Scripts> {
        self.inner.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, Scripts> {
        self.inner.write().unwrap_or_else(PoisonError::into_inner)
    }

    fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed)
    }

    /// The source behind `sha`, marking it used.
    pub(crate) fn get(&self, sha: &[u8; 20]) -> Option<Arc<[u8]>> {
        let scripts = self.read();
        let e = scripts.map.get(sha)?;
        e.last_use.store(self.tick(), Ordering::Relaxed);
        Some(Arc::clone(&e.source))
    }

    pub(crate) fn contains(&self, sha: &[u8; 20]) -> bool {
        self.read().map.contains_key(sha)
    }

    /// A script `EVAL` just compiled: kept, or marked used if it already
    /// was, evicting the least recently used `EVAL` script past 500.
    pub(crate) fn note_eval(&self, sha: [u8; 20], source: &[u8]) {
        if self.get(&sha).is_some() {
            return;
        }
        let mut scripts = self.write();
        if scripts.map.contains_key(&sha) {
            return;
        }
        let last_use = AtomicU64::new(self.tick());
        scripts.map.insert(sha, Entry { source: source.into(), evictable: true, last_use });
        scripts.evictable += 1;
        if scripts.evictable > EVAL_KEPT {
            let oldest = scripts
                .map
                .iter()
                .filter(|(_, e)| e.evictable)
                .min_by_key(|(_, e)| e.last_use.load(Ordering::Relaxed))
                .map(|(k, _)| *k);
            if let Some(k) = oldest {
                scripts.map.remove(&k);
                scripts.evictable -= 1;
                self.evictions.fetch_add(1, Ordering::Release);
            }
        }
    }

    /// A script `SCRIPT LOAD` just compiled: kept until `SCRIPT FLUSH`.
    pub(crate) fn note_load(&self, sha: [u8; 20], source: &[u8]) {
        let mut scripts = self.write();
        let stamp = self.tick();
        match scripts.map.get_mut(&sha) {
            Some(e) => {
                let was = std::mem::replace(&mut e.evictable, false);
                e.last_use.store(stamp, Ordering::Relaxed);
                if was {
                    scripts.evictable -= 1;
                }
            }
            None => {
                let e = Entry {
                    source: source.into(),
                    evictable: false,
                    last_use: AtomicU64::new(stamp),
                };
                scripts.map.insert(sha, e);
            }
        }
    }

    pub(crate) fn flush(&self) {
        *self.write() = Scripts::default();
        self.flushes.fetch_add(1, Ordering::Release);
    }

    /// `(flushes, evictions)` so far, for a shard to compare.
    pub(crate) fn epoch(&self) -> (u64, u64) {
        (self.flushes.load(Ordering::Acquire), self.evictions.load(Ordering::Acquire))
    }

    /// Scripts cached now (`INFO memory`'s `number_of_cached_scripts`).
    pub(crate) fn len(&self) -> usize {
        self.read().map.len()
    }

    /// Scripts evicted since start (`INFO stats`' `evicted_scripts`).
    pub(crate) fn evicted(&self) -> u64 {
        self.evictions.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha(i: u32) -> [u8; 20] {
        let mut s = [0u8; 20];
        s[..4].copy_from_slice(&i.to_be_bytes());
        s
    }

    #[test]
    fn eval_scripts_past_500_go_least_recently_used_first() {
        let c = ScriptCatalog::default();
        c.note_load(sha(9999), b"loaded");
        for i in 0..500 {
            c.note_eval(sha(i), b"s");
        }
        assert!(c.get(&sha(0)).is_some());
        c.note_eval(sha(500), b"s");
        assert!(c.contains(&sha(0)), "used again, so kept");
        assert!(!c.contains(&sha(1)), "least recently used, so evicted");
        assert!(c.contains(&sha(9999)), "SCRIPT LOAD scripts are never evicted");
        assert_eq!((c.len(), c.evicted()), (501, 1));
        assert_eq!(c.epoch(), (0, 1));
    }

    #[test]
    fn a_loaded_eval_script_is_no_longer_evictable() {
        let c = ScriptCatalog::default();
        c.note_eval(sha(0), b"s");
        c.note_load(sha(0), b"s");
        for i in 1..=500 {
            c.note_eval(sha(i), b"s");
        }
        assert!(c.contains(&sha(0)));
        assert_eq!(c.evicted(), 0);
        c.flush();
        assert_eq!((c.len(), c.epoch()), (0, (1, 0)));
    }
}
