//! `Store` list ops `RPOPLPUSH`, `LMOVE` and `LPOS`.
//!
//! All three work on this `Store` alone: the source and destination must
//! both live here. Moving an element between shards is the runtime's job.

#[cfg(not(feature = "std"))]
use crate::nostd_prelude::*;
use crate::value::Value;
use crate::{ListEnd, Store, StoreError};

impl Store {
    /// `RPOPLPUSH source destination` — atomically pop one element from
    /// the tail of `src` and push it onto the head of `dst`. Returns the
    /// moved element, or `None` if `src` was empty / absent.
    ///
    /// When `src == dst` Redis defines the result as a rotation (tail →
    /// head of the same list).
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// s.rpush(b"q", &[b"only".as_slice()])?;
    /// s.expire(b"q", std::time::Duration::from_secs(100));
    /// assert_eq!(s.rpoplpush(b"q", b"q")?, Some(b"only".to_vec()));
    /// assert!(s.pttl(b"q") > 0, "the rotation keeps the key and its TTL");
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `src` or `dst` holds a value that
    /// is not a list; nothing moves.
    pub fn rpoplpush(&mut self, src: &[u8], dst: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.lmove(src, dst, ListEnd::Right, ListEnd::Left)
    }

    /// `LMOVE source destination LEFT|RIGHT LEFT|RIGHT` — generalised
    /// `RPOPLPUSH`: pop from `from`'s end of `src`, push onto `to`'s end
    /// of `dst`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `src` or `dst` holds a value that
    /// is not a list; nothing moves.
    pub fn lmove(
        &mut self,
        src: &[u8],
        dst: &[u8],
        from: ListEnd,
        to: ListEnd,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        // WRONGTYPE pre-check on dst: if dst exists but isn't a list,
        // reject BEFORE consuming the src element (Redis: the pop is
        // reverted on WRONGTYPE at the destination).
        self.thaw(dst, crate::value_cold::COLD_TAG_LIST)?;
        match self.live_entry(dst) {
            None => {}
            Some(e) => match &e.value {
                Value::List(_) | Value::SegList(_) | Value::SmallListInline(_) => {}
                _ => return Err(StoreError::WrongType),
            },
        }
        // rotating a one-element list leaves it as it was; popping first
        // would empty it, drop the key and its TTL, then make a new one
        if src == dst && self.llen(src)? == 1 {
            return self.lindex(src, 0);
        }
        let mut popped = match from {
            ListEnd::Left => self.lpop(src, 1)?,
            ListEnd::Right => self.rpop(src, 1)?,
        };
        let Some(v) = popped.pop() else {
            return Ok(None);
        };
        match to {
            ListEnd::Left => self.lpush(dst, &[v.as_slice()])?,
            ListEnd::Right => self.rpush(dst, &[v.as_slice()])?,
        };
        Ok(Some(v))
    }

    /// `LPOS key element [RANK n] [COUNT n] [MAXLEN n]` — find the
    /// zero-based position(s) of `element` in the list.
    ///
    /// * `rank > 0` — scan head→tail, skipping the first `rank-1`
    ///   matches. `rank == 1` (default) returns the first match.
    /// * `rank < 0` — scan tail→head, returning matches as
    ///   absolute (head-relative) indices.
    /// * `count` — `None` returns the first match as a 1-element vec
    ///   (caller emits an integer / nil); `Some(0)` returns all
    ///   matches; `Some(n)` caps to `n`.
    /// * `maxlen` — `0` means unlimited; otherwise stop after
    ///   scanning that many elements (in the chosen direction).
    ///
    /// Returns the matched indices in scan order. An empty result with
    /// `count == None` is the caller's signal to emit RESP nil.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::OutOfRange`] when `rank` is 0 or `count` is
    /// negative, and [`StoreError::WrongType`] when `key` holds a value that is
    /// not a list.
    pub fn lpos(
        &mut self,
        key: &[u8],
        element: &[u8],
        rank: i64,
        count: Option<i64>,
        maxlen: usize,
    ) -> Result<Vec<i64>, StoreError> {
        if rank == 0 {
            return Err(StoreError::OutOfRange);
        }
        if let Some(c) = count
            && c < 0
        {
            return Err(StoreError::OutOfRange);
        }
        let entries: Vec<Vec<u8>> = match self.read_entry(key, crate::value_cold::COLD_TAG_LIST)? {
            None => return Ok(Vec::new()),
            Some(e) => match &e.value {
                Value::List(l) => l.iter().cloned().collect(),
                Value::SegList(l) => l.iter().cloned().collect(),
                Value::SmallListInline(l) => l.iter().map(<[u8]>::to_vec).collect(),
                _ => return Err(StoreError::WrongType),
            },
        };
        let n = entries.len();
        if n == 0 {
            return Ok(Vec::new());
        }
        let skip = (rank.unsigned_abs() as usize).saturating_sub(1);
        let cap = match count {
            None => 1,
            Some(0) => usize::MAX,
            Some(c) => c as usize,
        };
        let want_reverse = rank < 0;
        let scan_limit = if maxlen == 0 { n } else { maxlen.min(n) };
        Ok(lpos_scan(&entries, element, skip, cap, want_reverse, scan_limit))
    }
}

/// The scan loop of [`Store::lpos`]: walk `entries` (reversed for a
/// negative rank), skip the first `skip` matches, collect up to `cap`
/// matched indices, stop after `scan_limit` scanned elements.
fn lpos_scan(
    entries: &[Vec<u8>],
    element: &[u8],
    skip: usize,
    cap: usize,
    want_reverse: bool,
    scan_limit: usize,
) -> Vec<i64> {
    let mut out = Vec::new();
    let mut skipped = 0usize;
    let iter: Box<dyn Iterator<Item = (usize, &Vec<u8>)>> = if want_reverse {
        Box::new(entries.iter().enumerate().rev())
    } else {
        Box::new(entries.iter().enumerate())
    };
    for (idx, v) in iter.take(scan_limit) {
        if v.as_slice() == element {
            if skipped < skip {
                skipped += 1;
                continue;
            }
            out.push(idx as i64);
            if out.len() >= cap {
                break;
            }
        }
    }
    out
}
