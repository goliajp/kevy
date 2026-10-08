//! `Store` set read commands — split from `set.rs` when the SegSet
//! arms pushed it against the 500-LOC cap.

#[cfg(not(feature = "std"))]
use crate::nostd_prelude::*;
use crate::value::Value;
use crate::{Store, StoreError};

impl Store {
    /// Membership. A missing key is `false`, not an error; a
    /// wrong-typed key is an error.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `key` holds a value that is not
    /// a set.
    pub fn sismember(&mut self, key: &[u8], member: &[u8]) -> Result<bool, StoreError> {
        match self.read_entry(key, crate::value_cold::COLD_TAG_SET)? {
            None => Ok(false),
            Some(e) => match &e.value {
                Value::Set(s) => Ok(s.contains(member)),
                Value::SegSet(s) => Ok(s.contains_key(member)),
                Value::SmallSetInline(s) => Ok(s.contains(member)),
                _ => Err(StoreError::WrongType),
            },
        }
    }

    /// Member count. A missing key is 0, matching SCARD.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `key` holds a value that is not
    /// a set.
    pub fn scard(&mut self, key: &[u8]) -> Result<usize, StoreError> {
        match self.read_entry(key, crate::value_cold::COLD_TAG_SET)? {
            None => Ok(0),
            Some(e) => match &e.value {
                Value::Set(s) => Ok(s.len()),
                Value::SegSet(s) => Ok(s.len()),
                Value::SmallSetInline(s) => Ok(s.len()),
                _ => Err(StoreError::WrongType),
            },
        }
    }

    /// Every member, copied out. Unordered — a set has no order to
    /// preserve, and callers that need one must sort.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `key` holds a value that is not
    /// a set.
    pub fn smembers(&mut self, key: &[u8]) -> Result<Vec<Vec<u8>>, StoreError> {
        match self.read_entry(key, crate::value_cold::COLD_TAG_SET)? {
            None => Ok(Vec::new()),
            Some(e) => match &e.value {
                Value::Set(s) => Ok(s.iter().map(kevy_bytes::SmallBytes::to_vec).collect()),
                Value::SegSet(s) => Ok(s.keys().map(kevy_bytes::SmallBytes::to_vec).collect()),
                Value::SmallSetInline(s) => Ok(s.iter().map(<[u8]>::to_vec).collect()),
                _ => Err(StoreError::WrongType),
            },
        }
    }

    /// `SRANDMEMBER key count` — up to `count` DISTINCT arbitrary
    /// members, not removed.
    ///
    /// Two regimes, as Redis has: when `count` is a small fraction of
    /// the set, probe random slots and skip repeats, O(count log count);
    /// when it is most of the set, copy the members out and shuffle a
    /// prefix instead. Either way the answer holds `min(count, size)`
    /// members.
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// let m: Vec<Vec<u8>> = (0..1000).map(|i| format!("m{i}").into_bytes()).collect();
    /// let refs: Vec<&[u8]> = m.iter().map(Vec::as_slice).collect();
    /// s.sadd(b"s", &refs)?;
    /// let mut got = s.srandmember(b"s", 200)?;
    /// got.sort();
    /// got.dedup();
    /// assert_eq!(got.len(), 200);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `key` holds a value that is not
    /// a set.
    pub fn srandmember(&mut self, key: &[u8], count: usize) -> Result<Vec<Vec<u8>>, StoreError> {
        let mut rng = self.rng.clone();
        let picked = match self.read_entry(key, crate::value_cold::COLD_TAG_SET)? {
            None => Ok(Vec::new()),
            Some(e) => {
                let want = count.min(crate::set::set_size(&e.value));
                let mut draws = crate::set::set_draws(&mut rng, want.saturating_mul(3).max(8));
                srandmember_from(&e.value, count, &mut draws)
            }
        };
        self.rng = rng;
        picked
    }

