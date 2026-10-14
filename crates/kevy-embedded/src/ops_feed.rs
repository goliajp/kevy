//! CDC consumer surface — embedded half.
//! One stream per store: the embedded write path already
//! serializes every shard's mutations through `commit_write`, so the
//! feed is a single `(generation, offset)` stream and
//! [`Store::feed_shards`] reports 1 (server-parity consumer loops work
//! unchanged; they just see one shard).
//!
//! Persistence: with a `data_dir`, the generation contract rides the
//! same `feed-0.gen` / `feed-0.meta` sidecars the server uses (clean
//! close keeps the cursor, crash or FLUSHALL bumps). Without
//! persistence the store's data dies with the process anyway — each
//! open starts a fresh generation-1 stream, which is exactly what the
//! (empty) restored state implies.

use crate::KevyResult;
use std::sync::{Arc, Mutex};

use kevy_replicate::feed::{FeedPosition, FeedRead, FeedSource};

use crate::store::Store;

/// One mutation delivered by [`Store::changes_since`].
///
/// ```
/// use kevy_embedded::{Config, Store};
///
/// let store = Store::open(Config::default().with_feed(0))?;
/// let from = store.changes_tail()?;
/// store.set(b"k", b"v")?;
/// let batch = store.changes_since(from, 10, &[])?;
/// let change = &batch.changes[0];
/// assert_eq!(change.offset, from.offset);
/// assert_eq!(change.argv[0], b"SET");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct Change {
    /// Stream offset (monotonic within a generation).
    ///
    /// ```
    /// use kevy_embedded::{Config, Store};
    ///
    /// let store = Store::open(Config::default().with_feed(0))?;
    /// let from = store.changes_tail()?;
    /// store.set(b"a", b"1")?;
    /// store.set(b"b", b"2")?;
    /// let offsets: Vec<u64> = store.changes_since(from, 10, &[])?.changes.iter().map(|c| c.offset).collect();
    /// assert_eq!(offsets, [from.offset, from.offset + 1]);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub offset: u64,
    /// The applied effect's argv (same frames the AOF / a replica sees).
    ///
    /// ```
    /// use kevy_embedded::{Config, Store};
    ///
    /// let store = Store::open(Config::default().with_feed(0))?;
    /// let from = store.changes_tail()?;
    /// store.hset(b"h", &[(b"f", b"v")])?;
    /// let argv = &store.changes_since(from, 10, &[])?.changes[0].argv;
    /// assert_eq!(argv, &[b"HSET".to_vec(), b"h".to_vec(), b"f".to_vec(), b"v".to_vec()]);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub argv: Vec<Vec<u8>>,
}

impl Change {
    /// A change at `offset` carrying `argv` — what a client decoding a
    /// server's `FEED.READ` reply builds, so both backends hand back
    /// the same type.
    ///
    /// ```
    /// let c = kevy_embedded::Change::new(7, vec![b"DEL".to_vec(), b"k".to_vec()]);
    /// assert_eq!((c.offset, c.argv.len()), (7, 2));
    /// ```
    #[inline]
    pub fn new(offset: u64, argv: Vec<Vec<u8>>) -> Self {
        Self { offset, argv }
    }
}

/// A batch of changes plus the cursor to resume from.
///
/// ```
/// use kevy_embedded::{Config, Store};
///
/// let store = Store::open(Config::default().with_feed(0))?;
/// let from = store.changes_tail()?;
/// store.set(b"k", b"v")?;
/// let batch = store.changes_since(from, 10, &[])?;
/// assert_eq!(batch.changes.len(), 1);
/// assert_eq!(batch.next.offset, from.offset + 1);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct ChangeBatch {
    /// Delivered changes, offset order.
    ///
    /// ```
    /// use kevy_embedded::{Config, Store};
    ///
    /// let store = Store::open(Config::default().with_feed(0))?;
    /// let from = store.changes_tail()?;
    /// store.set(b"a", b"1")?;
    /// store.del(&[b"a"])?;
    /// let batch = store.changes_since(from, 10, &[])?;
    /// let verbs: Vec<&[u8]> = batch.changes.iter().map(|c| &c.argv[0][..]).collect();
    /// assert_eq!(verbs, [&b"SET"[..], b"DEL"]);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub changes: Vec<Change>,
    /// The cursor to pass to the next `changes_since`.
    ///
    /// ```
    /// use kevy_embedded::{Config, Store};
    ///
    /// let store = Store::open(Config::default().with_feed(0))?;
    /// let from = store.changes_tail()?;
    /// store.set(b"a", b"1")?;
    /// store.set(b"b", b"2")?;
    /// let first = store.changes_since(from, 1, &[])?;
    /// // resuming at `next` picks up exactly where the first batch stopped
    /// let rest = store.changes_since(first.next, 10, &[])?;
    /// assert_eq!(rest.changes[0].argv[1], b"b");
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub next: FeedPosition,
}

