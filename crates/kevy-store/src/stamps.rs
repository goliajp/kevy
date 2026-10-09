//! Row write stamps: for the keys under chosen prefixes, the second they
//! were last written, kept in the keyspace table's stamp lane (four bytes a
//! slot, allocated once a prefix is chosen).
//!
//! The owner sets the prefixes and the clock: live (the wall clock, read
//! as each row is written) while serving as a primary, or a fixed second
//! while replaying a log or following a primary, set from their clock
//! records. The store stamps on its own. A write
//! is seen where every write is seen, as the row is about to change, but
//! the slot a new key takes does not exist yet then. So the key waits,
//! with the clock as it was, and is stamped at the next change of another
//! key, the next clock change or the next read of a stamp — by then the
//! write is done. A key gone by then is simply not stamped.

use kevy_map::KevyMap;

#[cfg(not(feature = "std"))]
use crate::nostd_prelude::*;
use crate::{Entry, SmallBytes, Store};

/// The rows under a prefix against their write stamps (see
/// [`Store::row_freshness`]).
///
/// ```
/// let mut s = kevy_store::Store::new();
/// s.set_stamped_prefixes(vec![b"t:".to_vec()]);
/// s.set_stamp_clock(100);
/// s.hset(b"t:1", &[(b"f", b"v")])?;
/// let f = s.row_freshness(b"t:", 101_000);
/// assert_eq!((f.rows, f.not_written_since, f.unstamped, f.oldest_secs), (1, 1, 0, 100));
/// assert_eq!(s.row_freshness(b"none:", 0), kevy_store::RowFreshness::default());
/// # Ok::<(), kevy_store::StoreError>(())
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct RowFreshness {
    /// Live keys under the prefix.
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// s.set_stamped_prefixes(vec![b"t:".to_vec()]);
    /// s.set_stamp_clock(100);
    /// s.hset(b"t:1", &[(b"f", b"v")])?;
    /// s.hset(b"t:2", &[(b"f", b"v")])?;
    /// s.hset(b"u:1", &[(b"f", b"v")])?;
    /// assert_eq!(s.row_freshness(b"t:", 0).rows, 2);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    pub rows: u64,
    /// Of those, the ones last written before the second the moment asked
    /// about falls in (a stamp is a whole second).
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// s.set_stamped_prefixes(vec![b"t:".to_vec()]);
    /// s.set_stamp_clock(100);
    /// s.hset(b"t:1", &[(b"f", b"v")])?;
    /// // written at second 100: not since any moment in second 101
    /// assert_eq!(s.row_freshness(b"t:", 101_000).not_written_since, 1);
    /// assert_eq!(s.row_freshness(b"t:", 100_999).not_written_since, 0, "the same second");
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    pub not_written_since: u64,
    /// Of those, the ones with no stamp: written before stamps were kept,
    /// or replayed from a log that carried no clock. Counted apart from
    /// old ones, since their age is not known.
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// s.hset(b"t:old", &[(b"f", b"v")])?;
    /// s.set_stamped_prefixes(vec![b"t:".to_vec()]);
    /// let f = s.row_freshness(b"t:", 0);
    /// assert_eq!((f.rows, f.unstamped), (1, 1));
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    pub unstamped: u64,
    /// The earliest stamp among them, in Unix seconds; 0 when none has one.
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// s.set_stamped_prefixes(vec![b"t:".to_vec()]);
    /// s.set_stamp_clock(100);
    /// s.hset(b"t:1", &[(b"f", b"v")])?;
    /// s.set_stamp_clock(300);
    /// s.hset(b"t:2", &[(b"f", b"v")])?;
    /// assert_eq!(s.row_freshness(b"t:", 0).oldest_secs, 100);
    /// assert_eq!(s.row_freshness(b"none:", 0).oldest_secs, 0);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    pub oldest_secs: u32,
}

