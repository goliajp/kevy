//! Public store types: [`RenameOutcome`] / [`StoreError`] / [`EvictionPolicy`].

use core::fmt;

/// Outcome of [`Store::rename`](crate::Store::rename) and
/// [`Store::rename_nx`](crate::Store::rename_nx) — three-way result so the
/// dispatch layer can pick the right RESP frame (`+OK` / `-ERR no such
/// key` / `:0` for `RENAMENX`-with-existing-dst).
///
/// ```
/// use kevy_store::{RenameOutcome, SetCondition, Store};
/// let mut s = Store::new();
/// s.set(b"a", b"1".to_vec(), None, SetCondition::Always);
/// s.set(b"b", b"2".to_vec(), None, SetCondition::Always);
/// assert_eq!(s.rename_nx(b"a", b"b"), RenameOutcome::DstExists);
/// assert_eq!(s.rename(b"a", b"b"), RenameOutcome::Renamed);
/// assert_eq!(s.rename(b"a", b"c"), RenameOutcome::NoSuchSrc);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RenameOutcome {
    /// Source removed, destination created (overwriting any prior dst).
    ///
    /// ```
    /// use kevy_store::{RenameOutcome, SetCondition, Store};
    /// let mut s = Store::new();
    /// s.set(b"a", b"1".to_vec(), None, SetCondition::Always);
    /// assert_eq!(s.rename(b"a", b"b"), RenameOutcome::Renamed);
    /// assert_eq!(s.get(b"b")?.as_deref(), Some(&b"1"[..]));
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    Renamed,
    /// Source key doesn't exist.
    ///
    /// ```
    /// use kevy_store::{RenameOutcome, Store};
    /// let mut s = Store::new();
    /// assert_eq!(s.rename(b"missing", b"b"), RenameOutcome::NoSuchSrc);
    /// ```
    NoSuchSrc,
    /// `RENAMENX` only — destination already exists, no rename done.
    ///
    /// ```
    /// use kevy_store::{RenameOutcome, SetCondition, Store};
    /// let mut s = Store::new();
    /// s.set(b"a", b"1".to_vec(), None, SetCondition::Always);
    /// s.set(b"b", b"2".to_vec(), None, SetCondition::Always);
    /// assert_eq!(s.rename_nx(b"a", b"b"), RenameOutcome::DstExists);
    /// assert_eq!(s.get(b"a")?.as_deref(), Some(&b"1"[..]));
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    DstExists,
}

