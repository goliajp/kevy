//! Test-suite module declarations. `#[path]` is relative to this file, which sits
//! beside every suite it names, so the paths are unchanged.
//!
//! Suites reach shared helpers as `super::tests::tmp_dir` -- `super` is
//! this module, and `tests` is a sibling declared right here.

#[path = "store_tests.rs"]
mod tests;
#[path = "store_tests_atomic.rs"]
mod tests_atomic;
#[path = "store_tests_atomic_all.rs"]
mod tests_atomic_all;
#[cfg(test)]
#[cfg(feature = "index")]
#[path = "store_tests_atomic_index.rs"]
mod tests_atomic_index;
#[path = "store_tests_bitmap.rs"]
mod tests_bitmap;
#[path = "store_tests_bonus.rs"]
mod tests_bonus;
#[cfg(all(feature = "text", feature = "vector"))]
#[path = "store_tests_catalog.rs"]
mod tests_catalog;
#[path = "store_tests_facade.rs"]
mod tests_facade;
#[cfg(feature = "index")]
#[path = "store_tests_index_drain.rs"]
mod tests_index_drain;
#[path = "store_tests_index_paths.rs"]
mod tests_index_paths;
#[path = "store_tests_keyspace.rs"]
mod tests_keyspace;
#[path = "store_tests_more.rs"]
mod tests_more;
#[path = "store_tests_op_table.rs"]
mod tests_op_table;
#[path = "store_tests_p2.rs"]
mod tests_p2;
#[path = "store_tests_p3.rs"]
mod tests_p3;
#[cfg(feature = "persist")]
#[path = "store_tests_pipeline_fsync.rs"]
mod tests_pipeline_fsync;
#[path = "store_tests_reconcile.rs"]
mod tests_reconcile;
#[path = "store_tests_replay_all.rs"]
mod tests_replay_all;
#[path = "store_tests_scan.rs"]
mod tests_scan;
#[path = "store_tests_shard.rs"]
mod tests_shard;