/// What the keyspace table carries while stamps are kept.
#[derive(Debug, Default)]
pub(crate) struct Stamps {
    prefixes: Vec<Vec<u8>>,
    clock: u32,
    /// Read the wall clock at each write instead of `clock`.
    live: bool,
    waiting: Option<(SmallBytes, u32)>,
    /// Bumped whenever the prefixes change, so a writer of clock records
    /// knows when to carry them again.
    epoch: u32,
}

impl Stamps {
    /// `key` is about to change.
    #[inline]
    pub(crate) fn note(&mut self, map: &mut KevyMap<SmallBytes, Entry>, key: &[u8]) {
        if self.waiting.as_ref().is_some_and(|(k, _)| k.as_slice() == key) {
            return;
        }
        self.settle(map);
        if self.prefixes.iter().any(|p| key.starts_with(p)) {
            self.waiting = Some((SmallBytes::from_slice(key), self.now()));
        }
    }

    /// The second a write now gets.
    fn now(&self) -> u32 {
        if self.live { wall_secs() } else { self.clock }
    }

    /// Stamp the key that is waiting, if it still exists.
    pub(crate) fn settle(&mut self, map: &mut KevyMap<SmallBytes, Entry>) {
        let Some((key, secs)) = self.waiting.take() else { return };
        if let Some(slot) = map.find_slot(key.as_slice())
            && let Some(s) = map.stamp_mut(slot)
        {
            *s = secs;
        }
    }

    /// The key waiting to be stamped and the second it will get.
    pub(crate) fn waiting(&self) -> Option<(&[u8], u32)> {
        self.waiting.as_ref().map(|(k, s)| (k.as_slice(), *s))
    }

    /// The whole keyspace went.
    pub(crate) fn reset(&mut self) {
        self.waiting = None;
    }
}

/// The wall clock in whole Unix seconds.
fn wall_secs() -> u32 {
    u32::try_from(crate::stream::now_unix_ns() / 1_000_000_000).unwrap_or(u32::MAX)
}

impl Store {
    /// Keep a write stamp for every key under one of `prefixes` from now on;
    /// an empty list stops stamping. Keys already present keep the stamps
    /// they have (0 for one never stamped).
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// s.set_stamped_prefixes(vec![b"t:".to_vec()]);
    /// s.set_stamp_clock(1_700_000_000);
    /// s.hset(b"t:1", &[(b"f", b"v")])?;
    /// s.hset(b"other", &[(b"f", b"v")])?;
    /// assert_eq!(s.row_stamp(b"t:1"), Some(1_700_000_000));
    /// assert_eq!(s.row_stamp(b"other"), Some(0), "outside every prefix");
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    pub fn set_stamped_prefixes(&mut self, prefixes: Vec<Vec<u8>>) {
        let map = &mut self.map;
        let (clock, live, epoch) = match map.stamps_and_table() {
            (Some(st), _) if st.prefixes == prefixes => return,
            (Some(st), table) => {
                st.settle(table);
                (st.clock, st.live, st.epoch.wrapping_add(1))
            }
            (None, _) => (0, false, 1),
        };
        if prefixes.is_empty() {
            map.stamps = None;
            return;
        }
        map.table_mut().enable_stamps();
        map.stamps = Some(Box::new(Stamps { prefixes, clock, live, waiting: None, epoch }));
    }

    /// The stamped prefixes and their epoch (it moves whenever they change),
    /// while stamps are kept.
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// s.set_stamped_prefixes(vec![b"t:".to_vec()]);
    /// let (prefixes, epoch) = s.stamped_prefixes().unwrap();
    /// assert_eq!(prefixes, [b"t:".to_vec()]);
    /// s.set_stamped_prefixes(vec![b"t:".to_vec()]);
    /// assert_eq!(s.stamped_prefixes().unwrap().1, epoch, "the same prefixes keep the epoch");
    /// ```
    pub fn stamped_prefixes(&self) -> Option<(&[Vec<u8>], u32)> {
        self.map.stamps.as_deref().map(|s| (s.prefixes.as_slice(), s.epoch))
    }