impl ChangeBatch {
    /// A batch of `changes` resuming at `next` — the decoded form of a
    /// server's `FEED.READ` reply.
    ///
    /// ```
    /// use kevy_embedded::{ChangeBatch, FeedPosition};
    /// let caught_up = ChangeBatch::new(Vec::new(), FeedPosition::new(1, 42));
    /// assert!(caught_up.changes.is_empty());
    /// assert_eq!(caught_up.next.offset, 42);
    /// ```
    #[inline]
    pub fn new(changes: Vec<Change>, next: FeedPosition) -> Self {
        Self { changes, next }
    }
}

/// Why a feed read could not be served.
///
/// ```
/// use kevy_embedded::{Config, FeedError, Store};
///
/// let store = Store::open(Config::default())?;
/// assert_eq!(store.changes_tail(), Err(FeedError::Disabled));
/// assert_eq!(FeedError::Disabled.to_string(), "the store was opened without a change feed");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FeedError {
    /// Cursor unservable (stale generation / evicted offsets): rebuild
    /// from a scan, then resume from `tail`.
    ///
    /// ```
    /// use kevy_embedded::{Config, FeedError, FeedPosition, Store};
    ///
    /// let store = Store::open(Config::default().with_feed(0))?;
    /// let tail = store.changes_tail()?;
    /// let stale = FeedPosition::new(tail.generation - 1, 0); // an older generation
    /// assert_eq!(store.changes_since(stale, 10, &[]), Err(FeedError::Resync { tail }));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    Resync {
        /// The current generation and the offset to resume from.
        ///
        /// ```
        /// use kevy_embedded::{Config, FeedError, FeedPosition, Store};
        ///
        /// let store = Store::open(Config::default().with_feed(0))?;
        /// store.set(b"k", b"v")?;
        /// let Err(FeedError::Resync { tail }) = store.changes_since(FeedPosition::new(0, 0), 10, &[]) else {
        ///     panic!("a generation-0 cursor is stale");
        /// };
        /// // after rebuilding from a scan, reading resumes from `tail`
        /// assert!(store.changes_since(tail, 10, &[])?.changes.is_empty());
        /// # Ok::<(), Box<dyn std::error::Error>>(())
        /// ```
        tail: FeedPosition,
    },
    /// Cursor is ahead of the stream — caller bug.
    ///
    /// ```
    /// use kevy_embedded::{Config, FeedError, FeedPosition, Store};
    ///
    /// let store = Store::open(Config::default().with_feed(0))?;
    /// let tail = store.changes_tail()?;
    /// let ahead = FeedPosition::new(tail.generation, tail.offset + 100);
    /// assert_eq!(store.changes_since(ahead, 10, &[]), Err(FeedError::Future));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    Future,
    /// The store was opened without `Config::with_feed`.
    ///
    /// ```
    /// use kevy_embedded::{Config, FeedError, Store};
    ///
    /// assert_eq!(Store::open(Config::default())?.changes_tail(), Err(FeedError::Disabled));
    /// assert!(Store::open(Config::default().with_feed(0))?.changes_tail().is_ok());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    Disabled,
}

impl std::fmt::Display for FeedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Resync { tail } => write!(
                f,
                "feed cursor unservable, resync from generation {} offset {}",
                tail.generation, tail.offset
            ),
            Self::Future => f.write_str("feed cursor ahead of stream"),
            Self::Disabled => f.write_str("the store was opened without a change feed"),
        }
    }
}

impl std::error::Error for FeedError {}

impl FeedError {
    /// The error line FEED.TAIL / FEED.READ answer with on the embedded
    /// wire surfaces, unchanged since those verbs shipped.
    pub(crate) fn wire_text(&self) -> String {
        match self {
            Self::Resync { tail } => format!(
                "ERR feed: Resync {{ generation: {}, tail: {} }}",
                tail.generation, tail.offset
            ),
            Self::Future => "ERR feed: Future".to_owned(),
            Self::Disabled => "ERR feed: Disabled".to_owned(),
        }
    }
}

/// Verbs that change keys without naming them, which a prefix filter
/// therefore never drops.
const KEYLESS_WRITES: &[&[u8]] = &[b"FLUSHALL", b"FLUSHDB", b"SWAPDB"];

/// Whether the frame `argv` may touch a key under one of `prefixes`: some
/// argument after the verb starts with one. Every key a frame touches is
/// one of its arguments, so no change under a prefix is dropped, whatever
/// the verb's key layout (RENAMENX, SMOVE and the STORE verbs name their
/// destination later on). A value or field that happens to start with a
/// prefix lets its frame through too, which costs the reader one frame.
fn matches_prefixes(argv: &[Vec<u8>], prefixes: &[&[u8]]) -> bool {
    if prefixes.is_empty() {
        return true;
    }
    let Some(verb) = argv.first() else { return true };
    if KEYLESS_WRITES.iter().any(|d| verb.eq_ignore_ascii_case(d)) {
        return true;
    }
    argv.len() < 2 || argv[1..].iter().any(|arg| prefixes.iter().any(|p| arg.starts_with(p)))
}

