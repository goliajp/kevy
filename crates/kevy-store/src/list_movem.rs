//! `LMOVEM` (Redis 8.10): several elements moved between two lists in one
//! call — taken from one end of the source first, then pushed onto one
//! end of the destination.

#[cfg(not(feature = "std"))]
use crate::nostd_prelude::*;
use crate::value::Value;
use crate::{ListEnd, Store, StoreError};

/// How many elements an `LMOVEM` moves, and in what order.
///
/// ```
/// let m = kevy_store::ListMoveMany::at_most(2).in_bulk();
/// assert!(m.bulk && !m.exact);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct ListMoveMany {
    /// At most this many (`COUNT`), or exactly this many (`EXACTLY`).
    ///
    /// ```
    /// use kevy_store::{ListEnd, ListMoveMany, Store};
    /// let mut s = Store::new();
    /// s.rpush(b"src", &[b"a", b"b"])?;
    /// assert_eq!(ListMoveMany::at_most(5).count, 5);
    /// s.lmovem(b"src", b"dst", ListEnd::Left, ListEnd::Right, ListMoveMany::at_most(5))?;
    /// assert_eq!(s.llen(b"dst")?, 2, "at most five: both moved");
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    pub count: usize,
    /// `EXACTLY`: none at all when the source holds fewer.
    ///
    /// ```
    /// use kevy_store::{ListEnd, ListMoveMany, Store};
    /// let mut s = Store::new();
    /// s.rpush(b"src", &[b"a", b"b"])?;
    /// s.lmovem(b"src", b"dst", ListEnd::Left, ListEnd::Right, ListMoveMany::exactly(3))?;
    /// assert_eq!((s.llen(b"src")?, s.llen(b"dst")?), (2, 0));
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    pub exact: bool,
    /// `BULK`: the elements keep the order they had in the source;
    /// otherwise (`OBO`) each is pushed in the order it was taken.
    ///
    /// ```
    /// use kevy_store::{ListEnd, ListMoveMany};
    /// let taken = vec![b"a".to_vec(), b"b".to_vec()]; // taken from the left
    /// let obo = ListMoveMany::at_most(2);
    /// assert_eq!(obo.push_order(taken.clone(), ListEnd::Left, ListEnd::Left), taken);
    /// let bulk = obo.in_bulk();
    /// assert!(bulk.bulk);
    /// assert_eq!(bulk.push_order(taken, ListEnd::Left, ListEnd::Left), [b"b".to_vec(), b"a".to_vec()]);
    /// ```
    pub bulk: bool,
}

impl ListMoveMany {
    /// `COUNT n`: up to `n` elements, each pushed in the order it was taken.
    ///
    /// ```
    /// let m = kevy_store::ListMoveMany::at_most(3);
    /// assert_eq!((m.count, m.exact, m.bulk), (3, false, false));
    /// ```
    #[must_use]
    pub const fn at_most(count: usize) -> Self {
        Self { count, exact: false, bulk: false }
    }

    /// `EXACTLY n`: `n` elements, or none when the source holds fewer.
    ///
    /// ```
    /// let m = kevy_store::ListMoveMany::exactly(3);
    /// assert_eq!((m.count, m.exact, m.bulk), (3, true, false));
    /// ```
    #[must_use]
    pub const fn exactly(count: usize) -> Self {
        Self { count, exact: true, bulk: false }
    }

    /// `BULK`: the moved elements keep the order they had in the source.
    ///
    /// ```
    /// assert!(kevy_store::ListMoveMany::exactly(2).in_bulk().bulk);
    /// ```
    #[must_use]
    pub const fn in_bulk(self) -> Self {
        Self { bulk: true, ..self }
    }