    /// The second written into stamps from now on (Unix time, or 0 for
    /// "not known"), until the clock is set again.
    pub fn set_stamp_clock(&mut self, secs: u32) {
        if let (Some(st), table) = self.map.stamps_and_table()
            && (st.live || st.clock != secs)
        {
            st.settle(table);
            (st.clock, st.live) = (secs, false);
        }
    }

    /// Stamp each write with the wall clock as it happens, from now on.
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// s.set_stamped_prefixes(vec![b"t:".to_vec()]);
    /// s.set_stamp_clock_live();
    /// s.hset(b"t:1", &[(b"f", b"v")])?;
    /// assert!(s.row_stamp(b"t:1").is_some_and(|secs| secs > 1_700_000_000));
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    pub fn set_stamp_clock_live(&mut self) {
        if let (Some(st), table) = self.map.stamps_and_table()
            && !st.live
        {
            st.settle(table);
            st.live = true;
        }
    }

    /// The clock stamps take, while stamps are kept.
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// assert_eq!(s.stamp_clock(), None);
    /// s.set_stamped_prefixes(vec![b"t:".to_vec()]);
    /// s.set_stamp_clock(5);
    /// assert_eq!(s.stamp_clock(), Some(5));
    /// ```
    #[inline]
    pub fn stamp_clock(&self) -> Option<u32> {
        self.map.stamps.as_deref().map(Stamps::now)
    }

    /// The second `key` was last written; `Some(0)` when that is not known,
    /// `None` when there is no such key or no stamps are kept.
    pub fn row_stamp(&mut self, key: &[u8]) -> Option<u32> {
        let (st, table) = self.map.stamps_and_table();
        if let Some(st) = st {
            st.settle(table);
        }
        table.stamp(table.find_slot(key)?)
    }

    /// Every key with a known stamp, as `(key, second)`; the key waiting
    /// to be stamped is given with the clock its write saw.
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// s.set_stamped_prefixes(vec![b"t:".to_vec()]);
    /// s.set_stamp_clock(7);
    /// s.hset(b"t:1", &[(b"f", b"v")])?;
    /// let mut seen = Vec::new();
    /// s.for_each_row_stamp(|k, secs| seen.push((k.to_vec(), secs)));
    /// assert_eq!(seen, [(b"t:1".to_vec(), 7)]);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    pub fn for_each_row_stamp(&self, mut f: impl FnMut(&[u8], u32)) {
        let waiting = self.map.stamps.as_deref().and_then(Stamps::waiting);
        for (k, secs) in self.map.stamped() {
            if waiting.is_none_or(|(w, _)| w != k.as_slice()) {
                f(k.as_slice(), secs);
            }
        }
        if let Some((k, secs)) = waiting
            && secs != 0
            && self.map.find_slot(k).is_some()
        {
            f(k, secs);
        }
    }

    /// How the live keys under `prefix` stand against their write stamps:
    /// how many, how many last written before `since_ms` (Unix ms), how
    /// many never stamped, and the oldest stamp. One pass over the table.
    ///
    /// ```
    /// let mut s = kevy_store::Store::new();
    /// s.set_stamped_prefixes(vec![b"t:".to_vec()]);
    /// s.set_stamp_clock(100);
    /// s.hset(b"t:1", &[(b"f", b"v")])?;
    /// s.set_stamp_clock(200);
    /// s.hset(b"t:2", &[(b"f", b"v")])?;
    /// let f = s.row_freshness(b"t:", 150_000);
    /// assert_eq!((f.rows, f.not_written_since, f.unstamped, f.oldest_secs), (2, 1, 0, 100));
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    pub fn row_freshness(&mut self, prefix: &[u8], since_ms: u64) -> RowFreshness {
        let (st, table) = self.map.stamps_and_table();
        if let Some(st) = st {
            st.settle(table);
        }
        let now = crate::now_ns();
        let mut f = RowFreshness::default();
        for slot in 0..table.capacity() {
            let Some((k, e)) = table.slot(slot) else { continue };
            if !k.as_slice().starts_with(prefix) || e.is_expired_at(now) {
                continue;
            }
            f.rows += 1;
            match table.stamp(slot).unwrap_or(0) {
                0 => f.unstamped += 1,
                secs => {
                    // a stamp is a whole second, so a row stamped in the
                    // second `since_ms` falls in counts as written since
                    f.not_written_since += u64::from((u64::from(secs) + 1) * 1000 <= since_ms);
                    if f.oldest_secs == 0 || secs < f.oldest_secs {
                        f.oldest_secs = secs;
                    }
                }
            }
        }
        f
    }

    /// Set `key`'s stamp as it was recorded elsewhere (a snapshot, a
    /// rewritten log); false when there is no such key. The stamp lane is
    /// made if need be: a load runs before the prefixes are chosen.
    pub fn set_row_stamp(&mut self, key: &[u8], secs: u32) -> bool {
        let (st, table) = self.map.stamps_and_table();
        if let Some(st) = st {
            st.settle(table);
        }
        table.enable_stamps();
        let Some(slot) = table.find_slot(key) else { return false };
        table.stamp_mut(slot).map(|s| *s = secs).is_some()
    }
}