/// Per-prefix keyspace stats from [`Store::info_prefix`].
///
/// ```
/// let store = kevy_embedded::Store::open(kevy_embedded::Config::default())?;
/// store.set(b"user:1", b"a")?;
/// store.set(b"order:1", b"b")?;
/// let info = store.info_prefix(b"user:");
/// assert_eq!((info.keys, info.expires), (1, 0));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub struct PrefixInfo {
    /// Live keys under the prefix.
    ///
    /// ```
    /// let store = kevy_embedded::Store::open(kevy_embedded::Config::default())?;
    /// store.set(b"user:1", b"a")?;
    /// store.set(b"user:2", b"b")?;
    /// store.set(b"order:1", b"c")?;
    /// assert_eq!(store.info_prefix(b"user:").keys, 2);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub keys: u64,
    /// How many of them carry a TTL.
    ///
    /// ```
    /// let store = kevy_embedded::Store::open(kevy_embedded::Config::default())?;
    /// store.set(b"s:1", b"a")?;
    /// store.set_with_ttl(b"s:2", b"b", std::time::Duration::from_secs(60))?;
    /// assert_eq!(store.info_prefix(b"s:").expires, 1);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub expires: u64,
}

impl Store {
    /// `info_prefix`: count live keys (and TTL'd keys) under a
    /// byte prefix, across all shards. O(keyspace) — an ops/stats
    /// call, not a hot-path primitive.
    pub fn info_prefix(&self, prefix: &[u8]) -> PrefixInfo {
        let mut keys = 0u64;
        let mut expires = 0u64;
        for shard in self.shards.iter() {
            let g = crate::store::lock_read(shard);
            let (k, e) = g.store.prefix_stats(prefix);
            keys += k;
            expires += e;
        }
        PrefixInfo { keys, expires }
    }

    /// Number of independent change streams this store exposes (the
    /// embedded write path serializes all shards: always 1).
    pub fn feed_shards(&self) -> usize {
        1
    }

    /// The current cursor: the generation and the next offset — where a
    /// consumer starting fresh (or resuming after a rebuild) begins.
    ///
    /// ```
    /// use kevy_embedded::{Config, Store};
    ///
    /// let store = Store::open(Config::default().with_feed(0))?;
    /// assert_eq!(store.changes_tail()?.offset, 0);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns `FeedError::Disabled` when the store was opened without a
    /// change feed.
    pub fn changes_tail(&self) -> Result<FeedPosition, FeedError> {
        let feed = self.feed_handle().ok_or(FeedError::Disabled)?;
        let g = feed.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(g.tail())
    }

