//! The two ends of a batch: the reactor parsing a connection's commands
//! and dispatching each, and the owning shard prefetching the keys of a
//! batch forwarded to it.

use kevy_resp::parse_command_borrowed;

use crate::Commands;
use crate::message_kinds::DispatchMeta;
use crate::shard::Shard;

/// How many requests ahead of the one running the owner prefetches: far
/// enough that a bucket arrives from memory before its request runs, near
/// enough that the lines in flight fit the core's miss buffers.
pub(crate) const PREFETCH_AHEAD: usize = 4;

/// What [`Shard::dispatch_batch`] saw: how far the parse cursor got,
/// whether it stopped on malformed input, and whether the conn was
/// closed by one of its own commands (QUIT) mid-batch.
pub(crate) struct BatchOutcome {
    pub(crate) consumed: usize,
    pub(crate) protocol_error: bool,
    pub(crate) conn_gone: bool,
}

/// A key's route, worked out a command ahead, and the bytes it is for.
#[derive(Clone, Copy)]
pub(crate) struct RouteHint {
    at: usize,
    len: usize,
    pub(crate) shard: usize,
    pub(crate) hash: Option<u64>,
}

impl BatchOutcome {
    /// Stopped after `consumed` bytes, the connection still there.
    fn at(consumed: usize) -> BatchOutcome {
        BatchOutcome { consumed, protocol_error: false, conn_gone: false }
    }
}

impl RouteHint {
    /// Whether this is the route of exactly `key`: the same bytes of the
    /// same batch buffer, which nothing changes while the batch runs.
    #[inline]
    pub(crate) fn is(&self, key: &[u8]) -> bool {
        self.at == key.as_ptr() as usize && self.len == key.len()
    }
}

/// The next command at the front of `buf`, borrowed in place. An inline
/// command can carry quoted words that are not slices of the input, so it
/// is parsed into `inline` and lent from there.
#[inline]
fn parse_next<'a>(
    buf: &'a [u8],
    inline: &'a mut kevy_resp::Argv,
) -> Result<Option<(kevy_resp::ArgvBorrowed<'a>, usize)>, kevy_resp::ProtocolError> {
    if buf.first().is_some_and(|&b| b != b'*') {
        let parsed = kevy_resp::parse_command_into(buf, inline)?;
        return Ok(parsed.map(|used| (inline.as_borrowed(), used)));
    }
    parse_command_borrowed(buf)
}

impl<C: Commands> Shard<C> {
    /// Parse and dispatch every complete RESP command at the front of
    /// `buf` (the borrowed-argv hot path shared by both reactors). The
    /// caller owns buffer bookkeeping (tail retention) and the AOF
    /// group-commit window around the batch.
    pub(crate) fn dispatch_batch(&mut self, conn_id: u64, buf: &[u8]) -> BatchOutcome {
        let mut off = 0usize;
        // a held conn's input waits whole (see `crate::exec_hold`)
        if self.is_held(conn_id) {
            return BatchOutcome::at(0);
        }
        let mut inline = kevy_resp::Argv::default();
        loop {
            match parse_next(&buf[off..], &mut inline) {
                Ok(Some((argv, consumed))) => {
                    if let Some(key) = argv.get(1) {
                        // slot routing hashes for the slot, not the bucket,
                        // so routing first would only delay the prefetch
                        if self.nshards == 1 || self.cluster.is_some() {
                            self.store.prefetch_for_key(key);
                        } else {
                            self.route_hint = Some(self.prefetch_local(key));
                        }
                    }
                    if self.cold_first(conn_id, &argv) {
                        let outcome = BatchOutcome::at(off);
                        return outcome;
                    }
                    self.handle_command(conn_id, &argv);
                    self.route_hint = None;
                    drop(argv);
                    off += consumed;
                    match crate::conn::conn_at(&mut self.conns, &mut self.conn_slot_hint, conn_id) {
                        None => {
                            return BatchOutcome {
                                consumed: off,
                                protocol_error: false,
                                conn_gone: true,
                            };
                        }
                        Some(c) if c.hold.is_some() => {
                            return BatchOutcome::at(off);
                        }
                        Some(_) => {}
                    }
                }
                Ok(None) => {
                    return BatchOutcome::at(off);
                }
                Err(_) => {
                    return BatchOutcome { consumed: off, protocol_error: true, conn_gone: false };
                }
            }
        }
    }

    /// Whether the command `argv` waits for its key's cold value to be read
    /// first; it then stays in the input (see `crate::cold_wait`).
    #[inline]
    fn cold_first(&mut self, conn_id: u64, argv: &kevy_resp::ArgvBorrowed<'_>) -> bool {
        let waits = self.cold.on && argv.get(1).is_some_and(|key| self.cold_wait(conn_id, key));
        if waits {
            self.route_hint = None;
        }
        waits
    }

    /// Route `key` (a command's argv[1], where nearly every keyed command
    /// has it) and, if this shard owns it, start fetching its bucket. Keys
    /// of other shards are left to their owner, which prefetches its own.
    #[inline(always)]
    fn prefetch_local(&self, key: &[u8]) -> RouteHint {
        let (shard, hash) = self.route_of(key);
        if shard == self.id {
            self.store
                .prefetch_for_hash(hash.unwrap_or_else(|| kevy_hash::KevyHash::kevy_hash(key)));
        }
        RouteHint { at: key.as_ptr() as usize, len: key.len(), shard, hash }
    }

    /// Start fetching the keyspace bucket a forwarded request will probe.
    #[inline]
    pub(crate) fn prefetch_request(&self, argv: &crate::Argv, meta: DispatchMeta) {
        match (meta.key_hash, meta.key_idx) {
            (0, Some(i)) => {
                if let Some(key) = argv.get(usize::from(i)) {
                    self.store.prefetch_for_key(key);
                }
            }
            (0, None) => {}
            (h, _) => self.store.prefetch_for_hash(h),
        }
    }
}