    /// `SRANDMEMBER key -count` — exactly `count` members, WITH
    /// repetition.
    ///
    /// # Errors
    ///
    /// [`StoreError::WrongType`] if `key` is not a set;
    /// [`StoreError::TooManyPicks`] if `count` is over
    /// [`crate::RANDOM_REPEATS_MAX`] and the set has members.
    pub fn srandmember_with_repeats(
        &mut self,
        key: &[u8],
        count: usize,
    ) -> Result<Vec<Vec<u8>>, StoreError> {
        let mut rng = self.rng.clone();
        let picked = match self.read_entry(key, crate::value_cold::COLD_TAG_SET)? {
            None => Ok(Vec::new()),
            Some(e) => {
                let n = crate::set::set_size(&e.value);
                if n > 0 && count > crate::RANDOM_REPEATS_MAX {
                    Err(StoreError::TooManyPicks)
                } else {
                    let draws = crate::set::set_draws(&mut rng, if n == 0 { 0 } else { count });
                    repeats_from(&e.value, &draws)
                }
            }
        };
        self.rng = rng;
        picked
    }

    /// Snapshot of a set's members for cross-shard algebra (SINTER/etc.).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `key` holds a value that is not
    /// a set.
    pub fn set_snapshot(&mut self, key: &[u8]) -> Result<Vec<Vec<u8>>, StoreError> {
        self.smembers(key)
    }
}

impl Store {
    /// `SINTERCARD`: how many members every set at `keys` shares, counting
    /// up to `limit` (0 for no limit). Every key's type is checked first,
    /// as Redis does, so a later wrong-typed key is an error even after a
    /// missing one; then a missing set makes the answer 0. The smallest
    /// set is walked and the others probed: nothing is copied.
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// s.sadd(b"a", &[b"1", b"2", b"3"])?;
    /// s.sadd(b"b", &[b"2", b"3", b"4"])?;
    /// assert_eq!(s.sintercard(&[b"a", b"b"], 0)?, 2);
    /// assert_eq!(s.sintercard(&[b"a", b"b"], 1)?, 1);
    /// assert_eq!(s.sintercard(&[b"a", b"none"], 0)?, 0);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when any of `keys` holds a value that
    /// is not a set.
    pub fn sintercard(&mut self, keys: &[&[u8]], limit: usize) -> Result<usize, StoreError> {
        let mut smallest = (usize::MAX, 0);
        // the members are walked in place, so a cold set comes back first
        for (i, k) in keys.iter().enumerate() {
            self.thaw(k, crate::value_cold::COLD_TAG_SET)?;
            let n = self.scard(k)?;
            if n < smallest.0 {
                smallest = (n, i);
            }
        }
        if smallest.0 == 0 {
            return Ok(0);
        }
        let value = |k: &[u8]| self.map.get(k).map(|e| &e.value);
        let others = || keys.iter().enumerate().filter(|&(i, _)| i != smallest.1);
        let limit = if limit == 0 { usize::MAX } else { limit };
        let mut n = 0;
        if let Some(walked) = value(keys[smallest.1]) {
            each_member(walked, |m| {
                if others().all(|(_, k)| value(k).is_some_and(|v| set_contains(v, m))) {
                    n += 1;
                }
                n < limit
            });
        }
        Ok(n)
    }
}

impl Store {
    /// `SUNIONCARD`: how many distinct members the sets at `keys` hold
    /// together, counting up to `limit` (0 for no limit). Every key's type
    /// is checked first. Each set is walked in turn and a member counted
    /// only when no set before it holds it, so nothing is copied; with
    /// many keys that probes more than building the union would.
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// s.sadd(b"a", &[b"1", b"2", b"3"])?;
    /// s.sadd(b"b", &[b"3", b"4"])?;
    /// assert_eq!(s.sunioncard(&[b"a", b"b"], 0)?, 4);
    /// assert_eq!(s.sunioncard(&[b"a", b"b", b"none"], 2)?, 2);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when any of `keys` holds a value that
    /// is not a set.
    pub fn sunioncard(&mut self, keys: &[&[u8]], limit: usize) -> Result<usize, StoreError> {
        for k in keys {
            self.thaw(k, crate::value_cold::COLD_TAG_SET)?;
            self.scard(k)?;
        }
        let value = |k: &[u8]| self.map.get(k).map(|e| &e.value);
        let limit = if limit == 0 { usize::MAX } else { limit };
        let mut n = 0;
        for (i, k) in keys.iter().enumerate() {
            let Some(walked) = value(k) else { continue };
            each_member(walked, |m| {
                if !keys[..i].iter().any(|e| value(e).is_some_and(|v| set_contains(v, m))) {
                    n += 1;
                }
                n < limit
            });
            if n >= limit {
                break;
            }
        }
        Ok(n)
    }

