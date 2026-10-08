//! `FILTER` on a view query and the exact count — a `#[path]` child of
//! `ops_view.rs`.

use kevy_index::{IndexValue, SortOrder, ValueTest, ViewSpec};

use super::{ViewState, rebuild, resolver, stream_virtual, sync_views};
use crate::ops_index::ShardSegs;
use crate::store::{Store, lock_write};
use crate::{KevyError, KevyResult, ValueFilter, ViewPage};

impl Store {
    /// [`Self::view_query`] over the members whose entry in the view's
    /// `ORDER BY` index passes every filter (ANDed). A filter names one of
    /// the `VALUES` fields that index declares and tests the value stored
    /// with the entry, so no row is read; the view itself stays without a
    /// predicate.
    ///
    /// ```
    /// use kevy_embedded::*;
    /// let s = Store::open(Config::default())?;
    /// let region = [(&b"region"[..], IndexValType::Str)];
    /// s.idx_create_with_values(b"by_n", b"t:", b"n", IndexValType::I64, IndexKind::Range, &region)?;
    /// for (k, n, r) in [(b"t:1", b"1", b"eu"), (b"t:2", b"2", b"us"), (b"t:3", b"3", b"eu")] {
    ///     s.hset(k, &[(b"n", n), (b"region", r)])?;
    /// }
    /// let all = ViewTree::Leaf(ViewLeaf::new(b"by_n".to_vec(), IndexValue::I64(0), IndexValue::I64(9)));
    /// s.view_create(b"v", all, b"by_n", SortOrder::Asc, ViewMode::Virtual)?;
    /// let eu = [ValueFilter::Eq { field: b"region", value: b"eu" }];
    /// let (rows, _) = s.view_query_filtered(b"v", &eu, None, 10)?;
    /// assert_eq!(rows.iter().map(|r| r.0.clone()).collect::<Vec<_>>(), [b"t:1".to_vec(), b"t:3".to_vec()]);
    /// assert_eq!(s.view_count_filtered(b"v", &eu)?, 2);
    /// # Ok::<(), kevy_embedded::KevyError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns `KevyError::NotFound` when no view named `name` is declared,
    /// and `KevyError::InvalidInput` when a filter names a field the
    /// `ORDER BY` index does not store or a bound that is not a value of
    /// that field's declared type.
    pub fn view_query_filtered(
        &self,
        name: &[u8],
        filters: &[ValueFilter<'_>],
        after: Option<&(IndexValue, Vec<u8>)>,
        limit: usize,
    ) -> KevyResult<ViewPage> {
        let limit = limit.clamp(1, 100_000);
        let mut desc = false;
        let mut all: Vec<(IndexValue, Vec<u8>)> = Vec::new();
        self.each_view_shard(name, |vs, segs| {
            desc = vs.spec.order == SortOrder::Desc;
            let tests = order_tests(&vs.spec, segs, filters)?;
            match &vs.mat {
                Some(m) if tests.is_empty() => all.extend(m.page(after, limit)),
                Some(m) => {
                    let order = resolver(segs)(&vs.spec.order_by);
                    all.extend(m.page_where(after, limit, |v, k| {
                        order.is_some_and(|s| s.passes(v, k, &tests))
                    }));
                }
                None => stream_virtual(&vs.spec, segs, &tests, after, limit, &mut all),
            }
            Ok(())
        })?;
        all.sort();
        if desc {
            all.reverse();
        }
        all.truncate(limit);
        let next = if all.len() == limit { all.last().cloned() } else { None };
        Ok((all.into_iter().map(|(v, k)| (k, v)).collect(), next))
    }

    /// How many members [`Self::view_query_filtered`] would page through
    /// with these filters, counted on every shard without building a page.
    ///
    /// # Errors
    ///
    /// As [`Self::view_query_filtered`].
    pub fn view_count_filtered(&self, name: &[u8], filters: &[ValueFilter<'_>]) -> KevyResult<u64> {
        let mut n = 0u64;
        self.each_view_shard(name, |vs, segs| {
            let tests = order_tests(&vs.spec, segs, filters)?;
            n += match &vs.mat {
                Some(m) if tests.is_empty() => m.len(),
                Some(m) => {
                    let order = resolver(segs)(&vs.spec.order_by);
                    m.count_where(|v, k| order.is_some_and(|s| s.passes(v, k, &tests)))
                }
                None => count_virtual(&vs.spec, segs, &tests),
            } as u64;
            Ok(())
        })?;
        Ok(n)
    }

    /// Run `f` on view `name` on every shard, its indexes and state brought
    /// up to date first.
    fn each_view_shard(
        &self,
        name: &[u8],
        mut f: impl FnMut(&ViewState, &ShardSegs) -> KevyResult<()>,
    ) -> KevyResult<()> {
        let mut found = false;
        for shard in self.shards.iter() {
            let mut g = lock_write(shard);
            let inner = &mut *g;
            crate::ops_index::sync_segs(&self.indexes, &mut inner.idx_segs, &mut inner.store);
            sync_views(&self.views, &mut inner.view_segs, &mut inner.idx_segs);
            let Some(i) = inner.view_segs.views.iter().position(|v| v.spec.name == name) else {
                continue;
            };
            found = true;
            if inner.view_segs.views[i].needs_rebuild {
                inner.view_segs.mark_stats_dirty();
                rebuild(&mut inner.view_segs.views[i], &inner.idx_segs);
            }
            f(&inner.view_segs.views[i], &inner.idx_segs)?;
        }
        if found { Ok(()) } else { Err(KevyError::NotFound("no such view".into())) }
    }
}

/// The filters resolved against the `VALUES` the view's `ORDER BY` index
/// declares: one stored-value position and typed test each.
fn order_tests(
    spec: &ViewSpec,
    segs: &ShardSegs,
    filters: &[ValueFilter<'_>],
) -> KevyResult<Vec<(usize, ValueTest)>> {
    if filters.is_empty() {
        return Ok(Vec::new());
    }
    let order =
        segs.segs.iter().find(|(s, _)| s.name() == spec.order_by).map(|(s, _)| s).ok_or_else(
            || KevyError::NotFound("the view's ORDER BY index is not declared".into()),
        )?;
    filters
        .iter()
        .map(|f| {
            if !order.values().iter().any(|v| v.name == f.field()) {
                return Err(not_stored(spec, order, f.field()));
            }
            crate::ops_index::claused::value_test(order, f)
        })
        .collect()
}

fn not_stored(spec: &ViewSpec, order: &kevy_index::IndexSpec, field: &[u8]) -> KevyError {
    let stored: Vec<String> =
        order.values().iter().map(|v| String::from_utf8_lossy(&v.name).into_owned()).collect();
    let has = if stored.is_empty() {
        "declares no VALUES".to_owned()
    } else {
        format!("stores: {}", stored.join(", "))
    };
    KevyError::InvalidInput(format!(
        "FILTER names field '{}', which the view's ORDER BY index '{}' does not store — it {has}",
        String::from_utf8_lossy(field),
        String::from_utf8_lossy(&spec.order_by),
    ))
}

/// A virtual view's members on this shard that pass `tests`.
fn count_virtual(spec: &ViewSpec, segs: &ShardSegs, tests: &[(usize, ValueTest)]) -> usize {
    let r = resolver(segs);
    let Some(order_seg) = r(&spec.order_by) else { return 0 };
    let mut scan = order_seg.scan(None, spec.order);
    let mut n = 0;
    while let Some((_, k)) = scan.next_entry_where(tests) {
        n += usize::from(spec.tree.contains(k, &&r));
    }
    n
}
