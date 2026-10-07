//! kevy-cli's redis-cli: everything `redis-cli [options] [command]` does.
//!
//! Acceptance is `bench/cligate.py`: every case runs redis-cli and kevy-cli
//! against the same server and compares the bytes; where kevy-cli differs on
//! purpose, `bench/cligate/deviations.txt` says where and why.

mod cluster;
mod cnum;
pub(crate) mod conn;
mod docs;
mod edit;
mod fmt_flat;
mod fmt_json;
pub(crate) mod fmt_tty;
pub(crate) mod format;
mod help;
mod hint_modes;
mod input;
mod ldb;
mod modes;
mod oneshot;
pub(crate) mod opts;
mod opts_modes;
mod opts_parse;
mod prompt;
mod rds;
mod redirect;
mod repl;
mod repr;
mod send;
pub(crate) mod session;
mod splitargs;
pub(crate) mod uri;

mod entry;

pub use entry::run;
