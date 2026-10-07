//! kevy-cluster-rw — read/write-split cluster client for kevy.
//!
//! Splits each client command between a **primary** connection (for
//! writes — keyspace-mutating verbs) and a fleet of **replica**
//! connections (for reads — round-robin across them, fallback to the
//! primary when no replica is configured). A per-command
//! [`ReadConsistency`] sends a read to the primary for callers that need
//! fresh data.
//!
//! Topology model: the operator supplies the primary address + a list of
//! replica addresses to [`ReadWriteClient::connect`]; the client
//! holds one `RespClient` per node. Server-side classification is
//! intentionally not consulted (no implicit `CLUSTER SLOTS` walk);
//! this keeps the client correct under both `[cluster] enabled` and
//! standalone deployments.
//!
//! Per-command read/write classification lives in [`is_write_verb`],
//! which reads the write column of `kevy_resp::ops_table` — the table
//! the server's own classification is held to.
//!
#![doc = include_str!("rw_docs/crate_example.md")]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod consistency;
mod routing;
pub use routing::is_write_verb;
use routing::{ascii_upper, cache_key, pin_after};

use std::collections::HashMap;
use std::io;

use kevy_resp::Reply;
use kevy_resp_client::RespClient;

pub use consistency::ReadConsistency;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

const _: () = {
    const fn send_sync<T: Send + Sync>() {}
    send_sync::<ReadWriteClient>();
    send_sync::<ReadConsistency>();
};

/// Read/write-split cluster client. Owns one `RespClient` to the
/// primary node + one per replica node. Round-robins reads across
/// the replica fleet (fallback to primary on empty fleet or
/// [`ReadConsistency::Primary`]).
///
/// ```
/// use kevy_cluster_rw::ReadWriteClient;
/// use kevy_resp::Reply;
/// # struct Node(u16, std::sync::Arc<std::sync::atomic::AtomicBool>, std::path::PathBuf);
/// # impl Drop for Node { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.2);
/// #     self.1.store(true, std::sync::atomic::Ordering::SeqCst); } }
/// # fn node() -> Node {
/// #     let (port, stop) = (kevy_testnet::free_port(), std::sync::Arc::default());
/// #     let dir = std::env::temp_dir().join(format!("kevy-rw-doc-{}-{port}", std::process::id()));
/// #     std::fs::create_dir_all(&dir).unwrap();
/// #     let (s, d) = (std::sync::Arc::clone(&stop), dir.clone());
/// #     std::thread::spawn(move || kevy_rt::Runtime::builder(kevy::KevyCommands::sharded(1))
/// #         .bind([127, 0, 0, 1], port).shards(1).with_data_dir(d).with_aof(false).run(s));
/// #     kevy_testnet::assert_listening(port, "kevy node");
/// #     Node(port, stop, dir)
/// # }
/// # fn main() -> std::io::Result<()> {
/// // two independent nodes, so the example can see where each command went
/// let (primary, replica) = (node(), node());
/// let mut c = ReadWriteClient::connect(("127.0.0.1", primary.0), &[("127.0.0.1", replica.0)])?;
/// c.request(&[b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()])?; // lands on the primary
/// // a real replica would have caught up; this one never hears of the write
/// assert_eq!(c.request(&[b"GET".to_vec(), b"k".to_vec()])?, Reply::Nil);
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct ReadWriteClient {
    primary: RespClient,
    replicas: Vec<RespClient>,
    /// Wrap-around counter for read load-balancing across replicas.
    rr_counter: usize,
    /// Some node was reached over `kevys://`: a redirect to a node this
    /// client has no key for is refused rather than followed in plaintext.
    encrypted: bool,
    /// Scope writers: `host:port` → live
    /// `RespClient`. Populated on demand when a write returns
    /// `-MISDIRECTED writer is <host:port>` — the client opens a
    /// new connection, caches it, and retries against the named
    /// writer.
    scope_writers: HashMap<String, RespClient>,
    /// Per-key target cache: key bytes → `host:port` of the writer
    /// most recently confirmed by the server. Subsequent writes for
    /// the same key skip the primary round-trip + go straight to
    /// the cached writer. Bounded at 4096 entries; the oldest get
    /// dropped wholesale when exceeded (the cache is rebuilt by
    /// the next `-MISDIRECTED` reply, so we don't need an LRU).
    /// A cached writer that answers `-MISDIRECTED` or `-QUIESCED` is
    /// forgotten and the write goes through the primary again.
    scope_key_targets: HashMap<Vec<u8>, String>,
    /// A WATCH or MULTI took on the primary's connection and has not yet
    /// ended: every command goes there until EXEC, DISCARD, UNWATCH or
    /// RESET.
    pinned: bool,
}

