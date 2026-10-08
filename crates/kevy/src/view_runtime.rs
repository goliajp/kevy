//! The view engine's runtime half (mirrors
//! [`crate::index_runtime`]): a process-wide [`kevy_index::ViewCatalog`]
//! behind RwLock + generation, both owned by `RuntimeState.catalogs`;
//! per-shard view states in `ShardCtx.views`, and the
//! write-hook maintenance that runs AFTER index maintenance (so the
//! membership probes see fresh segments). Callers gate both hooks on
//! the `VIEW_NONEMPTY` gate bit.

use kevy_index::{
    IndexValue, MaterializedSet, Membership, SortOrder, ValueTest, ViewMode, ViewSpec,
};
use kevy_resp::CmdError;

use crate::state::{CatalogState, Ctx, ShardCtx};

#[derive(Debug)]
struct ViewState {
    spec: ViewSpec,
    /// `Some` for materialized views.
    mat: Option<MaterializedSet>,
    /// Local rebuild scheduled (initial build / top-K underflow / an
    /// index it reads was built again).
    needs_rebuild: bool,
    /// The build of each index it reads (`reads` order) it was derived from.
    builds: Vec<u64>,
}

/// One shard's view states. Owned by `crate::state::ShardCtx`.
#[derive(Debug, Default)]
pub(crate) struct ShardViews {
    generation: u64,
    /// The index-list generation `ViewState::builds` were checked at.
    index_gen: u64,
    views: Vec<ViewState>,
    /// `reserved_bytes` generation cache — see
    /// `ShardIndexes::stats_dirty`; same contract, view half.
    stats_dirty: bool,
    reserved_cache: u64,
    /// Union of every view-referenced index name (order + leaves) —
    /// the write hook probes each exactly once per key.
    referenced: Vec<Vec<u8>>,
}

/// Write hook — call AFTER `index_runtime::on_write`, whose drain lists
/// the rows the views take in.
#[inline]
pub(crate) fn on_write(ctx: &Ctx<'_>) {
    let mut st = ctx.shard.views.borrow_mut();
    catch_up(ctx, &mut st);
}

/// Take in every row this shard's indexes took in since the last call,
/// and mark a view whose indexes were built again for a rebuild.
fn catch_up(ctx: &Ctx<'_>, st: &mut ShardViews) {
    refresh(&ctx.state.catalogs, st);
    crate::index_runtime::with_rows(ctx, |rows| {
        if st.index_gen != rows.generation() {
            for vs in st.views.iter_mut().filter(|vs| vs.mat.is_some()) {
                let builds: Vec<u64> = reads(&vs.spec).iter().map(|n| rows.build_of(n)).collect();
                if vs.builds != builds {
                    vs.needs_rebuild = true;
                    vs.builds = builds;
                }
            }
            st.index_gen = rows.generation();
        }
        if rows.wiped() {
            for vs in &mut st.views {
                if let Some(m) = &mut vs.mat {
                    m.clear();
                }
            }
        }
        take_in(st, rows);
    });
}

/// Re-evaluate each listed row against every materialized view: probe each
/// referenced index once per row, then compare bounds per view.
fn take_in(st: &mut ShardViews, rows: &crate::index_runtime::Rows<'_>) {
    let mut vals: Vec<Option<IndexValue>> = Vec::with_capacity(st.referenced.len());
    for key in rows.keys() {
        vals.clear();
        vals.extend(
            st.referenced.iter().map(|n| rows.ready(n).and_then(|s| s.key_dir()?.get(key))),
        );
        let referenced = &st.referenced;
        let lookup = |name: &[u8]| -> Option<IndexValue> {
            referenced.iter().position(|n| n == name).and_then(|i| vals[i].clone())
        };
        for vs in &mut st.views {
            let Some(mat) = &mut vs.mat else { continue };
            if vs.needs_rebuild {
                continue;
            }
            st.stats_dirty = true;
            let membership = if vs.spec.tree.contains_values(&lookup) {
                Membership::Member(lookup(&vs.spec.order_by))
            } else {
                Membership::NonMember
            };
            if mat.apply(key, membership) {
                vs.needs_rebuild = true;
            }
        }
    }
}

/// Tick hook — take in the rows the tick's drain listed, then run the
/// scheduled local rebuilds whose indexes are ready.
pub(crate) fn on_tick(ctx: &Ctx<'_>) {
    let mut st = ctx.shard.views.borrow_mut();
    catch_up(ctx, &mut st);
    let st = &mut *st;
    for vs in &mut st.views {
        // built from an index still backfilling, the set would lack the
        // rows the backfill has yet to reach, and no write brings them
        if vs.needs_rebuild && !referenced_index_building(ctx, &vs.spec) {
            rebuild_local(ctx, vs);
            st.stats_dirty = true;
        }
    }
}

