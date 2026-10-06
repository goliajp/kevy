//! How redis-cli turns a line into arguments: Redis's own `sdssplitargs`,
//! which kevy-resp implements once for the server's inline commands and
//! for this CLI.

pub(crate) use kevy_resp::split_args;