    /// `SDIFFCARD`: how many members of the first set no other set at
    /// `keys` holds, counting up to `limit` (0 for no limit). Every key's
    /// type is checked first, the first set's absence included. Nothing
    /// is copied.
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// s.sadd(b"a", &[b"1", b"2", b"3"])?;
    /// s.sadd(b"b", &[b"3", b"4"])?;
    /// assert_eq!(s.sdiffcard(&[b"a", b"b"], 0)?, 2);
    /// assert_eq!(s.sdiffcard(&[b"none", b"a"], 0)?, 0);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when any of `keys` holds a value that
    /// is not a set.
    pub fn sdiffcard(&mut self, keys: &[&[u8]], limit: usize) -> Result<usize, StoreError> {
        for k in keys {
            self.thaw(k, crate::value_cold::COLD_TAG_SET)?;
            self.scard(k)?;
        }
        let value = |k: &[u8]| self.map.get(k).map(|e| &e.value);
        let limit = if limit == 0 { usize::MAX } else { limit };
        let mut n = 0;
        if let Some((first, rest)) = keys.split_first()
            && let Some(walked) = value(first)
        {
            each_member(walked, |m| {
                if !rest.iter().any(|e| value(e).is_some_and(|v| set_contains(v, m))) {
                    n += 1;
                }
                n < limit
            });
        }
        Ok(n)
    }
}

/// Membership in a set value; `false` for any other type.
fn set_contains(v: &Value, m: &[u8]) -> bool {
    match v {
        Value::Set(s) => s.contains(m),
        Value::SegSet(s) => s.contains_key(m),
        Value::SmallSetInline(s) => s.contains(m),
        _ => false,
    }
}

/// Each member of a set value to `f`, until it answers `false`.
fn each_member(v: &Value, mut f: impl FnMut(&[u8]) -> bool) {
    match v {
        Value::Set(s) => {
            s.iter().all(|m| f(m.as_slice()));
        }
        Value::SegSet(s) => {
            s.keys().all(|m| f(m.as_slice()));
        }
        Value::SmallSetInline(s) => {
            s.iter().all(f);
        }
        _ => {}
    }
}

/// SRANDMEMBER over a sharded set: rejection-probe via the weighted
/// random walk; degenerate huge counts fall back to the copy regime
/// like the flat path.
/// One member per draw from a set value, repeats allowed.
fn repeats_from(v: &Value, draws: &[u64]) -> Result<Vec<Vec<u8>>, StoreError> {
    Ok(match v {
        Value::SmallSetInline(s) => {
            let all: Vec<&[u8]> = s.iter().collect();
            draws.iter().map(|d| all[(*d as usize) % all.len()].to_vec()).collect()
        }
        Value::Set(s) => draws
            .iter()
            .filter_map(|d| {
                s.iter_from_slot(*d as usize).next().map(kevy_bytes::SmallBytes::to_vec)
            })
            .collect(),
        Value::SegSet(s) => {
            draws.iter().filter_map(|d| s.rand_entry(*d).map(|(m, ())| m.to_vec())).collect()
        }
        _ => return Err(StoreError::WrongType),
    })
}