/// FLUSHALL/FLUSHDB emptied the keyspace: every materialized set
/// clears with it, as `index_runtime::on_flush` resets the indexes.
pub(crate) fn on_flush(ctx: &Ctx<'_>) {
    let mut st = ctx.shard.views.borrow_mut();
    refresh(&ctx.state.catalogs, &mut st);
    let st = &mut *st;
    for vs in &mut st.views {
        if let Some(m) = &mut vs.mat {
            m.clear();
            vs.needs_rebuild = false;
            st.stats_dirty = true;
        }
    }
}

/// Σ approximate heap bytes of this shard's materialized view sets —
/// the view half of the tier's `reserved_bytes` floor feed.
/// Virtual views hold no set, so they contribute nothing.
/// Served from the generation cache.
pub(crate) fn reserved_bytes(ctx: &Ctx<'_>) -> u64 {
    let mut st = ctx.shard.views.borrow_mut();
    refresh(&ctx.state.catalogs, &mut st);
    if !st.stats_dirty {
        return st.reserved_cache;
    }
    let sum = st
        .views
        .iter()
        .map(|vs| vs.mat.as_ref().map_or(0, kevy_index::MaterializedSet::approx_bytes))
        .sum();
    st.reserved_cache = sum;
    st.stats_dirty = false;
    sum
}

/// Query access to one view's per-shard answer. For virtual views the
/// tree evaluates now; materialized views page their set. Returns
/// `(order, key)` ascending (the reduce applies DESC).
/// Only members whose ORDER BY entry passes every one of `tests` count.
pub(crate) fn shard_page(
    ctx: &Ctx<'_>,
    name: &[u8],
    tests: &[(usize, ValueTest)],
    after: Option<&(IndexValue, Vec<u8>)>,
    limit: usize,
) -> Result<Vec<(IndexValue, Vec<u8>)>, CmdError> {
    with_ready_view(ctx, name, |vs| match &vs.mat {
        Some(m) if tests.is_empty() => m.page(after, limit),
        Some(m) => crate::index_runtime::with_segment_resolver(ctx, |seg| {
            let order = seg(&vs.spec.order_by);
            m.page_where(after, limit, |v, k| order.is_some_and(|s| s.passes(v, k, tests)))
        }),
        // Virtual: stream the ORDER index in order and probe membership
        // per candidate — O(limit / selectivity) probes instead of
        // materializing the member set
        None => virtual_page(ctx, &vs.spec, tests, after, limit),
    })
}

/// How many members [`shard_page`] would page through with `tests`.
pub(crate) fn shard_count(
    ctx: &Ctx<'_>,
    name: &[u8],
    tests: &[(usize, ValueTest)],
) -> Result<u64, CmdError> {
    with_ready_view(ctx, name, |vs| match &vs.mat {
        Some(m) if tests.is_empty() => m.len() as u64,
        Some(m) => crate::index_runtime::with_segment_resolver(ctx, |seg| {
            let order = seg(&vs.spec.order_by);
            m.count_where(|v, k| order.is_some_and(|s| s.passes(v, k, tests))) as u64
        }),
        None => crate::index_runtime::with_segment_resolver(ctx, |seg| {
            let Some(order_seg) = seg(&vs.spec.order_by) else { return 0 };
            let mut scan = order_seg.scan(None, vs.spec.order);
            let mut n = 0u64;
            while let Some((_, k)) = scan.next_entry_where(tests) {
                n += u64::from(vs.spec.tree.contains(k, &seg));
            }
            n
        }),
    })
}

/// Run `f` on view `name` once every index it reads is ready and its set,
/// if materialized, is rebuilt.
fn with_ready_view<R>(
    ctx: &Ctx<'_>,
    name: &[u8],
    f: impl FnOnce(&ViewState) -> R,
) -> Result<R, CmdError> {
    let mut st = ctx.shard.views.borrow_mut();
    catch_up(ctx, &mut st);
    let st = &mut *st;
    let vs = st.views.iter_mut().find(|v| v.spec.name == name).ok_or("ERR no such view")?;
    if referenced_index_building(ctx, &vs.spec) {
        return Err(CmdError::Wire("INDEXBUILDING view's base index is still building"));
    }
    if vs.needs_rebuild {
        rebuild_local(ctx, vs);
        st.stats_dirty = true;
    }
    Ok(f(vs))
}

/// Per-shard stats for LIST/VERIFY: (members, bytes, order_excluded,
/// building) — virtual views report a fresh evaluation's cardinality.
pub(crate) fn shard_stats(ctx: &Ctx<'_>, name: &[u8]) -> Result<(u64, u64, u64, bool), CmdError> {
    let mut st = ctx.shard.views.borrow_mut();
    catch_up(ctx, &mut st);
    let st = &mut *st;
    let vs = st.views.iter_mut().find(|v| v.spec.name == name).ok_or("ERR no such view")?;
    match &vs.mat {
        Some(m) => Ok((m.len() as u64, m.approx_bytes(), m.order_excluded(), vs.needs_rebuild)),
        None => {
            let spec = vs.spec.clone();
            let n = eval_with_order(ctx, &spec).len() as u64;
            Ok((n, 0, 0, false))
        }
    }
}

