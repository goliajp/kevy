//! The table catalog's own write hook.
//!
//! Split from the index hook because the two conditions differ: a table that
//! declares columns and no index is legal, and its rows are as declared as
//! any other. Hanging the representation off `IDX_NONEMPTY` made a
//! convenience of implementation into a precondition of the feature — the
//! rows silently kept the general form, and the end-to-end measurement read
//! as "the packed row barely helps" when nothing had been packed at all.

use kevy_store::Store;
use kevy_store::packed_row::ColumnNames;

use crate::key_walk::KeyWalk;
use crate::state::Ctx;

/// Give a row under a declared prefix the packed representation.
///
/// The store cannot decide this: which table a key belongs to is the
/// catalog's answer and the catalog lives here. This is the same prefix walk
/// the index hook above already does, so a key outside every declared table
/// costs one comparison per table and nothing else.
///
/// Off unless `Store::set_packed_rows` is on. The conversion reads the row
/// back and builds a buffer, so it is paid once per row — at its FIRST write,
/// which for a bulk load is every row. That is where the cost shows, and it
/// is measured on the load axis rather than argued about.
pub(crate) fn on_write(ctx: &Ctx<'_>, store: &mut Store, key: &[u8]) {
    if !store.packed_rows_enabled() {
        return;
    }
    let mut bf = ctx.shard.packing.borrow_mut();
    let Some((_, names)) = bf.tables(ctx).iter().find(|(prefix, _)| key.starts_with(prefix)) else {
        return;
    };
    store.pack_row(key, names);
}

/// One table's un-packed rows, and how far through them this shard is.
///
/// The index backfill's shape, for the same reason: a declaration has to
/// reach rows that already exist, and there can be two million of them.
#[derive(Debug)]
pub(crate) struct PackJob {
    names: ColumnNames,
    walk: KeyWalk,
}

/// This shard's packing backfill, and its tables' column names.
#[derive(Debug, Default)]
pub(crate) struct PackBackfill {
    /// The table-catalog generation these jobs were built from.
    generation: u64,
    jobs: Vec<PackJob>,
    /// Each declared table's prefix and column names, built once per
    /// catalog generation. Every row of a table is packed on this one
    /// list, so the rows share it instead of each holding a copy.
    tables: Vec<(Vec<u8>, ColumnNames)>,
    /// The generation `tables` was built from; `None` before the first.
    tables_generation: Option<u64>,
    /// The generation the store's stamped prefixes were set from.
    stamps_generation: Option<u64>,
}

impl PackBackfill {
    /// The declared tables, rebuilt only when the catalog has changed.
    fn tables(&mut self, ctx: &Ctx<'_>) -> &[(Vec<u8>, ColumnNames)] {
        let generation = ctx.state.catalogs.table_gen();
        if self.tables_generation != Some(generation) {
            self.tables = ctx.state.catalogs.table().map_or_else(Vec::new, |tables| {
                let names =
                    |t: &kevy_index::TableSpec| t.columns.iter().map(|(n, _)| n.clone()).collect();
                tables.iter().map(|t| (t.prefix.clone(), names(t))).collect()
            });
            self.tables_generation = Some(generation);
        }
        &self.tables
    }
}

/// Keys converted per tick — the index backfill's batch, so the two
/// backfills a declaration starts cost the same per tick.
const BATCH: usize = 2048;

/// Tick hook: pack the rows a declaration did not reach.
///
/// `on_write` only ever sees rows written after the table existed. Three
/// ordinary sequences leave rows behind it: declaring a table over an
/// existing keyspace, restoring from a snapshot (whose loader installs rows
/// without going through the dispatcher), and a row nothing writes again.
/// For a representation whose whole purpose is memory, that is most of the
/// population.
pub(crate) fn on_tick(ctx: &Ctx<'_>, store: &mut Store) {
    if !store.packed_rows_enabled() {
        return;
    }
    let mut bf = ctx.shard.packing.borrow_mut();
    let generation = ctx.state.catalogs.table_gen();
    if bf.generation != generation {
        bf.jobs = start_jobs(bf.tables(ctx));
        bf.generation = generation;
    }
    let Some(job) = bf.jobs.iter_mut().find(|j| !j.walk.is_done()) else { return };
    let keys = job.walk.next_batch(store, BATCH);
    let names = job.names.clone();
    drop(bf);
    for key in &keys {
        store.pack_row(key, &names);
    }
}

/// Keep a write stamp for the rows of every declared table, and move the
/// stamp clock to the wall clock.
///
/// Runs every tick whether or not a table exists, so dropping the last
/// table stops the stamping. A replica leaves the clock to the primary's
/// clock records, which arrive in its stream ahead of the writes they
/// date: a replica catching up dates rows by when they were written, not
/// by when it caught up.
pub(crate) fn sync_stamps(ctx: &Ctx<'_>, store: &mut Store, replica: bool) {
    let mut bf = ctx.shard.packing.borrow_mut();
    let generation = ctx.state.catalogs.table_gen();
    if bf.stamps_generation != Some(generation) {
        let prefixes: Vec<Vec<u8>> = bf.tables(ctx).iter().map(|(p, _)| p.clone()).collect();
        store.set_stamped_prefixes(prefixes);
        bf.stamps_generation = Some(generation);
    }
    if !replica {
        store.set_stamp_clock(crate::table_runtime::unix_secs());
    }
}

/// Now, in whole Unix seconds.
pub(crate) fn unix_secs() -> u32 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.map_or(0, |d| u32::try_from(d.as_secs()).unwrap_or(u32::MAX))
}

/// A snapshot load put rows in place without the write hook, after any
/// walk this shard ran: walk every table again at the next tick.
pub(crate) fn on_snapshot_loaded(ctx: &Ctx<'_>) {
    ctx.shard.packing.borrow_mut().generation = u64::MAX;
}

/// Start a walk over each declared table's keys on THIS shard. Live
/// writes from now on hit `on_write` first and pack there; `pack_row` is a
/// no-op on a row that is already packed, so the two cannot fight.
fn start_jobs(tables: &[(Vec<u8>, ColumnNames)]) -> Vec<PackJob> {
    tables
        .iter()
        .map(|(prefix, names)| PackJob { names: names.clone(), walk: KeyWalk::new(prefix) })
        .collect()
}

#[cfg(test)]
mod tests;
