//! `MULTI` / `EXEC` / `DISCARD` — Redis transactions, with optional
//! `WATCH`-driven optimistic concurrency.
//!
//! Wire flow (Remote): client sends `MULTI` → server `+OK`; client sends
//! each queued command → server `+QUEUED`; client sends `EXEC` → server
//! returns an array of `N` typed replies, one per queued command. When
//! `WATCH` was issued on the same `Connection` before `MULTI` and any
//! watched key was modified between `WATCH` and `EXEC`, the server
//! returns `Nil` (RESP null array) and the transaction aborts.
//!
//! Embedded mode rejects [`Connection::multi`] / [`Connection::watch`]
//! / [`Connection::unwatch`] with [`KevyError::Unsupported`]:
//! kevy-embedded has no MULTI dispatcher, so multi-command atomicity is
//! not available through an embedded `Connection` (a named `mem://` or
//! `file://` store can be shared by several Connections, whose commands
//! interleave). Use kevy-embedded's `Store::atomic` for that.
//!
//! ```
//! use kevy_client::Connection;
//! # mod doc { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/doc_server/kevy.rs")); }
//! # let port = kevy_testnet::free_port();
//! # let _kevy = doc::kevy(port);
//!
//! let mut conn = Connection::connect(&format!("kevy://localhost:{port}"))?;
//! conn.watch(&[b"counter"])?;
//! let mut txn = conn.multi()?;
//! txn.incr(b"counter")?
//!    .set(b"a", b"1")?;
//! match txn.exec_watched()? {
//!     Some(replies) => assert_eq!(replies.len(), 2),
//!     None => { /* watched key changed — retry */ }
//! }
//! # Ok::<(), kevy_client::KevyError>(())
//! ```
//!
//! [`Transaction::exec`] returns the raw [`kevy_resp::Reply`] per queued
//! command; [`Transaction::exec_typed`] returns a [`TransactionReplies`]
//! cursor with typed extractors (`next_int`, `next_bulk`, …) instead.

// Best effort. What matters is reported by the path that owns the
// outcome — the next read, the next tick, the returned value — and
// this call is the notification, not the result.
#![expect(
    clippy::let_underscore_must_use,
    reason = "best effort, with the real outcome reported elsewhere"
)]

use crate::{KevyError, KevyResult};

use kevy_resp::Reply;
use kevy_resp_client::RespClient;

use crate::{Connection, string, unexpected, vec2, vec3};

mod builders;

/// One in-flight `MULTI` block over a `Remote` connection.
///
/// Drop without calling [`Self::exec`] / [`Self::exec_watched`] /
/// [`Self::discard`] sends an implicit `DISCARD` so the underlying
/// socket isn't left in MULTI mode.
///
#[doc = include_str!("transaction_docs/transaction.md")]
pub struct Transaction<'a> {
    client: &'a mut RespClient,
    /// `false` after `exec`/`exec_watched`/`discard` consumed the txn —
    /// suppresses the implicit-DISCARD in Drop.
    live: bool,
}

impl std::fmt::Debug for Transaction<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transaction").field("live", &self.live).finish_non_exhaustive()
    }
}

