//! `ZADD` condition-flag surfaces (Redis 6.2 `NX`/`XX`/`GT`/`LT`/`CH`
//! + the `INCR` form). The plain `zadd` hot path is untouched.
//!
//! AOF form: the **effect** is logged, never the condition — applied
//! pairs go into the log as plain unconditional `ZADD` (and the
//! `INCR` form as `ZADD key <new-absolute-score> member`). A
//! conditional verb replayed against divergent state (a replica
//! applying frames onto snapshot-loaded state) could veto differently
//! and diverge; the absolute form is deterministic (log the effect, not
//! the verb).

use crate::KevyResult;

use kevy_store::{ZaddFlags, ZaddReport};

use crate::store::ensure_writable;
use crate::store::{Store, commit_write, store_err};

impl Store {
    /// Flags-aware `ZADD`. See [`ZaddFlags`]; read
    /// [`ZaddReport::changed`] for the `CH` reply shape. The
    /// monotonic-heal idiom is `zadd_flags(k, pairs,
    /// ZaddFlags::new(SetCondition::Always, ScoreCompare::Greater)?)`.
    ///
    /// ```
    /// use kevy_embedded::{Config, ScoreCompare, SetCondition, Store, ZaddFlags};
    /// let s = Store::open(Config::default())?;
    /// let gt = ZaddFlags::new(SetCondition::Always, ScoreCompare::Greater).expect("GT alone is valid");
    /// s.zadd_flags(b"z", &[(5.0, b"m")], gt)?;
    /// s.zadd_flags(b"z", &[(3.0, b"m")], gt)?;
    /// assert_eq!(s.zscore(b"z", b"m")?, Some(5.0), "GT keeps the larger score");
    /// # Ok::<(), kevy_embedded::KevyError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after shutdown, `KevyError::ReadOnly` on a
    /// replica, `KevyError::Store(WrongType)` when `key` holds another type,
    /// and `KevyError::Io` when the AOF append fails.
    pub fn zadd_flags(
        &self,
        key: &[u8],
        pairs: &[(f64, &[u8])],
        flags: ZaddFlags,
    ) -> KevyResult<ZaddReport> {
        ensure_writable(self)?;
        let mut g = self.wshard(key);
        let rep = g.store.zadd_flags(key, pairs, flags).map_err(store_err)?;
        if !rep.applied.is_empty() {
            let score_strs: Vec<Vec<u8>> =
                rep.applied.iter().map(|(s, _)| format!("{s}").into_bytes()).collect();
            let mut parts: Vec<&[u8]> = Vec::with_capacity(2 + rep.applied.len() * 2);
            parts.push(b"ZADD");
            parts.push(key);
            for (i, (_, m)) in rep.applied.iter().enumerate() {
                parts.push(&score_strs[i]);
                parts.push(m);
            }
            commit_write(&mut g, &parts)?;
        }
        Ok(rep)
    }

    /// `ZADD … INCR` — a conditional `ZINCRBY`; `None` when the flags
    /// veto the operation.
    ///
    /// # Errors
    ///
    /// Returns `KevyError::Closed` after shutdown, `KevyError::ReadOnly` on a
    /// replica, `KevyError::Store(WrongType)` when `key` holds another type,
    /// and `KevyError::Io` when the AOF append fails;
    /// `KevyError::Store(ScoreIsNan)` when the new score would not be a
    /// number, with nothing written.
    pub fn zadd_incr(
        &self,
        key: &[u8],
        delta: f64,
        member: &[u8],
        flags: ZaddFlags,
    ) -> KevyResult<Option<f64>> {
        ensure_writable(self)?;
        let mut g = self.wshard(key);
        let next = g.store.zadd_incr(key, delta, member, flags).map_err(store_err)?;
        if let Some(n) = next {
            let s = format!("{n}");
            commit_write(&mut g, &[b"ZADD", key, s.as_bytes(), member])?;
        }
        Ok(next)
    }
}