/// Force a local rebuild (VIEW.REBUILD).
pub(crate) fn schedule_rebuild(shard: &ShardCtx, name: &[u8]) {
    let mut st = shard.views.borrow_mut();
    for vs in &mut st.views {
        if vs.spec.name == name {
            vs.needs_rebuild = true;
        }
    }
}

fn refresh(catalogs: &CatalogState, st: &mut ShardViews) {
    let generation = catalogs.view_gen();
    if st.generation == generation {
        return;
    }
    st.stats_dirty = true;
    let cat = catalogs.view();
    let mut next = Vec::new();
    if let Some(cat) = cat {
        for spec in cat.iter() {
            match st.views.iter().position(|v| v.spec == *spec) {
                Some(i) => next.push(st.views.swap_remove(i)),
                None => {
                    // only a materialized view keeps a set; every other mode reads at query time
                    let mat = match spec.mode {
                        ViewMode::Materialized { top_k } => {
                            Some(MaterializedSet::new(top_k, spec.order))
                        }
                        _ => None,
                    };
                    let (needs_rebuild, builds) = (mat.is_some(), Vec::new());
                    next.push(ViewState { spec: spec.clone(), mat, needs_rebuild, builds });
                }
            }
        }
    }
    st.views = next;
    st.generation = generation;
    // a new view records the builds it reads at the next catch-up
    st.index_gen = u64::MAX;
    let mut referenced: Vec<Vec<u8>> = Vec::new();
    for vs in &st.views {
        if vs.mat.is_none() {
            continue; // virtual views don't ride the write hook
        }
        let mut add = |n: &[u8]| {
            if !referenced.iter().any(|r| r == n) {
                referenced.push(n.to_vec());
            }
        };
        add(&vs.spec.order_by);
        vs.spec.tree.each_leaf(&mut |l| add(&l.index));
    }
    st.referenced = referenced;
}

/// Order-driven virtual page (see the call site).
fn virtual_page(
    ctx: &Ctx<'_>,
    spec: &ViewSpec,
    tests: &[(usize, ValueTest)],
    after: Option<&(IndexValue, Vec<u8>)>,
    limit: usize,
) -> Vec<(IndexValue, Vec<u8>)> {
    crate::index_runtime::with_segment_resolver(ctx, |seg| {
        let Some(order_seg) = seg(&spec.order_by) else {
            return Vec::new();
        };
        let cursor = after.map(|(v, k)| kevy_index::Cursor::new(v.clone(), k.clone()));
        let mut out = Vec::with_capacity(limit.min(256));
        let mut scan = order_seg.scan(cursor.as_ref(), spec.order);
        while let Some((v, k)) = scan.next_entry_where(tests) {
            if spec.tree.contains(k, &seg) {
                out.push((v.clone(), k.to_vec()));
                if out.len() == limit {
                    break;
                }
            }
        }
        out
    })
}

/// Evaluate membership + order for every member on this shard.
fn eval_with_order(ctx: &Ctx<'_>, spec: &ViewSpec) -> Vec<(IndexValue, Vec<u8>)> {
    crate::index_runtime::with_segment_resolver(ctx, |seg| {
        let members = spec.tree.eval(&seg);
        members
            .into_iter()
            .filter_map(|k| seg(&spec.order_by).and_then(|s| s.key_dir()?.get(&k)).map(|v| (v, k)))
            .collect()
    })
}

fn rebuild_local(ctx: &Ctx<'_>, vs: &mut ViewState) {
    let spec = vs.spec.clone();
    let Some(mat) = &mut vs.mat else {
        vs.needs_rebuild = false;
        return;
    };
    mat.clear();
    let mut rows = eval_with_order(ctx, &spec);
    rows.sort();
    if let ViewMode::Materialized { top_k } = spec.mode
        && top_k > 0
    {
        // the rows a DESC view keeps are the largest: cut from that end
        if spec.order == SortOrder::Desc {
            rows.reverse();
        }
        rows.truncate((top_k + top_k / 4) as usize);
    }
    for (v, k) in rows {
        mat.apply(&k, Membership::Member(Some(v)));
    }
    vs.needs_rebuild = false;
}

/// A view is unanswerable while ANY referenced index (leaves + the
/// order index) is still backfilling — the resolver hides Building
/// segments, and an empty leaf would silently misreport membership.
fn referenced_index_building(ctx: &Ctx<'_>, spec: &ViewSpec) -> bool {
    reads(spec).iter().any(|n| crate::index_runtime::segment_building(ctx, n))
}

/// The indexes a view reads: its order index, then its leaves.
fn reads(spec: &ViewSpec) -> Vec<Vec<u8>> {
    let mut names: Vec<Vec<u8>> = vec![spec.order_by.clone()];
    spec.tree.each_leaf(&mut |l| names.push(l.index.clone()));
    names
}

#[cfg(test)]
mod tests;