impl Connection {
    /// Start a `MULTI` block. Embedded backend returns
    /// [`KevyError::Unsupported`].
    ///
    /// # Errors
    ///
    /// Returns [`KevyError::Unsupported`] on the embedded backend, and the
    /// errors listed on [`Transaction`] for `MULTI`.
    pub fn multi(&mut self) -> KevyResult<Transaction<'_>> {
        match self {
            Self::Embedded(_) => Err(KevyError::Unsupported(
                "MULTI/EXEC is not implemented for the embedded backend; \
                 call Connection methods directly (each is atomic on its own lock)"
                    .into(),
            )),
            Self::Remote(client) => match client.request(&[b"MULTI".to_vec()])? {
                Reply::Simple(s) if s == b"OK" => Ok(Transaction { client, live: true }),
                Reply::Error(e) => Err(KevyError::Protocol(string(e))),
                other => Err(unexpected(other)),
            },
        }
    }

    /// `WATCH key [key ...]` — mark keys for optimistic concurrency.
    /// The next [`multi`](Self::multi) on this connection will abort
    /// (EXEC returns Nil) if any watched key was modified between
    /// this call and EXEC. Remote-only.
    ///
    /// Redis requires WATCH to come **before** MULTI. Repeated
    /// `watch` calls accumulate — the abort triggers on any of the
    /// watched keys changing.
    ///
    /// # Errors
    ///
    /// Returns [`KevyError::InvalidInput`] when `keys` is empty,
    /// [`KevyError::Unsupported`] on the embedded backend, and the errors
    /// listed on [`Transaction`].
    pub fn watch(&mut self, keys: &[&[u8]]) -> KevyResult<()> {
        if keys.is_empty() {
            return Err(KevyError::InvalidInput("WATCH needs at least one key".into()));
        }
        match self {
            Self::Embedded(_) => Err(KevyError::Unsupported(
                "WATCH is a transaction primitive; embedded backend has no MULTI".into(),
            )),
            Self::Remote(c) => {
                let mut args = Vec::with_capacity(keys.len() + 1);
                args.push(b"WATCH".to_vec());
                args.extend(keys.iter().map(|k| k.to_vec()));
                match c.request(&args)? {
                    Reply::Simple(s) if s == b"OK" => Ok(()),
                    Reply::Error(e) => Err(KevyError::Protocol(string(e))),
                    other => Err(unexpected(other)),
                }
            }
        }
    }

    /// `UNWATCH` — drop every WATCH set on this connection without
    /// running a transaction. Remote-only.
    ///
    /// # Errors
    ///
    /// Returns [`KevyError::Unsupported`] on the embedded backend, and the
    /// errors listed on [`Transaction`].
    pub fn unwatch(&mut self) -> KevyResult<()> {
        match self {
            Self::Embedded(_) => Err(KevyError::Unsupported(
                "UNWATCH is a transaction primitive; embedded backend has no MULTI".into(),
            )),
            Self::Remote(c) => match c.request(&[b"UNWATCH".to_vec()])? {
                Reply::Simple(s) if s == b"OK" => Ok(()),
                Reply::Error(e) => Err(KevyError::Protocol(string(e))),
                other => Err(unexpected(other)),
            },
        }
    }
}

impl Transaction<'_> {
    /// Queue one command — verb + args as raw byte slices. The server
    /// replies `+QUEUED` synchronously; an error reply comes back as
    /// [`KevyError::Protocol`].
    ///
    /// # Errors
    ///
    /// Returns [`KevyError::InvalidInput`] when `parts` is empty, and the errors
    /// listed on [`Transaction`], including the server's refusal to queue.
    pub fn queue(&mut self, parts: &[&[u8]]) -> KevyResult<()> {
        if parts.is_empty() {
            return Err(KevyError::InvalidInput("Transaction::queue needs at least a verb".into()));
        }
        let argv: Vec<Vec<u8>> = parts.iter().map(|p| p.to_vec()).collect();
        self.queue_argv(argv)
    }

    /// `EXEC` — send EXEC, return the per-queued-command reply array.
    /// Consumes the transaction handle.
    ///
    /// When a `WATCH` violation aborts the transaction the server
    /// returns Nil; this method collapses that into an empty `Vec`.
    /// Prefer
    /// [`exec_watched`](Self::exec_watched), which distinguishes
    /// "aborted by WATCH" (returns `None`) from "successful empty
    /// transaction" (returns `Some(vec![])`).
    ///
    /// # Errors
    ///
    /// The errors listed on [`Transaction`], including the server's
    /// `EXECABORT` refusal when a command failed to queue.
    pub fn exec(mut self) -> KevyResult<Vec<Reply>> {
        self.live = false;
        match self.client.request(&[b"EXEC".to_vec()])? {
            Reply::Array(items) => Ok(items),
            Reply::Nil => Ok(Vec::new()),
            Reply::Error(e) => Err(KevyError::Protocol(string(e))),
            other => Err(unexpected(other)),
        }
    }

    /// Like [`exec`](Self::exec) but returns `None` when a `WATCH`
    /// violation aborts the transaction (RESP Nil reply to EXEC).
    /// Use this when you've called [`Connection::watch`] and need to
    /// distinguish an abort from a successfully-empty queue.
    ///
    /// # Errors
    ///
    /// The same as [`Self::exec`].
    pub fn exec_watched(mut self) -> KevyResult<Option<Vec<Reply>>> {
        self.live = false;
        match self.client.request(&[b"EXEC".to_vec()])? {
            Reply::Array(items) => Ok(Some(items)),
            Reply::Nil => Ok(None),
            Reply::Error(e) => Err(KevyError::Protocol(string(e))),
            other => Err(unexpected(other)),
        }
    }

    /// Like [`exec`](Self::exec) but returns a [`TransactionReplies`]
    /// cursor with typed extractors (`next_int`, `next_bulk`, …) so
    /// callers don't hand-match every `Reply` themselves. Aborts with
    /// [`KevyError::Protocol`] ("transaction aborted by WATCH") if
    /// the server replied Nil; use [`exec_watched_typed`](Self::exec_watched_typed)
    /// to distinguish abort from successfully-empty.
    ///
    /// Consumes the handle. The cursor remembers how many replies are
    /// left ([`TransactionReplies::remaining`]) so callers can sanity-
    /// check arity at the end of the read sequence.
    ///
    /// # Errors
    ///
    /// The same as [`Self::exec`], and a `Protocol` error when a `WATCH`
    /// violation aborted the transaction.
    pub fn exec_typed(mut self) -> KevyResult<TransactionReplies> {
        self.live = false;
        match self.client.request(&[b"EXEC".to_vec()])? {
            Reply::Array(items) => Ok(TransactionReplies::new(items)),
            Reply::Nil => Err(KevyError::Protocol("transaction aborted by WATCH".into())),
            Reply::Error(e) => Err(KevyError::Protocol(string(e))),
            other => Err(unexpected(other)),
        }
    }

    /// Like [`exec_watched`](Self::exec_watched) but returns a typed
    /// [`TransactionReplies`] cursor on commit; `None` on WATCH abort.
    ///
    /// # Errors
    ///
    /// The same as [`Self::exec`].
    pub fn exec_watched_typed(mut self) -> KevyResult<Option<TransactionReplies>> {
        self.live = false;
        match self.client.request(&[b"EXEC".to_vec()])? {
            Reply::Array(items) => Ok(Some(TransactionReplies::new(items))),
            Reply::Nil => Ok(None),
            Reply::Error(e) => Err(KevyError::Protocol(string(e))),
            other => Err(unexpected(other)),
        }
    }

    /// `DISCARD` — abandon the queued commands. Consumes the handle.
    ///
    /// # Errors
    ///
    /// The errors listed on [`Transaction`].
    pub fn discard(mut self) -> KevyResult<()> {
        self.live = false;
        match self.client.request(&[b"DISCARD".to_vec()])? {
            Reply::Simple(s) if s == b"OK" => Ok(()),
            Reply::Error(e) => Err(KevyError::Protocol(string(e))),
            other => Err(unexpected(other)),
        }
    }
}

