//! How an atomic transaction starts, commits and rolls back: shared by
//! `Store::atomic` and `Store::atomic_all_shards`.

use std::sync::RwLockWriteGuard;

use crate::KevyResult;
use crate::ops_atomic_all::{AtomicAllShards, ShardUndoEntry};
use crate::store::{Inner, Store, commit_write};

impl<'a> AtomicAllShards<'a> {
    /// A transaction over `guards`: every shard's lock, or only shard
    /// 0's when the store has one shard.
    pub(crate) fn new(store: &Store, guards: Vec<RwLockWriteGuard<'a, Inner>>) -> Self {
        #[cfg(not(feature = "index"))]
        let _ = store;
        AtomicAllShards {
            guards,
            log: Vec::new(),
            undo: Vec::new(),
            touched: std::collections::HashSet::new(),
            unreadable: false,
            #[cfg(feature = "index")]
            indexes: std::sync::Arc::clone(&store.indexes),
        }
    }

    /// End the transaction with the closure's `outcome`: commit its
    /// frames on `Ok`, undo its writes on `Err`.
    pub(crate) fn finish<R>(mut self, outcome: KevyResult<R>) -> KevyResult<R> {
        let log = std::mem::take(&mut self.log);
        let undo = std::mem::take(&mut self.undo);
        let outcome = match outcome {
            Ok(_) if self.unreadable => {
                Err(crate::store::store_err(kevy_store::StoreError::ColdUnreadable))
            }
            outcome => outcome,
        };
        match outcome {
            Ok(r) => {
                commit_group_all(&mut self.guards, log)?;
                Ok(r)
            }
            Err(e) => {
                rollback_all(&mut self.guards, undo);
                Err(e)
            }
        }
    }
}

/// Undo a rejected cross-shard transaction. See `Store::atomic`; reverse
/// order so a key touched more than once lands on its earliest state.
fn rollback_all(guards: &mut [RwLockWriteGuard<'_, Inner>], undo: Vec<ShardUndoEntry>) {
    for (idx, key, prior) in undo.into_iter().rev() {
        let g = &mut guards[idx];
        match prior {
            Some((value, ttl_ms)) => g.store.put_with_deadline(key, value, ttl_ms),
            None => {
                let k: &[u8] = &key;
                g.store.del(&[k]);
            }
        }
    }
}

/// Bracket and group-commit each shard's queued frames. The brackets make
/// replay all-or-nothing at any size; the group makes `Fsync::Always`
/// cost one sync per shard instead of one per frame.
fn commit_group_all(
    guards: &mut [RwLockWriteGuard<'_, Inner>],
    log: Vec<(usize, Vec<Vec<u8>>)>,
) -> KevyResult<()> {
    // only the shards the transaction wrote open a group: an empty group
    // on another shard would still cost its sync
    let mut wrote = vec![false; guards.len()];
    for (idx, _) in &log {
        wrote[*idx] = true;
    }
    #[cfg(feature = "persist")]
    for (g, _) in guards.iter_mut().zip(&wrote).filter(|(_, w)| **w) {
        if let Some(aof) = g.aof.as_mut() {
            aof.begin_group();
        }
    }
    let mut commit = Ok(());
    for (idx, parts) in log {
        let g = &mut guards[idx];
        let refs: Vec<&[u8]> = parts.iter().map(|v| v.as_slice()).collect();
        commit = commit_write(g, &refs);
        if commit.is_err() {
            break;
        }
    }
    #[cfg(feature = "persist")]
    for (g, _) in guards.iter_mut().zip(&wrote).filter(|(_, w)| **w) {
        if let Some(aof) = g.aof.as_mut() {
            let synced = aof.end_group().map_err(crate::KevyError::from);
            if commit.is_ok() {
                commit = synced;
            }
        }
    }
    commit
}