/// Operation errors surfaced to the command layer.
///
/// `Display` is the lowercase description; [`StoreError::as_wire`] is the
/// Redis error reply text the command layer sends.
///
/// ```
/// use kevy_store::StoreError;
/// assert_eq!(StoreError::WrongType.to_string(), "wrong type for this operation");
/// assert!(StoreError::WrongType.as_wire().starts_with("WRONGTYPE "));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum StoreError {
    /// Key holds a different type than the command expects.
    ///
    /// ```
    /// use kevy_store::{Store, StoreError};
    /// let mut s = Store::new();
    /// s.rpush(b"l", &[b"x".as_slice()])?;
    /// assert_eq!(s.get(b"l"), Err(StoreError::WrongType));
    /// # Ok::<(), StoreError>(())
    /// ```
    WrongType,
    /// Value is not a base-10 integer (INCR family).
    ///
    /// ```
    /// use kevy_store::{SetCondition, Store, StoreError};
    /// let mut s = Store::new();
    /// s.set(b"k", b"ten".to_vec(), None, SetCondition::Always);
    /// assert_eq!(s.incr_by(b"k", 1), Err(StoreError::NotInteger));
    /// ```
    NotInteger,
    /// Result would overflow `i64`.
    ///
    /// ```
    /// use kevy_store::{SetCondition, Store, StoreError};
    /// let mut s = Store::new();
    /// s.set(b"k", i64::MAX.to_string().into_bytes(), None, SetCondition::Always);
    /// assert_eq!(s.incr_by(b"k", 1), Err(StoreError::Overflow));
    /// ```
    Overflow,
    /// Index outside the collection (LSET).
    ///
    /// ```
    /// use kevy_store::{Store, StoreError};
    /// let mut s = Store::new();
    /// s.rpush(b"l", &[b"a".as_slice()])?;
    /// assert_eq!(s.lset(b"l", 5, b"x"), Err(StoreError::OutOfRange));
    /// # Ok::<(), StoreError>(())
    /// ```
    OutOfRange,
    /// Key does not exist where the command requires one (LSET).
    ///
    /// ```
    /// use kevy_store::{Store, StoreError};
    /// let mut s = Store::new();
    /// assert_eq!(s.lset(b"missing", 0, b"x"), Err(StoreError::NoSuchKey));
    /// ```
    NoSuchKey,
    /// Value is not a valid float (INCRBYFLOAT).
    ///
    /// ```
    /// use kevy_store::{SetCondition, Store, StoreError};
    /// let mut s = Store::new();
    /// s.set(b"k", b"pi".to_vec(), None, SetCondition::Always);
    /// assert_eq!(s.incr_by_float(b"k", 1.0), Err(StoreError::NotFloat));
    /// ```
    NotFloat,
    /// An increment would leave a score that is not a number — an infinity
    /// added to its opposite (ZINCRBY, ZADD INCR). Nothing is written.
    ///
    /// ```
    /// use kevy_store::{Store, StoreError};
    /// let mut s = Store::new();
    /// s.zincrby(b"z", f64::INFINITY, b"m").unwrap();
    /// assert_eq!(s.zincrby(b"z", f64::NEG_INFINITY, b"m"), Err(StoreError::ScoreIsNan));
    /// assert_eq!(s.zscore(b"z", b"m"), Ok(Some(f64::INFINITY)));
    /// ```
    ScoreIsNan,
    /// INCRBYFLOAT / HINCRBYFLOAT: the sum is infinite.
    ///
    /// ```
    /// use kevy_store::{Store, StoreError};
    /// let mut s = Store::new();
    /// assert_eq!(s.incr_by_float_text(b"k", b"inf"), Err(StoreError::IncrNotFinite));
    /// ```
    IncrNotFinite,
    /// HINCRBYFLOAT: the increment itself is infinite.
    ///
    /// ```
    /// use kevy_store::{Store, StoreError};
    /// let mut s = Store::new();
    /// assert_eq!(s.hincrbyfloat_text(b"h", b"f", b"-inf"), Err(StoreError::ValueNotFinite));
    /// ```
    ValueNotFinite,
    /// HINCRBYFLOAT: the field holds something that is not a number.
    ///
    /// ```
    /// use kevy_store::{Store, StoreError};
    /// let mut s = Store::new();
    /// s.hset(b"h", &[(b"f".as_slice(), b"x".as_slice())]).unwrap();
    /// assert_eq!(s.hincrbyfloat_text(b"h", b"f", b"1"), Err(StoreError::HashValueNotFloat));
    /// ```
    HashValueNotFloat,
    /// A HyperLogLog command met a string that is not a HyperLogLog.
    ///
    /// ```
    /// use kevy_store::{SetCondition, Store, StoreError};
    /// let mut s = Store::new();
    /// s.set(b"k", b"abc".to_vec(), None, SetCondition::Always);
    /// assert_eq!(s.pfadd(b"k", &[b"a"]), Err(StoreError::NotHll));
    /// ```
    NotHll,
    /// A sparse HyperLogLog whose runs do not cover its registers.
    ///
    /// ```
    /// use kevy_store::{SetCondition, Store, StoreError};
    /// let mut s = Store::new();
    /// s.pfadd(b"h", &[b"a"]).unwrap();
    /// s.append(b"h", b"zz").unwrap();
    /// assert_eq!(s.pfcount(&[b"h"]), Err(StoreError::HllCorrupt));
    /// ```
    HllCorrupt,
    /// `maxmemory` would be exceeded and the active eviction policy is
    /// [`EvictionPolicy::NoEviction`]. Surfaces as Redis's classic OOM error
    /// at the RESP layer.
    ///
    /// ```
    /// use kevy_store::{EvictionPolicy, SetCondition, Store, StoreError};
    /// let mut s = Store::new();
    /// s.set_max_memory(1, EvictionPolicy::NoEviction);
    /// s.set(b"k", b"v".to_vec(), None, SetCondition::Always);
    /// assert_eq!(s.precheck_for_write(), Err(StoreError::OutOfMemory));
    /// ```
    OutOfMemory,
    /// A stream's last ID is the largest there is, so no entry can follow
    /// it (XADD).
    ///
    /// ```
    /// use kevy_store::{MissingStream, Store, StoreError, StreamId, XAddIdSpec};
    /// let mut s = Store::new();
    /// let f = || vec![(b"f".to_vec(), b"v".to_vec())];
    /// s.xadd(b"s", XAddIdSpec::Explicit(StreamId::MAX), f(), MissingStream::Create, 0)?;
    /// let next = s.xadd(b"s", XAddIdSpec::AutoAll, f(), MissingStream::Create, 0);
    /// assert_eq!(next, Err(StoreError::StreamExhausted));
    /// # Ok::<(), StoreError>(())
    /// ```
    StreamExhausted,
    /// A random pick with repeats (`SRANDMEMBER`, `HRANDFIELD`,
    /// `ZRANDMEMBER` with a negative count) asked for more than
    /// [`RANDOM_REPEATS_MAX`] items from a key that has members. The whole
    /// reply is built in memory, so the count is bounded; Redis has no
    /// bound and builds whatever it is asked for.
    ///
    /// ```
    /// use kevy_store::{RANDOM_REPEATS_MAX, Store, StoreError};
    /// let mut s = Store::new();
    /// s.sadd(b"s", &[b"a".as_slice()])?;
    /// let over = RANDOM_REPEATS_MAX + 1;
    /// assert_eq!(s.srandmember_with_repeats(b"s", over), Err(StoreError::TooManyPicks));
    /// assert!(s.srandmember_with_repeats(b"none", over)?.is_empty());
    /// # Ok::<(), StoreError>(())
    /// ```
    TooManyPicks,
    /// The string would grow past [`STRING_MAX_BYTES`] (`SETRANGE`,
    /// `APPEND`), as Redis refuses at its `proto-max-bulk-len`.
    ///
    /// ```
    /// use kevy_store::{STRING_MAX_BYTES, Store, StoreError};
    /// let mut s = Store::new();
    /// assert_eq!(s.setrange(b"k", STRING_MAX_BYTES as u64, b"x"), Err(StoreError::TooLarge));
    /// ```
    TooLarge,
    /// A value moved to the cold tier could not be read back: its spill
    /// file or row segment failed to read, or what came back does not
    /// verify or decode. The value is not served, and the process goes
    /// on; the key's stub stays as it was.
    ///
    /// ```
    /// # let dir = kevy_tmpdir::TmpDir::new("doc-cold-unreadable");
    /// let mut s = kevy_store::Store::new();
    /// s.enable_tiering(dir.path(), 1 << 20)?;
    /// s.set(b"k", vec![b'x'; 4096], None, kevy_store::SetCondition::Always);
    /// assert!(s.debug_force_demote(b"k"));
    /// let empty_each = |f: std::fs::DirEntry| std::fs::File::options().write(true).open(f.path())?.set_len(0);
    /// std::fs::read_dir(dir.path())?.try_for_each(|f| empty_each(f?))?; // the spill file loses its bytes
    /// assert_eq!(s.get(b"k").map(|v| v.is_some()), Err(kevy_store::StoreError::ColdUnreadable));
    /// assert_eq!(s.exists(&[&b"k"[..]]), 1, "the stub stays");
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ColdUnreadable,
}