/// Cap for [`ReadWriteClient::scope_key_targets`] before bulk-evict.
const SCOPE_KEY_CACHE_CAP: usize = 4096;

/// Max retries the client attempts after a `-QUIESCED` reply.
/// The waits double from 5 ms and stop growing at 80 ms, so seven of
/// them sum to 5 + 10 + 20 + 40 + 80 + 80 + 80 = 315 ms before the final
/// attempt — enough to ride out a typical KB-sized scope's quiesce window.
const QUIESCE_RETRY_BUDGET: usize = 7;
const QUIESCE_RETRY_MIN_MS: u64 = 5;
const QUIESCE_RETRY_MAX_MS: u64 = 80;

impl ReadWriteClient {
    /// Open one connection to the primary and one per replica.
    ///
    /// `primary` is the address of the kevy node running with
    /// `[replication] role = "primary"` (or `standalone` — both
    /// behave the same from the client's perspective). `replicas`
    /// lists the addresses of kevy nodes running with
    /// `[replication] role = "replica"`; the client assumes they all
    /// share the keyspace of the primary (operator-enforced — kevy
    /// has no automatic discovery).
    ///
    /// ```
    /// use std::net::TcpListener;
    /// use kevy_cluster_rw::ReadWriteClient;
    ///
    /// let l = TcpListener::bind("127.0.0.1:0")?; // stands in for all three nodes
    /// let node = ("127.0.0.1", l.local_addr()?.port());
    /// assert_eq!(ReadWriteClient::connect(node, &[node, node])?.replica_count(), 2);
    /// assert!(ReadWriteClient::connect(node, &[("127.0.0.1", 1)]).is_err(), "a node is down");
    /// # Ok::<(), std::io::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the I/O error from connecting to the primary or to the first
    /// replica that cannot be reached, such as `ConnectionRefused`.
    pub fn connect(primary: (&str, u16), replicas: &[(&str, u16)]) -> io::Result<Self> {
        let primary_conn = RespClient::connect(primary.0, primary.1)?;
        let mut replica_conns = Vec::with_capacity(replicas.len());
        for (host, port) in replicas {
            replica_conns.push(RespClient::connect(host, *port)?);
        }
        Ok(Self {
            primary: primary_conn,
            replicas: replica_conns,
            rr_counter: 0,
            encrypted: false,
            scope_writers: HashMap::new(),
            scope_key_targets: HashMap::new(),
            pinned: false,
        })
    }

    /// [`Self::connect`] by URL, one per node: `kevy://host:port`, or
    /// `kevys://host:port?server_key=<hex>[&client_key_file=<path>]` for a
    /// node's encrypted client port (each node has its own key).
    ///
    /// # Errors
    ///
    /// Returns the error of [`RespClient::connect_url`] for the first URL that
    /// is invalid or whose node cannot be reached or refuses the handshake or
    /// the `SELECT` of its `/db` path.
    #[doc = include_str!("rw_docs/connect_urls.md")]
    pub fn connect_urls(primary: &str, replicas: &[&str]) -> io::Result<Self> {
        let replica_conns =
            replicas.iter().map(|u| RespClient::connect_url(u)).collect::<io::Result<Vec<_>>>()?;
        Ok(Self {
            primary: RespClient::connect_url(primary)?,
            replicas: replica_conns,
            rr_counter: 0,
            encrypted: std::iter::once(&primary).chain(replicas).any(|u| u.starts_with("kevys://")),
            scope_writers: HashMap::new(),
            scope_key_targets: HashMap::new(),
            pinned: false,
        })
    }

    /// Number of replica connections.
    ///
    /// ```
    /// # let l = std::net::TcpListener::bind("127.0.0.1:0")?;
    /// # let port = l.local_addr()?.port();
    /// use kevy_cluster_rw::ReadWriteClient;
    ///
    /// // no replicas: every read falls back to the primary
    /// let c = ReadWriteClient::connect(("127.0.0.1", port), &[])?;
    /// assert_eq!(c.replica_count(), 0);
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn replica_count(&self) -> usize {
        self.replicas.len()
    }

