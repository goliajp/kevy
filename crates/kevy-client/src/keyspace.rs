//! [`Connection`]'s TTL and keyspace commands: EXPIRE, PERSIST, TTL, TYPE,
//! DBSIZE, FLUSHALL and SET with a TTL.

use super::*;

impl Connection {
    /// `PEXPIRE key ttl_ms`. Returns whether the key existed and got a TTL.
    ///
    /// # Errors
    ///
    /// The errors listed on [`Connection`] for a write.
    #[doc = include_str!("lib_docs/expire.md")]
    pub fn expire(&mut self, key: &[u8], ttl: Duration) -> KevyResult<bool> {
        match self {
            Self::Embedded(s) => s.expire(key, ttl),
            Self::Remote(c) => {
                let ms = ttl.as_millis().min(i64::MAX as u128) as i64;
                let ms_s = ms.to_string();
                match c.request_borrowed(&[b"PEXPIRE", key, ms_s.as_bytes()])? {
                    Reply::Int(1) => Ok(true),
                    Reply::Int(0) => Ok(false),
                    Reply::Error(e) => Err(KevyError::Protocol(string(e))),
                    other => Err(unexpected(other)),
                }
            }
        }
    }

    /// `PERSIST key`. Returns whether a TTL was actually removed.
    ///
    /// # Errors
    ///
    /// The errors listed on [`Connection`] for a write.
    #[doc = include_str!("lib_docs/persist.md")]
    pub fn persist(&mut self, key: &[u8]) -> KevyResult<bool> {
        match self {
            Self::Embedded(s) => s.persist(key),
            Self::Remote(c) => match c.request_borrowed(&[b"PERSIST", key])? {
                Reply::Int(1) => Ok(true),
                Reply::Int(0) => Ok(false),
                Reply::Error(e) => Err(KevyError::Protocol(string(e))),
                other => Err(unexpected(other)),
            },
        }
    }

    /// `PTTL key`. Returns ms remaining, -2 if no key, -1 if key has no TTL.
    ///
    /// # Errors
    ///
    /// The errors listed on [`Connection`] (remote only; the embedded backend
    /// always answers).
    #[doc = include_str!("lib_docs/ttl_ms.md")]
    pub fn ttl_ms(&mut self, key: &[u8]) -> KevyResult<i64> {
        match self {
            Self::Embedded(s) => Ok(s.ttl_ms(key)),
            Self::Remote(c) => match c.request_borrowed(&[b"PTTL", key])? {
                Reply::Int(n) => Ok(n),
                Reply::Error(e) => Err(KevyError::Protocol(string(e))),
                other => Err(unexpected(other)),
            },
        }
    }

    /// `TYPE key`. Returns the value's type as a Redis-style string:
    /// `"string"`, `"hash"`, `"list"`, `"set"`, `"zset"`, `"stream"`,
    /// `"array"`, or `"none"` if the key doesn't exist.
    ///
    /// # Errors
    ///
    /// The errors listed on [`Connection`] (remote only; the embedded backend
    /// always answers).
    #[doc = include_str!("lib_docs/type_of.md")]
    pub fn type_of(&mut self, key: &[u8]) -> KevyResult<String> {
        match self {
            Self::Embedded(s) => Ok(s.type_of(key).to_string()),
            Self::Remote(c) => match c.request_borrowed(&[b"TYPE", key])? {
                Reply::Simple(s) => Ok(string(s)),
                Reply::Error(e) => Err(KevyError::Protocol(string(e))),
                other => Err(unexpected(other)),
            },
        }
    }

    /// `DBSIZE`. Total live keys at the time of the call.
    ///
    /// # Errors
    ///
    /// The errors listed on [`Connection`] (remote only; the embedded backend
    /// always answers).
    #[doc = include_str!("lib_docs/dbsize.md")]
    pub fn dbsize(&mut self) -> KevyResult<usize> {
        match self {
            Self::Embedded(s) => Ok(s.dbsize()),
            Self::Remote(c) => match c.request_borrowed(&[b"DBSIZE"])? {
                Reply::Int(n) if n >= 0 => Ok(n as usize),
                Reply::Error(e) => Err(KevyError::Protocol(string(e))),
                other => Err(unexpected(other)),
            },
        }
    }

    /// `FLUSHALL`. Drops every key. Persistence remains opted-in; embedded
    /// `with_persist` will rewrite the AOF on its next sync cycle.
    ///
    /// Named `flushall` — **not** `flush` — to avoid colliding with
    /// `Write::flush`'s "sync buffered writes to disk" meaning; this WIPES the
    /// store rather than persisting it.
    ///
    /// # Errors
    ///
    /// The errors listed on [`Connection`] for a write.
    #[doc = include_str!("lib_docs/flushall.md")]
    pub fn flushall(&mut self) -> KevyResult<()> {
        match self {
            Self::Embedded(s) => s.flushall(),
            Self::Remote(c) => match c.request_borrowed(&[b"FLUSHALL"])? {
                Reply::Simple(s) if s == b"OK" => Ok(()),
                Reply::Error(e) => Err(KevyError::Protocol(string(e))),
                other => Err(unexpected(other)),
            },
        }
    }

    /// `SET key value PX ttl_ms`. Convenience for the common
    /// "cache with expiry" pattern; equivalent to `set` + `expire` but
    /// atomic.
    ///
    /// # Errors
    ///
    /// The errors listed on [`Connection`] for a write.
    #[doc = include_str!("lib_docs/set_with_ttl.md")]
    pub fn set_with_ttl(&mut self, key: &[u8], value: &[u8], ttl: Duration) -> KevyResult<()> {
        match self {
            Self::Embedded(s) => s.set_with_ttl(key, value, ttl).map(|_| ()),
            Self::Remote(c) => {
                let ms = ttl.as_millis().min(i64::MAX as u128) as i64;
                let ms_s = ms.to_string();
                match c.request_borrowed(&[b"SET", key, value, b"PX", ms_s.as_bytes()])? {
                    Reply::Simple(s) if s == b"OK" => Ok(()),
                    Reply::Error(e) => Err(KevyError::Protocol(string(e))),
                    other => Err(unexpected(other)),
                }
            }
        }
    }
}