/// The most items one random pick with repeats returns; see
/// [`StoreError::TooManyPicks`].
///
/// ```
/// let (mut s, max) = (kevy_store::Store::new(), kevy_store::RANDOM_REPEATS_MAX);
/// s.sadd(b"s", &[b"a".as_slice()])?;
/// assert_eq!(s.srandmember_with_repeats(b"s", max)?.len(), max);
/// # Ok::<(), kevy_store::StoreError>(())
/// ```
pub const RANDOM_REPEATS_MAX: usize = 1 << 20;

/// The most bytes a string may hold, as Redis's default
/// `proto-max-bulk-len`; see [`StoreError::TooLarge`].
///
/// ```
/// let last = kevy_store::STRING_MAX_BYTES as u64 - 1; // the last offset a string may hold
/// assert_eq!(kevy_store::Store::new().setrange(b"k", last, b"xy"), Err(kevy_store::StoreError::TooLarge));
/// ```
pub const STRING_MAX_BYTES: usize = 512 * 1024 * 1024;

impl StoreError {
    /// The Redis error reply text for this error, prefix included
    /// (`WRONGTYPE …`, `ERR …`, `OOM …`) — what a RESP layer writes after
    /// the `-`.
    ///
    /// ```
    /// assert_eq!(kevy_store::StoreError::NoSuchKey.as_wire(), "ERR no such key");
    /// ```
    pub fn as_wire(&self) -> &'static str {
        match self {
            Self::WrongType => "WRONGTYPE Operation against a key holding the wrong kind of value",
            Self::NotInteger => "ERR value is not an integer or out of range",
            Self::Overflow => "ERR increment or decrement would overflow",
            Self::OutOfRange => "ERR index out of range",
            Self::NoSuchKey => "ERR no such key",
            Self::NotFloat => "ERR value is not a valid float",
            Self::ScoreIsNan => "ERR resulting score is not a number (NaN)",
            Self::IncrNotFinite => "ERR increment would produce NaN or Infinity",
            Self::ValueNotFinite => "ERR value is NaN or Infinity",
            Self::HashValueNotFloat => "ERR hash value is not a float",
            Self::NotHll => "WRONGTYPE Key is not a valid HyperLogLog string value.",
            Self::HllCorrupt => "INVALIDOBJ Corrupted HLL object detected",
            Self::OutOfMemory => "OOM command not allowed when used memory > 'maxmemory'.",
            Self::StreamExhausted => {
                "ERR The stream has exhausted the last possible ID, unable to add more items"
            }
            Self::TooManyPicks => "ERR count is out of range, at most 1048576 picks with repeats",
            Self::TooLarge => "ERR string exceeds maximum allowed size (proto-max-bulk-len)",
            Self::ColdUnreadable => "ERR the value could not be read back from the cold tier",
        }
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::WrongType => "wrong type for this operation",
            Self::NotInteger => "value is not an integer or out of range",
            Self::Overflow => "increment or decrement would overflow",
            Self::OutOfRange => "index out of range",
            Self::NoSuchKey => "no such key",
            Self::NotFloat => "value is not a valid float",
            Self::ScoreIsNan => "resulting score is not a number (NaN)",
            Self::IncrNotFinite => "increment would produce NaN or Infinity",
            Self::ValueNotFinite => "value is NaN or Infinity",
            Self::HashValueNotFloat => "hash value is not a float",
            Self::NotHll => "key is not a valid HyperLogLog string value",
            Self::HllCorrupt => "corrupted HLL object detected",
            Self::OutOfMemory => "maxmemory reached and the eviction policy is noeviction",
            Self::StreamExhausted => "the stream has exhausted the last possible ID",
            Self::TooManyPicks => "more random picks with repeats than RANDOM_REPEATS_MAX",
            Self::TooLarge => "string would exceed STRING_MAX_BYTES",
            Self::ColdUnreadable => "a cold value could not be read back from its spill file",
        })
    }
}