impl Transaction<'_> {
    /// Send one already-materialised argv and parse the `+QUEUED` ack.
    /// Shared back-end for `queue` + every typed builder.
    fn queue_argv(&mut self, argv: Vec<Vec<u8>>) -> KevyResult<()> {
        match self.client.request(&argv)? {
            Reply::Simple(s) if s == b"QUEUED" => Ok(()),
            Reply::Error(e) => Err(KevyError::Protocol(string(e))),
            other => Err(unexpected(other)),
        }
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        // Implicit DISCARD if the caller dropped the handle without
        // exec/exec_watched/discard. Best-effort: ignore any error
        // since we're in Drop.
        if self.live {
            let _ = self.client.request(&[b"DISCARD".to_vec()]);
        }
    }
}

// Typed EXEC reply cursor: callers consume queued replies in order via
// per-typed extractors:
//
//     let mut r = txn.exec_typed()?;
//     let counter: i64       = r.next_int()?;        // INCR
//     let prior:   Option<_> = r.next_bulk()?;       // GET
//     let bulk_m:  Vec<_>    = r.next_array_of_bulks()?;  // MGET
//     r.expect_empty()?;                              // arity gate
//
// A mismatch surfaces KevyError::Protocol with the actual variant in the message
// so debugging doesn't require turning on RESP wire logging. The cursor
// also exposes `raw()` as an escape hatch for verbs the typed helpers
// don't cover (HGETALL → array of bulks; ZRANGE WITHSCORES → mixed
// pairs; etc.).

/// Typed cursor over the per-queued-command replies of a successful
/// `EXEC`. Produced by [`Transaction::exec_typed`] /
/// [`Transaction::exec_watched_typed`]. Each `next_*` consumes one
/// reply; if the variant doesn't match the extractor, a
/// [`KevyError::Protocol`] is returned and the cursor advances
/// regardless (so a downstream `expect_empty` still works correctly).
///
#[doc = include_str!("transaction_docs/transaction_replies.md")]
#[derive(Debug)]
pub struct TransactionReplies {
    iter: std::vec::IntoIter<Reply>,
}

impl TransactionReplies {
    fn new(items: Vec<Reply>) -> Self {
        Self { iter: items.into_iter() }
    }