/// `SRANDMEMBER key count` over a set value `v`, with the draws taken.
fn srandmember_from(
    v: &Value,
    count: usize,
    draws: &mut Vec<u64>,
) -> Result<Vec<Vec<u8>>, StoreError> {
    match v {
        Value::SmallSetInline(s) => {
            let mut all: Vec<Vec<u8>> = s.iter().map(<[u8]>::to_vec).collect();
            let k = crate::set::shuffle_prefix(&mut all, count, draws);
            all.truncate(k);
            Ok(all)
        }
        Value::Set(s) => {
            let n = s.len();
            if count >= n {
                return Ok(s.iter().map(kevy_bytes::SmallBytes::to_vec).collect());
            }
            if count * 4 >= n {
                // Wanting most of the set: copying beats rejecting.
                let mut all: Vec<Vec<u8>> = s.iter().map(kevy_bytes::SmallBytes::to_vec).collect();
                let k = crate::set::shuffle_prefix(&mut all, count, draws);
                all.truncate(k);
                return Ok(all);
            }
            let pick = |d: u64| s.iter_from_slot(d as usize).next().map(|m| m.as_slice());
            let all = s.iter().map(kevy_bytes::SmallBytes::as_slice);
            Ok(distinct_picks(count, draws, pick, all))
        }
        Value::SegSet(s) => Ok(seg_srandmember(s, count, draws)),
        _ => Err(StoreError::WrongType),
    }
}

fn seg_srandmember(
    s: &crate::seg_map::SegMap<()>,
    count: usize,
    draws: &mut Vec<u64>,
) -> Vec<Vec<u8>> {
    if count.saturating_mul(4) >= s.len() {
        let mut all: Vec<Vec<u8>> = s.keys().map(kevy_bytes::SmallBytes::to_vec).collect();
        let k = crate::set::shuffle_prefix(&mut all, count, draws);
        all.truncate(k);
        return all;
    }
    let pick = |d: u64| s.rand_entry(d).map(|(m, ())| m.as_slice());
    distinct_picks(count, draws, pick, s.keys().map(kevy_bytes::SmallBytes::as_slice))
}

/// `count` distinct members (`count` below the set's size): one random
/// member per draw, repeats skipped, and when the draws run out first,
/// the rest taken at random from the members not yet picked, so the
/// answer always holds exactly `count`.
fn distinct_picks<'a>(
    count: usize,
    draws: &mut Vec<u64>,
    pick: impl Fn(u64) -> Option<&'a [u8]>,
    all: impl Iterator<Item = &'a [u8]>,
) -> Vec<Vec<u8>> {
    let mut seen: alloc::collections::BTreeSet<&[u8]> = alloc::collections::BTreeSet::new();
    let mut out: Vec<&[u8]> = Vec::with_capacity(count);
    while out.len() < count {
        let Some(d) = draws.pop() else { break };
        if let Some(m) = pick(d)
            && seen.insert(m)
        {
            out.push(m);
        }
    }
    if out.len() < count {
        let mut rest: Vec<&[u8]> = all.filter(|m| !seen.contains(m)).collect();
        let k = crate::set::shuffle_prefix(&mut rest, count - out.len(), draws);
        out.extend_from_slice(&rest[..k]);
    }
    out.into_iter().map(<[u8]>::to_vec).collect()
}

#[cfg(test)]
mod tests {
    use super::distinct_picks;
    use alloc::vec::Vec;

    #[test]
    fn picks_that_keep_repeating_are_topped_up_to_the_count() {
        let members: Vec<Vec<u8>> = (0..50u8).map(|i| alloc::vec![i]).collect();
        let all = || members.iter().map(Vec::as_slice);
        let mut draws: Vec<u64> = (0..30).collect();
        let got = distinct_picks(10, &mut draws, |_| Some(&members[7][..]), all());
        let mut d = got.clone();
        d.sort();
        d.dedup();
        assert_eq!((got.len(), d.len()), (10, 10));
        assert!(got.contains(&alloc::vec![7]));
        // no draws at all still answers the count
        let got = distinct_picks(5, &mut Vec::new(), |_| None, all());
        assert_eq!(got.len(), 5);
    }
}