impl core::error::Error for StoreError {}

/// Maxmemory eviction policy — the one type for it: `kevy-config` parses
/// `maxmemory-policy` into it and the store enforces it.
///
/// ```
/// use kevy_store::EvictionPolicy;
/// assert_eq!(EvictionPolicy::parse("ALLKEYS-LRU"), Some(EvictionPolicy::AllKeysLru));
/// assert_eq!(EvictionPolicy::VolatileTtl.as_str(), "volatile-ttl");
/// assert_eq!(EvictionPolicy::default(), EvictionPolicy::NoEviction);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum EvictionPolicy {
    /// Refuse writes once `maxmemory` is hit. Default.
    ///
    /// ```
    /// use kevy_store::{EvictionPolicy, SetCondition, Store, StoreError};
    /// let mut s = Store::new();
    /// s.set_max_memory(1, EvictionPolicy::NoEviction);
    /// s.set(b"k", b"v".to_vec(), None, SetCondition::Always);
    /// // nothing is evicted; the next write is refused instead
    /// assert_eq!(s.try_evict_after_write(), 0);
    /// assert_eq!(s.precheck_for_write(), Err(StoreError::OutOfMemory));
    /// ```
    #[default]
    NoEviction,
    /// Approximated LRU across all keys.
    ///
    /// ```
    /// use kevy_store::{EvictionPolicy, SetCondition, Store};
    /// let mut s = Store::new();
    /// s.set_max_memory(1, EvictionPolicy::AllKeysLru);
    /// s.set(b"k", b"v".to_vec(), None, SetCondition::Always);
    /// assert_eq!(s.try_evict_after_write(), 1);
    /// assert_eq!(s.dbsize(), 0);
    /// ```
    AllKeysLru,
    /// Approximated LFU across all keys.
    ///
    /// ```
    /// use kevy_store::{EvictionPolicy, SetCondition, Store};
    /// let mut s = Store::new();
    /// s.set_max_memory(1, EvictionPolicy::AllKeysLfu);
    /// s.set(b"k", b"v".to_vec(), None, SetCondition::Always);
    /// assert_eq!(s.try_evict_after_write(), 1);
    /// assert_eq!(s.evictions_total(), 1);
    /// ```
    AllKeysLfu,
    /// Random key across all keys.
    ///
    /// ```
    /// use kevy_store::{EvictionPolicy, SetCondition, Store};
    /// let mut s = Store::new();
    /// s.set_max_memory(1, EvictionPolicy::AllKeysRandom);
    /// s.set(b"a", b"1".to_vec(), None, SetCondition::Always);
    /// s.set(b"b", b"2".to_vec(), None, SetCondition::Always);
    /// assert_eq!(s.try_evict_after_write(), 2);
    /// ```
    AllKeysRandom,
    /// Approximated LRU across keys with a TTL.
    ///
    /// ```
    /// use core::time::Duration;
    /// use kevy_store::{EvictionPolicy, SetCondition, Store};
    /// let mut s = Store::new();
    /// s.set_max_memory(1, EvictionPolicy::VolatileLru);
    /// s.set(b"cache", b"1".to_vec(), Some(Duration::from_secs(60)), SetCondition::Always);
    /// s.set(b"durable", b"2".to_vec(), None, SetCondition::Always);
    /// // only the key with a TTL is a candidate
    /// assert_eq!(s.try_evict_after_write(), 1);
    /// assert_eq!(s.exists(&[b"durable".as_slice()]), 1);
    /// ```
    VolatileLru,
    /// Approximated LFU across keys with a TTL.
    ///
    /// ```
    /// use core::time::Duration;
    /// use kevy_store::{EvictionPolicy, SetCondition, Store};
    /// let mut s = Store::new();
    /// s.set_max_memory(1, EvictionPolicy::VolatileLfu);
    /// s.set(b"cache", b"1".to_vec(), Some(Duration::from_secs(60)), SetCondition::Always);
    /// s.set(b"durable", b"2".to_vec(), None, SetCondition::Always);
    /// assert_eq!(s.try_evict_after_write(), 1);
    /// assert_eq!(s.exists(&[b"cache".as_slice()]), 0);
    /// ```
    VolatileLfu,
    /// Random key from those with a TTL.
    ///
    /// ```
    /// use kevy_store::{EvictionPolicy, SetCondition, Store};
    /// let mut s = Store::new();
    /// s.set_max_memory(1, EvictionPolicy::VolatileRandom);
    /// s.set(b"durable", b"2".to_vec(), None, SetCondition::Always);
    /// // no key carries a TTL, so nothing can be evicted
    /// assert_eq!(s.try_evict_after_write(), 0);
    /// assert_eq!(s.dbsize(), 1);
    /// ```
    VolatileRandom,
    /// Key with the shortest remaining TTL.
    ///
    /// ```
    /// use core::time::Duration;
    /// use kevy_store::{EvictionPolicy, SetCondition, Store};
    /// let mut s = Store::new();
    /// s.set_max_memory(1, EvictionPolicy::VolatileTtl);
    /// s.set(b"soon", b"1".to_vec(), Some(Duration::from_secs(5)), SetCondition::Always);
    /// s.set(b"durable", b"2".to_vec(), None, SetCondition::Always);
    /// assert_eq!(s.try_evict_after_write(), 1);
    /// assert_eq!(s.exists(&[b"soon".as_slice()]), 0);
    /// ```
    VolatileTtl,
}

