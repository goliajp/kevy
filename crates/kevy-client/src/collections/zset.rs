//! [`Connection`]'s sorted-set commands.

use super::*;

impl Connection {
    /// `ZADD key score member [score member ...]`. Returns count of newly
    /// added members (overwrites don't count).
    ///
    /// # Errors
    ///
    /// The write errors listed on [`Connection`]; a wrong-type error if `key` is not a sorted set.
    pub fn zadd(&mut self, key: &[u8], pairs: &[(f64, &[u8])]) -> KevyResult<usize> {
        match self {
            Self::Embedded(s) => s.zadd(key, pairs),
            Self::Remote(c) => {
                // Scores are formatted floats — owned in `scores`; members borrow.
                let scores: Vec<String> = pairs.iter().map(|(s, _)| s.to_string()).collect();
                let mut args: Vec<&[u8]> = Vec::with_capacity(2 + pairs.len() * 2);
                args.push(b"ZADD");
                args.push(key);
                for (i, &(_, m)) in pairs.iter().enumerate() {
                    args.push(scores[i].as_bytes());
                    args.push(m);
                }
                match c.request_borrowed(&args)? {
                    Reply::Int(n) if n >= 0 => Ok(n as usize),
                    Reply::Error(e) => Err(KevyError::Protocol(string(e))),
                    other => Err(unexpected(other)),
                }
            }
        }
    }

    /// `ZREM key member [member ...]`. Returns count of removed members.
    ///
    /// # Errors
    ///
    /// The write errors listed on [`Connection`]; a wrong-type error if `key` is not a sorted set.
    pub fn zrem(&mut self, key: &[u8], members: &[&[u8]]) -> KevyResult<usize> {
        match self {
            Self::Embedded(s) => s.zrem(key, members),
            Self::Remote(c) => set_multi(c, b"ZREM", key, members),
        }
    }

    /// `ZSCORE key member`. `None` if absent.
    ///
    /// # Errors
    ///
    /// The read errors listed on [`Connection`]; a wrong-type error when `key` is not a sorted set.
    /// On the remote backend, a score reply that is not a float is [`KevyError::Protocol`].
    pub fn zscore(&mut self, key: &[u8], member: &[u8]) -> KevyResult<Option<f64>> {
        match self {
            Self::Embedded(s) => s.zscore(key, member),
            Self::Remote(c) => match c.request_borrowed(&[b"ZSCORE", key, member])? {
                Reply::Bulk(v) => {
                    let s = std::str::from_utf8(&v)
                        .map_err(|_| KevyError::Protocol("non-utf8 score reply".into()))?;
                    let n: f64 = s
                        .parse()
                        .map_err(|_| KevyError::Protocol(format!("bad score float: {s}")))?;
                    Ok(Some(n))
                }
                Reply::Nil => Ok(None),
                Reply::Error(e) => Err(KevyError::Protocol(string(e))),
                other => Err(unexpected(other)),
            },
        }
    }

    /// `ZCARD key`. Number of members; 0 if absent.
    ///
    /// # Errors
    ///
    /// The read errors listed on [`Connection`]; a wrong-type error when `key` is not a sorted set.
    pub fn zcard(&mut self, key: &[u8]) -> KevyResult<usize> {
        match self {
            Self::Embedded(s) => s.zcard(key),
            Self::Remote(c) => match c.request_borrowed(&[b"ZCARD", key])? {
                Reply::Int(n) if n >= 0 => Ok(n as usize),
                Reply::Error(e) => Err(KevyError::Protocol(string(e))),
                other => Err(unexpected(other)),
            },
        }
    }

    /// `ZRANGE key start stop`. Ascending-score order; negative indices
    /// count from the tail.
    ///
    /// # Errors
    ///
    /// The read errors listed on [`Connection`]; a wrong-type error when `key` is not a sorted set.
    pub fn zrange(&mut self, key: &[u8], start: i64, stop: i64) -> KevyResult<Vec<Vec<u8>>> {
        match self {
            Self::Embedded(s) => s
                .with(|inner| inner.zrange(key, start, stop))
                .map(|pairs| pairs.into_iter().map(|(m, _score)| m).collect())
                .map_err(store_err),
            Self::Remote(c) => {
                let start_s = start.to_string();
                let stop_s = stop.to_string();
                match c.request_borrowed(&[
                    b"ZRANGE",
                    key,
                    start_s.as_bytes(),
                    stop_s.as_bytes(),
                ])? {
                    Reply::Array(items) => array_to_bulks(items),
                    Reply::Error(e) => Err(KevyError::Protocol(string(e))),
                    other => Err(unexpected(other)),
                }
            }
        }
    }
}
