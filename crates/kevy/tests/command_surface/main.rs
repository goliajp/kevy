//! Single commands and configuration, over the wire.

#![allow(clippy::unwrap_used, clippy::panic)]

#[path = "../common/mod.rs"]
mod common;

mod advanced_config;
mod cmd_matrix;
mod commands;
mod config_set;
mod geo;
mod hash_ttl_e2e;
mod keyspace_events_sharded;
mod keyspace_notify;
mod maxclients;
mod randomkey_is_random;
mod rename;
mod save_queue;
mod scan_is_incremental;
mod skeleton;
mod spop_is_random;
mod srandmember_repeats;
mod write_classification;