    /// The order elements taken from `from`'s end (in the order they were
    /// taken) are pushed onto `to`'s end, one by one: `OBO` as taken, `BULK`
    /// laid so the block keeps the order it had in the source.
    ///
    /// ```
    /// use kevy_store::{ListEnd, ListMoveMany};
    /// let bulk = ListMoveMany::at_most(2).in_bulk();
    /// let taken = vec![b"c".to_vec(), b"b".to_vec()]; // taken from the right
    /// assert_eq!(bulk.push_order(taken, ListEnd::Right, ListEnd::Right), [b"b".to_vec(), b"c".to_vec()]);
    /// ```
    pub fn push_order(&self, mut taken: Vec<Vec<u8>>, from: ListEnd, to: ListEnd) -> Vec<Vec<u8>> {
        if self.bulk {
            // the block in its source order, then laid so the pushes keep it
            if from == ListEnd::Right {
                taken.reverse();
            }
            if to == ListEnd::Left {
                taken.reverse();
            }
        }
        taken
    }
}

impl Store {
    /// `LMOVEM source destination LEFT|RIGHT LEFT|RIGHT [COUNT n | EXACTLY n
    /// OBO | BULK]`: the moved elements as they now stand in the
    /// destination, left to right, or `None` when nothing moved — the
    /// source missing, or holding fewer than `EXACTLY` asks. The source's
    /// type is judged first; a missing source answers `None` whatever the
    /// destination holds. One list moved whole onto itself is rearranged in
    /// place, keeping its deadline.
    ///
    /// ```
    /// use kevy_store::{ListEnd, ListMoveMany, Store};
    /// let mut s = Store::new();
    /// s.rpush(b"s", &[b"a", b"b", b"c"])?;
    /// let obo = ListMoveMany::at_most(2);
    /// let moved = s.lmovem(b"s", b"d", ListEnd::Left, ListEnd::Left, obo)?;
    /// assert_eq!(moved, Some(vec![b"b".to_vec(), b"a".to_vec()]));
    /// let exact = ListMoveMany::exactly(2).in_bulk();
    /// assert_eq!(s.lmovem(b"s", b"d", ListEnd::Left, ListEnd::Left, exact)?, None);
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WrongType`] when `src` or `dst` holds a value that
    /// is not a list; nothing moves.
    pub fn lmovem(
        &mut self,
        src: &[u8],
        dst: &[u8],
        from: ListEnd,
        to: ListEnd,
        how: ListMoveMany,
    ) -> Result<Option<Vec<Vec<u8>>>, StoreError> {
        let len = self.llen(src)?;
        if len == 0 {
            return Ok(None);
        }
        self.thaw(dst, crate::value_cold::COLD_TAG_LIST)?;
        if let Some(e) = self.live_entry(dst)
            && !matches!(e.value, Value::List(_) | Value::SegList(_) | Value::SmallListInline(_))
        {
            return Err(StoreError::WrongType);
        }
        if how.exact && len < how.count {
            return Ok(None);
        }
        let n = how.count.min(len);
        if src == dst && n == len {
            return self.lmovem_whole(src, from, to, how, len).map(Some);
        }
        let mut taken = Vec::with_capacity(n);
        self.list_pop_each(src, n, from, |e| taken.push(e.into_owned()))?;
        let pushes = how.push_order(taken, from, to);
        let refs: Vec<&[u8]> = pushes.iter().map(Vec::as_slice).collect();
        match to {
            ListEnd::Left => self.lpush(dst, &refs)?,
            ListEnd::Right => self.rpush(dst, &refs)?,
        };
        Ok(Some(as_landed(pushes, to)))
    }

    /// A list moved whole onto itself: the arrangement the take and the
    /// pushes would leave, written over the elements where they are.
    fn lmovem_whole(
        &mut self,
        key: &[u8],
        from: ListEnd,
        to: ListEnd,
        how: ListMoveMany,
        len: usize,
    ) -> Result<Vec<Vec<u8>>, StoreError> {
        let mut taken = self.lrange(key, 0, -1)?;
        if from == ListEnd::Right {
            taken.reverse();
        }
        let landed = as_landed(how.push_order(taken, from, to), to);
        for (i, v) in landed.iter().enumerate().take(len) {
            self.lset(key, i as i64, v)?;
        }
        Ok(landed)
    }
}

/// The pushed elements as they stand in the destination, left to right.
fn as_landed(mut pushes: Vec<Vec<u8>>, to: ListEnd) -> Vec<Vec<u8>> {
    if to == ListEnd::Left {
        pushes.reverse();
    }
    pushes
}