    /// Route a write command (or any command that must hit the
    /// primary) to the primary connection. If the server replies
    /// `-MISDIRECTED writer is <host:port>` (scoped
    /// multi-writer), the client transparently opens a connection
    /// to the named writer (caching it), caches the key→writer
    /// mapping for later writes on the same key, and retries
    /// **once**; a second `-MISDIRECTED` from the retry comes back as
    /// `Ok(Reply::Error(..))`. On `-QUIESCED migrating to …` (a scope
    /// moving between writers) the client backs off and retries the
    /// same writer a bounded number of times, then returns the last
    /// reply.
    ///
    /// ```
    /// use kevy_cluster_rw::{ReadConsistency, ReadWriteClient};
    /// # struct Node(u16, std::sync::Arc<std::sync::atomic::AtomicBool>, std::path::PathBuf);
    /// # impl Drop for Node { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.2);
    /// #     self.1.store(true, std::sync::atomic::Ordering::SeqCst); } }
    /// # fn node() -> Node {
    /// #     let (port, stop) = (kevy_testnet::free_port(), std::sync::Arc::default());
    /// #     let dir = std::env::temp_dir().join(format!("kevy-rw-doc-{}-{port}", std::process::id()));
    /// #     std::fs::create_dir_all(&dir).unwrap();
    /// #     let (s, d) = (std::sync::Arc::clone(&stop), dir.clone());
    /// #     std::thread::spawn(move || kevy_rt::Runtime::builder(kevy::KevyCommands::sharded(1))
    /// #         .bind([127, 0, 0, 1], port).shards(1).with_data_dir(d).with_aof(false).run(s));
    /// #     kevy_testnet::assert_listening(port, "kevy node");
    /// #     Node(port, stop, dir)
    /// # }
    /// # fn main() -> std::io::Result<()> {
    /// let (primary, replica) = (node(), node());
    /// let mut c = ReadWriteClient::connect(("127.0.0.1", primary.0), &[("127.0.0.1", replica.0)])?;
    /// // INCR is a write, but the explicit call routes any command to the primary
    /// let incr = [b"INCR".to_vec(), b"hits".to_vec()];
    /// assert_eq!(c.request_write(&incr)?, kevy_resp::Reply::Int(1));
    /// let get = [b"GET".to_vec(), b"hits".to_vec()];
    /// assert_eq!(c.request_read(&get, ReadConsistency::Primary)?, kevy_resp::Reply::Bulk(b"1".to_vec()));
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the I/O error of the connection that carried the command (the
    /// primary, or the writer a `MISDIRECTED` reply named), including
    /// `UnexpectedEof` when it closes and `InvalidData` for a malformed reply.
    /// For a `MISDIRECTED` reply it also returns the error from connecting to
    /// the named writer, `InvalidData` when the target is not `host:port`, and
    /// `PermissionDenied` on an encrypted client, which has no key for that
    /// writer. A server error reply is `Ok(Reply::Error(..))`.
    pub fn request_write(&mut self, args: &[Vec<u8>]) -> io::Result<Reply> {
        if self.pinned {
            return self.request_pinned(args);
        }
        // Fast path: a prior MISDIRECTED for this key cached its
        // writer's address — skip the primary round-trip.
        if let Some(key) = cache_key(args)
            && let Some(addr) = self.scope_key_targets.get(key).cloned()
        {
            let reply = self.request_via_writer(&addr, args)?;
            if parse_misdirected(&reply).is_none() && parse_quiesced(&reply).is_none() {
                return Ok(reply);
            }
            // the scope moved on since: forget it and ask the primary
            self.scope_key_targets.remove(key);
        }
        self.request_write_with_quiesce_retry(args)
    }

    /// Send `args` on the primary's connection, which holds a watch or a
    /// transaction, and track whether it still does.
    fn request_pinned(&mut self, args: &[Vec<u8>]) -> io::Result<Reply> {
        let reply = self.primary.request(args)?;
        let mut buf = [0u8; 32];
        if let Some(verb) = args.first()
            && let Some(pinned) = pin_after(ascii_upper(verb, &mut buf), &reply)
        {
            self.pinned = pinned;
        }
        Ok(reply)
    }

    /// Send `args` to the primary; on `-QUIESCED`, back off
    /// and retry up to `QUIESCE_RETRY_BUDGET` times against the same
    /// primary. The migration is in-flight; the cluster member that
    /// answered will start returning `-MISDIRECTED` once the
    /// migration commits, and the client follows via the existing
    /// MISDIRECTED branch. Surfaces the final `-QUIESCED` reply as
    /// a regular `Reply::Error` after exhausting retries — the
    /// caller decides whether to back off further or fail.
    fn request_write_with_quiesce_retry(&mut self, args: &[Vec<u8>]) -> io::Result<Reply> {
        let mut backoff = std::time::Duration::from_millis(QUIESCE_RETRY_MIN_MS);
        for _ in 0..QUIESCE_RETRY_BUDGET {
            let reply = self.primary.request(args)?;
            if let Some(target_addr) = parse_misdirected(&reply) {
                if let Some(key) = cache_key(args) {
                    self.remember_key_target(key, &target_addr);
                }
                return self.request_via_writer(&target_addr, args);
            }
            if parse_quiesced(&reply).is_some() {
                // Migration in flight — back off and retry. Do NOT
                // cache the QUIESCED `<to-addr>`: the migration may
                // abort and the original writer would resume.
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(std::time::Duration::from_millis(QUIESCE_RETRY_MAX_MS));
                continue;
            }
            return Ok(reply);
        }
        // Exhausted the retry budget. Final attempt; whatever it
        // returns (likely another -QUIESCED) bubbles to the caller.
        self.primary.request(args)
    }

    /// Open + cache a connection to `addr` (`"host:port"`) and send
    /// `args`. A second `-MISDIRECTED` from this hop is **not**
    /// followed — the client would be in a redirect loop and the
    /// caller deserves to see the error rather than burn round-trips.
    fn request_via_writer(&mut self, addr: &str, args: &[Vec<u8>]) -> io::Result<Reply> {
        if !self.scope_writers.contains_key(addr) {
            if self.encrypted {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("MISDIRECTED to {addr}, which this encrypted client has no key for"),
                ));
            }
            let (host, port) = split_host_port(addr).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("server returned MISDIRECTED with malformed target {addr:?}"),
                )
            })?;
            let conn = RespClient::connect(host, port)?;
            self.scope_writers.insert(addr.to_string(), conn);
        }
        let conn = self.scope_writers.get_mut(addr).expect("just inserted above");
        conn.request(args)
    }

    fn remember_key_target(&mut self, key: &[u8], addr: &str) {
        if self.scope_key_targets.len() >= SCOPE_KEY_CACHE_CAP {
            // Bulk-evict — next MISDIRECTED will reseed. The
            // cache is an optimisation; correctness still holds.
            self.scope_key_targets.clear();
        }
        self.scope_key_targets.insert(key.to_vec(), addr.to_string());
    }

    /// Route a read command to a replica (round-robin); fallback to
    /// the primary when no replica is configured or when `consistency`
    /// is [`ReadConsistency::Primary`].
    ///
    /// # Errors
    ///
    /// Returns the I/O error of the connection that carried the command,
    /// including `UnexpectedEof` when it closes and `InvalidData` for a
    /// malformed reply. A server error reply is `Ok(Reply::Error(..))`.
    #[doc = include_str!("rw_docs/request_read.md")]
    pub fn request_read(
        &mut self,
        args: &[Vec<u8>],
        consistency: ReadConsistency,
    ) -> io::Result<Reply> {
        if self.pinned {
            return self.request_pinned(args);
        }
        if matches!(consistency, ReadConsistency::Primary) || self.replicas.is_empty() {
            return self.primary.request(args);
        }
        let idx = self.rr_counter % self.replicas.len();
        self.rr_counter = self.rr_counter.wrapping_add(1);
        self.replicas[idx].request(args)
    }

    /// Auto-routed command. Classifies `args[0]` via [`is_write_verb`]
    /// and dispatches to either [`Self::request_write`] or
    /// [`Self::request_read`] ([`ReadConsistency::Eventual`]). Convenience for
    /// callers that don't want to make the read/write decision
    /// explicit. Between a WATCH or MULTI and the EXEC, DISCARD, UNWATCH
    /// or RESET that ends it, every command (reads included, here and in
    /// the explicit calls) goes to the primary, whose connection holds the
    /// watch or the queued transaction.
    ///
    /// ```
    /// use kevy_cluster_rw::ReadWriteClient;
    /// use kevy_resp::Reply;
    /// # struct Node(u16, std::sync::Arc<std::sync::atomic::AtomicBool>, std::path::PathBuf);
    /// # impl Drop for Node { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.2);
    /// #     self.1.store(true, std::sync::atomic::Ordering::SeqCst); } }
    /// # fn node() -> Node {
    /// #     let (port, stop) = (kevy_testnet::free_port(), std::sync::Arc::default());
    /// #     let dir = std::env::temp_dir().join(format!("kevy-rw-doc-{}-{port}", std::process::id()));
    /// #     std::fs::create_dir_all(&dir).unwrap();
    /// #     let (s, d) = (std::sync::Arc::clone(&stop), dir.clone());
    /// #     std::thread::spawn(move || kevy_rt::Runtime::builder(kevy::KevyCommands::sharded(1))
    /// #         .bind([127, 0, 0, 1], port).shards(1).with_data_dir(d).with_aof(false).run(s));
    /// #     kevy_testnet::assert_listening(port, "kevy node");
    /// #     Node(port, stop, dir)
    /// # }
    /// # fn main() -> std::io::Result<()> {
    /// let (primary, replica) = (node(), node());
    /// let mut c = ReadWriteClient::connect(("127.0.0.1", primary.0), &[("127.0.0.1", replica.0)])?;
    /// let argv = |parts: &[&str]| parts.iter().map(|p| p.as_bytes().to_vec()).collect::<Vec<_>>();
    /// // RPUSH is a write verb: the primary gets it
    /// assert_eq!(c.request(&argv(&["RPUSH", "q", "a", "b"]))?, Reply::Int(2));
    /// // LLEN is a read: served by the replica, which (unreplicated here) has no list
    /// assert_eq!(c.request(&argv(&["LLEN", "q"]))?, Reply::Int(0));
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// The errors of [`Self::request_write`] or [`Self::request_read`],
    /// whichever the command is routed to.
    pub fn request(&mut self, args: &[Vec<u8>]) -> io::Result<Reply> {
        let Some(verb) = args.first() else {
            return self.primary.request(args);
        };
        let mut buf = [0u8; 32];
        if self.pinned || matches!(ascii_upper(verb, &mut buf), b"WATCH" | b"MULTI") {
            return self.request_pinned(args);
        }
        if is_write_verb(verb) {
            self.request_write(args)
        } else {
            self.request_read(args, ReadConsistency::Eventual)
        }
    }
}