#[cfg(test)]
mod tests {
    use crate::Store;

    fn stamped() -> Store {
        let mut s = Store::new();
        s.set_stamped_prefixes(vec![b"t:".to_vec()]);
        s
    }

    /// A write takes the clock as it was when the write happened, even when
    /// the clock moves before anything reads the stamp.
    #[test]
    fn a_write_takes_the_clock_of_its_moment() {
        let mut s = stamped();
        s.set_stamp_clock(100);
        s.hset(b"t:1", &[(b"f", b"v")]).unwrap();
        s.set_stamp_clock(200);
        s.hset(b"t:2", &[(b"f", b"v")]).unwrap();
        assert_eq!(s.row_stamp(b"t:1"), Some(100));
        assert_eq!(s.row_stamp(b"t:2"), Some(200));
        s.set_stamp_clock(300);
        s.hdel(b"t:1", &[b"f".as_slice(), b"g".as_slice()]).unwrap();
        s.hset(b"t:2", &[(b"g", b"w")]).unwrap();
        assert_eq!(s.row_stamp(b"t:1"), None, "the last field went, and the key with it");
        assert_eq!(s.row_stamp(b"t:2"), Some(300));
    }

    /// A deleted key has no stamp; recreated, it is stamped afresh; a flush
    /// forgets the key waiting to be stamped.
    #[test]
    fn deletes_renames_and_flushes() {
        let mut s = stamped();
        s.set_stamp_clock(10);
        s.hset(b"t:a", &[(b"f", b"v")]).unwrap();
        s.del(&[b"t:a".as_slice()]);
        assert_eq!(s.row_stamp(b"t:a"), None);
        s.set_stamp_clock(20);
        s.hset(b"t:a", &[(b"f", b"v")]).unwrap();
        s.rename(b"t:a", b"t:b");
        assert_eq!(s.row_stamp(b"t:b"), Some(20), "the destination was written");
        s.hset(b"t:c", &[(b"f", b"v")]).unwrap();
        s.flushall();
        s.hset(b"x", &[(b"f", b"v")]).unwrap();
        assert_eq!(s.row_stamp(b"t:c"), None);
        assert_eq!(s.row_stamp(b"x"), Some(0), "outside every prefix");
    }

    /// A stamp read back from a snapshot is set as recorded; stopping
    /// stamping leaves writes unstamped.
    #[test]
    fn stamps_are_set_back_and_can_be_stopped() {
        let mut s = stamped();
        s.hset(b"t:1", &[(b"f", b"v")]).unwrap();
        assert!(s.set_row_stamp(b"t:1", 1_700_000_000));
        assert!(!s.set_row_stamp(b"t:none", 5));
        assert_eq!(s.row_stamp(b"t:1"), Some(1_700_000_000));
        s.set_stamped_prefixes(Vec::new());
        s.set_stamp_clock(9);
        s.hset(b"t:1", &[(b"f", b"w")]).unwrap();
        assert_eq!(s.row_stamp(b"t:1"), Some(1_700_000_000), "no longer stamped");
    }
}