impl EvictionPolicy {
    const ALL: [Self; 8] = [
        Self::NoEviction,
        Self::AllKeysLru,
        Self::AllKeysLfu,
        Self::AllKeysRandom,
        Self::VolatileLru,
        Self::VolatileLfu,
        Self::VolatileRandom,
        Self::VolatileTtl,
    ];

    /// Canonical Redis-compatible name (`maxmemory-policy` value).
    ///
    /// ```
    /// assert_eq!(kevy_store::EvictionPolicy::AllKeysLfu.as_str(), "allkeys-lfu");
    /// ```
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NoEviction => "noeviction",
            Self::AllKeysLru => "allkeys-lru",
            Self::AllKeysLfu => "allkeys-lfu",
            Self::AllKeysRandom => "allkeys-random",
            Self::VolatileLru => "volatile-lru",
            Self::VolatileLfu => "volatile-lfu",
            Self::VolatileRandom => "volatile-random",
            Self::VolatileTtl => "volatile-ttl",
        }
    }

    /// Inverse of [`Self::as_str`], ASCII case-insensitive.
    ///
    /// ```
    /// use kevy_store::EvictionPolicy;
    /// assert_eq!(EvictionPolicy::parse("Volatile-Ttl"), Some(EvictionPolicy::VolatileTtl));
    /// assert_eq!(EvictionPolicy::parse("lru"), None);
    /// ```
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str().eq_ignore_ascii_case(s))
    }

    /// Whether the policy ranks candidates by LRU clock (read-touches matter).
    #[inline]
    pub fn uses_lru(self) -> bool {
        matches!(self, Self::AllKeysLru | Self::VolatileLru)
    }

    /// Whether the policy ranks candidates by LFU counter (read-touches and
    /// log-counter increments matter).
    #[inline]
    pub fn uses_lfu(self) -> bool {
        matches!(self, Self::AllKeysLfu | Self::VolatileLfu)
    }

    /// Whether the policy restricts eviction to keys that carry a TTL.
    #[inline]
    pub fn is_volatile(self) -> bool {
        matches!(
            self,
            Self::VolatileLru | Self::VolatileLfu | Self::VolatileRandom | Self::VolatileTtl
        )
    }
}