    /// Deliver up to `limit` changes at cursor `from` (`limit` is held
    /// to 1..=65536), optionally prefix-filtered: a change is delivered
    /// when any of its arguments starts with one of `prefixes`, so a
    /// change to a key under a prefix is never dropped, whatever the
    /// command's key layout; FLUSHALL, FLUSHDB and SWAPDB always are.
    /// The filter never affects the returned cursor. At-least-once:
    /// after a `Resync` rebuild, frames already applied may be seen
    /// again.
    ///
    /// # Errors
    ///
    /// [`FeedError::Disabled`] without a feed, [`FeedError::Resync`]
    /// when `from` fell out of the retained window, [`FeedError::Future`]
    /// when it is past the tail.
    ///
    /// # Panics
    ///
    /// On a frame the feed cannot decode: the feed holds only frames
    /// this store encoded, so that is a defect, not data to skip.
    ///
    /// ```
    /// use kevy_embedded::{Config, Store};
    ///
    /// let store = Store::open(Config::default().with_feed(0))?;
    /// let from = store.changes_tail()?;
    /// store.set(b"user:1", b"a")?;
    /// store.set(b"order:1", b"b")?;
    /// let batch = store.changes_since(from, 10, &[b"user:"])?;
    /// assert_eq!(batch.changes.len(), 1);
    /// assert_eq!(batch.next.offset, from.offset + 2);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn changes_since(
        &self,
        from: FeedPosition,
        limit: usize,
        prefixes: &[&[u8]],
    ) -> Result<ChangeBatch, FeedError> {
        let feed = self.feed_handle().ok_or(FeedError::Disabled)?;
        let g = feed.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let frames = match g.read(from, limit.clamp(1, 65536)) {
            Ok(v) => v,
            Err(FeedRead::Resync { tail }) => return Err(FeedError::Resync { tail }),
            Err(FeedRead::Future) => return Err(FeedError::Future),
        };
        let next_off = frames.last().map_or(from.offset, |f| f.offset + 1);
        let mut changes = Vec::with_capacity(frames.len());
        for f in &frames {
            let (kevy_replicate::replica::DecodedFrame { offset: foff, argv, .. }, _) =
                kevy_replicate::wire::decode_frame(f.bytes)
                    .expect("the feed holds frames this store encoded");
            let owned: Vec<Vec<u8>> = (0..argv.len()).map(|i| argv[i].to_vec()).collect();
            if !matches_prefixes(&owned, prefixes) {
                continue;
            }
            changes.push(Change { offset: foff, argv: owned });
        }
        Ok(ChangeBatch { changes, next: FeedPosition::new(g.generation(), next_off) })
    }

    /// Feed hooks used by `commit_write` / `flushall` / close —
    /// `None` unless the store was opened with feed enabled.
    pub(crate) fn feed_handle(&self) -> Option<&Arc<Mutex<FeedSource>>> {
        self.feed.as_ref()
    }

    /// Break stream continuity on FLUSHALL: bump + persist the
    /// generation high-water (mirrors the server's exec_op Flush arm).
    pub(crate) fn feed_bump_on_flush(&self) {
        let Some(feed) = self.feed_handle() else { return };
        let mut g = feed.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        g.bump_generation();
        if let Some(dir) = &self.config.data_dir
            && let Err(e) = kevy_persist::feed_meta::write_feed_gen(dir, 0, g.generation())
        {
            eprintln!("kevy-embedded: feed gen write failed: {e}");
        }
    }

    /// Clean-close half of the continuity contract (called from the
    /// DropGuard after the AOF flush).
    pub(crate) fn feed_write_close_marker(
        shards_feed: &Arc<Mutex<FeedSource>>,
        dir: &std::path::Path,
    ) {
        let g = shards_feed.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Err(e) = kevy_persist::feed_meta::write_feed_meta(dir, 0, g.tail()) {
            eprintln!("kevy-embedded: feed marker write failed: {e}");
        }
    }

    /// Push one applied effect into the feed (called from
    /// `commit_write` alongside the AOF append).
    pub(crate) fn feed_push(feed: &Arc<Mutex<FeedSource>>, parts: &[&[u8]]) {
        let mut g = feed.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut argv = kevy_resp::Argv::default();
        for p in parts {
            argv.push(p);
        }
        let _ = g.source_mut().push_mutation(&argv);
    }

    /// Feed boot half for `Store::open` — resolve the cursor via the
    /// sidecar decision table when persistent, else a fresh gen-1.
    pub(crate) fn feed_open(
        config: &crate::config::Config,
    ) -> KevyResult<Option<Arc<Mutex<FeedSource>>>> {
        if !config.feed_enabled {
            return Ok(None);
        }
        // on a tiered store the backlog, which cannot be demoted, takes
        // at most an eighth of the budget, as on the server
        let tier_cap = config
            .tier_budget
            .and_then(|_| crate::shard::resolve_tier_budget(config, 1).ok())
            .map_or(u64::MAX, |b| (b / 8).max(64 << 10));
        let budget = usize::try_from(config.feed_buffer_size.min(tier_cap)).unwrap_or(usize::MAX);
        let at = match &config.data_dir {
            Some(dir) => kevy_persist::feed_meta::boot_position(dir, 0)?,
            None => FeedPosition::new(1, 0),
        };
        let mut src = kevy_replicate::source::ReplicationSource::new(budget);
        src.set_next_offset(at.offset);
        Ok(Some(Arc::new(Mutex::new(FeedSource::new(at.generation, src)))))
    }
}

#[cfg(test)]
mod tests {
    use super::matches_prefixes;

    fn argv(words: &str) -> Vec<Vec<u8>> {
        words.split(' ').map(|w| w.as_bytes().to_vec()).collect()
    }

    #[test]
    fn a_change_whose_destination_is_under_the_prefix_is_kept() {
        let p: &[&[u8]] = &[b"user:"];
        for frame in [
            "RENAMENX tmp:1 user:1",
            "SMOVE tmp:s user:s m",
            "LMOVE tmp:l user:l LEFT RIGHT",
            "MSETNX a 1 user:2 2",
            "ZUNIONSTORE user:z 2 a b",
            "SET user:3 v",
        ] {
            assert!(matches_prefixes(&argv(frame), p), "{frame}");
        }
        for frame in ["SET order:1 v", "RENAMENX tmp:1 order:1", "SMOVE a b m"] {
            assert!(!matches_prefixes(&argv(frame), p), "{frame}");
        }
        assert!(matches_prefixes(&argv("FLUSHALL"), p));
        assert!(matches_prefixes(&argv("SWAPDB 0 1"), p));
    }
}
