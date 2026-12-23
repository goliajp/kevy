//! The row peek as a visit: a hot row lends its field bytes, so a caller
//! that encodes a page copies each value once and allocates nothing per
//! row.

use alloc::vec::Vec;

use crate::value::Value;
use crate::{ColdBatchReader, Store, StoreError};

/// One row of [`Store::peek_hash_rows_each`]: the requested fields'
/// values, by the position of the field in the request.
///
/// ```
/// use kevy_store::{PeekFields, Store, SyncColdRead};
/// fn width(row: &PeekFields<'_>, fields: usize) -> usize {
///     (0..fields).filter_map(|j| row.get(j)).map(<[u8]>::len).sum()
/// }
/// let mut s = Store::new();
/// s.hset(b"u:1", &[(b"name".as_slice(), b"ada".as_slice()), (b"city", b"london")]).unwrap();
/// let mut total = 0;
/// s.peek_hash_rows_each(&[b"u:1"], &[b"name", b"city"], &mut SyncColdRead, |_, row| {
///     total += width(&row.unwrap().unwrap(), 2);
/// });
/// assert_eq!(total, 9);
/// ```
#[derive(Debug, Clone, Copy)]
pub struct PeekFields<'a> {
    inner: Inner<'a>,
}

#[derive(Debug, Clone, Copy)]
enum Inner<'a> {
    Hot(&'a Value, &'a [&'a [u8]]),
    Read(&'a [Option<Vec<u8>>]),
}

impl<'a> PeekFields<'a> {
    /// The value of the `j`-th requested field, `None` when the row has no
    /// such field (or `j` is past the request).
    ///
    /// ```
    /// use kevy_store::{Store, SyncColdRead};
    /// let mut s = Store::new();
    /// s.hset(b"u:1", &[(b"name".as_slice(), b"ada".as_slice())]).unwrap();
    /// let mut got = Vec::new();
    /// s.peek_hash_rows_each(&[b"u:1"], &[b"name", b"age"], &mut SyncColdRead, |i, row| {
    ///     let row = row.unwrap().unwrap();
    ///     got.push((i, row.get(0).map(<[u8]>::to_vec), row.get(1).is_some()));
    /// });
    /// assert_eq!(got, [(0, Some(b"ada".to_vec()), false)]);
    /// ```
    pub fn get(&self, j: usize) -> Option<&'a [u8]> {
        match self.inner {
            Inner::Hot(value, fields) => hot_field(value, fields.get(j)?),
            Inner::Read(vals) => vals.get(j)?.as_deref(),
        }
    }
}

fn hot_field<'a>(value: &'a Value, field: &[u8]) -> Option<&'a [u8]> {
    match value {
        Value::Hash(h) => h.get(field).map(|v| v.as_slice()),
        Value::PackedRow(r) => r.get_named(field),
        Value::SegHash(h) => h.get(field).map(|v| v.as_slice()),
        Value::SmallHashInline(h) => h.get(field),
        _ => None,
    }
}

fn is_hot_hash(value: &Value) -> bool {
    matches!(
        value,
        Value::Hash(_) | Value::PackedRow(_) | Value::SegHash(_) | Value::SmallHashInline(_)
    )
}

impl Store {
    /// [`Store::peek_hash_rows`] as a visit: `each(i, row)` once for every
    /// key, with `i` its position in `keys`, in no particular order. A hot
    /// row lends its field bytes for the call; cold rows are read in one
    /// batch through `reader` and visited after the hot ones. The result
    /// per key is the one `peek_hash_rows` gives: `Ok(None)` for a missing
    /// key, `Err` for another type or a cold row that cannot be read.
    ///
    /// ```
    /// use kevy_store::{Store, StoreError, SyncColdRead};
    /// let mut s = Store::new();
    /// s.hset(b"u:1", &[(b"name".as_slice(), b"ada".as_slice())]).unwrap();
    /// s.set(b"str", b"x".to_vec(), None, kevy_store::SetCondition::Always);
    /// let mut seen = Vec::new();
    /// let keys: [&[u8]; 3] = [b"str", b"u:1", b"gone"];
    /// s.peek_hash_rows_each(&keys, &[b"name"], &mut SyncColdRead, |i, row| {
    ///     seen.push((i, row.map(|r| r.map(|f| f.get(0).map(<[u8]>::to_vec)))));
    /// });
    /// seen.sort_by_key(|(i, _)| *i);
    /// assert_eq!(seen[0].1, Err(StoreError::WrongType));
    /// assert_eq!(seen[1].1, Ok(Some(Some(b"ada".to_vec()))));
    /// assert_eq!(seen[2].1, Ok(None));
    /// ```
    pub fn peek_hash_rows_each(
        &mut self,
        keys: &[&[u8]],
        fields: &[&[u8]],
        reader: &mut dyn ColdBatchReader,
        mut each: impl FnMut(usize, Result<Option<PeekFields<'_>>, StoreError>),
    ) {
        let mut rest: Vec<usize> = Vec::new();
        for (i, key) in keys.iter().enumerate() {
            self.purge_hash_ttl(key);
            match self.live_entry(key) {
                None => each(i, Ok(None)),
                Some(e) if is_hot_hash(&e.value) => {
                    each(i, Ok(Some(PeekFields { inner: Inner::Hot(&e.value, fields) })));
                }
                Some(_) => rest.push(i),
            }
        }
        if rest.is_empty() {
            return;
        }
        let rest_keys: Vec<&[u8]> = rest.iter().map(|&i| keys[i]).collect();
        let rows = self.peek_hash_rows(&rest_keys, fields, reader);
        for (&i, row) in rest.iter().zip(&rows) {
            let row = match row {
                Ok(Some(vals)) => Ok(Some(PeekFields { inner: Inner::Read(vals) })),
                Ok(None) => Ok(None),
                Err(e) => Err(*e),
            };
            each(i, row);
        }
    }
}