    /// Number of replies still un-consumed.
    pub fn remaining(&self) -> usize {
        self.iter.len()
    }

    /// Error out if the cursor still has replies — useful at the end of
    /// a typed read sequence to assert the queued-command count matched.
    ///
    /// # Errors
    ///
    /// Returns [`KevyError::Protocol`] naming the count when replies are left.
    pub fn expect_empty(&mut self) -> KevyResult<()> {
        let left = self.remaining();
        if left == 0 {
            Ok(())
        } else {
            Err(KevyError::Protocol(format!(
                "transaction reply cursor has {left} un-consumed replies"
            )))
        }
    }

    /// Pop the next reply as a raw [`Reply`]. Escape hatch for verbs
    /// the typed extractors don't cover.
    ///
    /// # Errors
    ///
    /// Returns [`KevyError::Protocol`] when every reply has been consumed.
    pub fn raw(&mut self) -> KevyResult<Reply> {
        self.iter.next().ok_or_else(|| KevyError::Protocol("exhausted".into()))
    }

    /// Expect `Reply::Simple(b"OK")` — `SET` / `MSET` ack.
    ///
    /// # Errors
    ///
    /// See [`TransactionReplies`]; the reply must be `+OK`.
    pub fn next_ok(&mut self) -> KevyResult<()> {
        match self.raw()? {
            Reply::Simple(s) if s == b"OK" => Ok(()),
            other => Err(mismatch("Simple(OK)", &other)),
        }
    }

    /// Expect `Reply::Simple(b"OK")` OR `Reply::Nil` — `SET key v NX/XX`
    /// returns Nil when the condition is not met.
    ///
    /// # Errors
    ///
    /// See [`TransactionReplies`]; the reply must be `+OK` or nil.
    pub fn next_ok_or_nil(&mut self) -> KevyResult<bool> {
        match self.raw()? {
            Reply::Simple(s) if s == b"OK" => Ok(true),
            Reply::Nil => Ok(false),
            other => Err(mismatch("Simple(OK) or Nil", &other)),
        }
    }

    /// Expect `Reply::Int` — `INCR` / `DEL` / `EXISTS` / `INCRBY`.
    ///
    /// # Errors
    ///
    /// See [`TransactionReplies`]; the reply must be an integer.
    pub fn next_int(&mut self) -> KevyResult<i64> {
        match self.raw()? {
            Reply::Int(n) => Ok(n),
            other => Err(mismatch("Int", &other)),
        }
    }

    /// Expect `Reply::Bulk` (or `Nil` → `None`) — `GET`.
    ///
    /// # Errors
    ///
    /// See [`TransactionReplies`]; the reply must be a bulk string or nil.
    pub fn next_bulk(&mut self) -> KevyResult<Option<Vec<u8>>> {
        match self.raw()? {
            Reply::Bulk(b) => Ok(Some(b)),
            Reply::Nil => Ok(None),
            other => Err(mismatch("Bulk or Nil", &other)),
        }
    }

    /// Expect `Reply::Array` of `Bulk`/`Nil` entries — `MGET`. Returns
    /// `Vec<Option<Vec<u8>>>` in request order.
    ///
    /// # Errors
    ///
    /// See [`TransactionReplies`]; the reply and each element must be a bulk
    /// string or nil.
    pub fn next_array_of_bulks(&mut self) -> KevyResult<Vec<Option<Vec<u8>>>> {
        let items = match self.raw()? {
            Reply::Array(v) => v,
            Reply::Nil => return Ok(Vec::new()),
            other => return Err(mismatch("Array", &other)),
        };
        items
            .into_iter()
            .map(|r| match r {
                Reply::Bulk(b) => Ok(Some(b)),
                Reply::Nil => Ok(None),
                other => Err(mismatch("Array element Bulk/Nil", &other)),
            })
            .collect()
    }

    /// Expect `Reply::Simple` (any payload) — for verbs whose ack isn't
    /// `OK` (e.g. `PING` → `+PONG`).
    ///
    /// # Errors
    ///
    /// See [`TransactionReplies`]; the reply must be a simple string.
    pub fn next_simple(&mut self) -> KevyResult<Vec<u8>> {
        match self.raw()? {
            Reply::Simple(s) => Ok(s),
            other => Err(mismatch("Simple", &other)),
        }
    }
}

fn mismatch(want: &str, got: &Reply) -> KevyError {
    KevyError::Protocol(format!("transaction reply mismatch: expected {want}, got {got:?}"))
}