/// Detect a `-MISDIRECTED writer is <host:port>` reply and
/// extract the host-port target. `None` for any other Reply (incl.
/// non-MISDIRECTED `-ERR ...` strings) — caller propagates those
/// unchanged.
fn parse_misdirected(reply: &Reply) -> Option<String> {
    let Reply::Error(bytes) = reply else { return None };
    const PREFIX: &[u8] = b"MISDIRECTED writer is ";
    if !bytes.starts_with(PREFIX) {
        return None;
    }
    let addr = std::str::from_utf8(&bytes[PREFIX.len()..]).ok()?;
    let addr = addr.trim_end_matches(['\r', '\n']);
    if addr.is_empty() {
        return None;
    }
    Some(addr.to_string())
}

/// Detect a `-QUIESCED migrating to <host:port>` reply and
/// extract the target. Same shape rationale as
/// [`parse_misdirected`]; clients use this to know "back off + retry
/// against the original writer until the migration commits".
fn parse_quiesced(reply: &Reply) -> Option<String> {
    let Reply::Error(bytes) = reply else { return None };
    const PREFIX: &[u8] = b"QUIESCED migrating to ";
    if !bytes.starts_with(PREFIX) {
        return None;
    }
    let addr = std::str::from_utf8(&bytes[PREFIX.len()..]).ok()?;
    let addr = addr.trim_end_matches(['\r', '\n']);
    if addr.is_empty() {
        return None;
    }
    Some(addr.to_string())
}

/// Parse `"host:port"`. Rejects empty host or non-u16 port.
fn split_host_port(addr: &str) -> Option<(&str, u16)> {
    let colon = addr.rfind(':')?;
    let host = &addr[..colon];
    if host.is_empty() {
        return None;
    }
    let port: u16 = addr[colon + 1..].parse().ok()?;
    Some((host, port))
}

#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;
