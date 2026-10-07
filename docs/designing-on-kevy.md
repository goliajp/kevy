# Designing your application on kevy

kevy is a **serving engine**: the primary data store for
applications that would otherwise put their operational model on a
relational database and cache in front of it. This page is the map —
what the engine gives you, the rules that bound it, and where each
capability lives.

If you're migrating from an RDS, read this page first, then work
through [the cookbook](cookbook.md) recipe by recipe.

## What the engine gives you

| Area | What it carries | Where |
|---|---|---|
| **Operations** | Every op on every surface: server (RESP), embedded (in-process), Lua, atomic blocks, pipelines — one command table, so the surfaces answer alike. | docs/verb-reference.md |
| **Atomicity & durability** | Single-shard atomic blocks, deterministic-order all-shard blocks, appendfsync × atomic-commit matrix, per-block fsync barriers. | docs/persistence.md |
| **Tables & indexes** | `TABLE.DECLARE` with typed columns (`i64` / `f64` / `str`), and declared secondary indexes of five kinds: `range`, `unique`, `text` (CJK bigram + BM25), `ann` (HNSW) and `agg` (write-time GROUP BY); an index can also be partitioned by value across shards (`PARTITION global`). Maintained in the write path, so they never drift; one-hop hydration (`FIELDS`); rebuilt from the rows by backfill. | docs/tables.md, docs/indexes.md, docs/text-search.md, docs/vector-search.md |
| **Views & algebra** | Named compositions over indexes (virtual / materialized top-K), zset/set algebra with full Redis semantics. | docs/views.md |
| **Flow** | CDC feed with `(generation, offset)` cursors (the built-in outbox), blocking pops, hash-field TTLs, snapshot read views, the embedded read-only RESP listener. | docs/cdc.md, docs/embedded-listener.md |
| **Testing** | Every stated number is measured; crash-consistency tests kill the server mid-write; a 30M-key mixed-stack soak. | [PERFORMANCE.md](https://github.com/goliajp/kevy/blob/develop/PERFORMANCE.md) |
| **Availability** | Replication with acknowledged offsets and heartbeats, planned handover (`FAILOVER`) and crash failover (quorum election, write authority only from an election, fork discard), and the opt-in consistency ladder: `WAIT`, read-your-writes tokens (`REPL.TOKEN`/`REPL.WAIT`), bounded staleness (`-STALE`), quorum-lease write fencing. | docs/availability.md, docs/replication.md |

## The rules kevy keeps

Three rules keep kevy from becoming a worse RDS:

**The Redis contract does not change.** Every Redis op kevy
implements behaves exactly like Redis. Capabilities Redis does not
have never change the semantics of an existing verb, never leak
internal keyspace into `SCAN`/`KEYS`/`DBSIZE`, and live in their own
command namespaces (`IDX.*`, `VIEW.*`, `FEED.*`, `PREFIX.*`,
`TABLE.*`).

**Additions are derived data the engine can own.** A capability gets
in only if it is derived data with a lifecycle the engine can own:
declare → maintain → verify → rebuild. Indexes, views, feeds and
digests all pass that test. Stored app logic doesn't.

**The server executes declared access paths; it does not plan.** No
query language, no planner, no joins, no server-side validation, no
triggers. The moment the engine starts *deciding* how to answer a
question instead of *executing a declared access path*, it's an RDS —
a worse one. SQL schemas and queries are compiled on the client
(`kevy-sql`, `kevy-cli --kevy sql`) into declarations and index
queries.

## Considered and refused

Each of these has a covered answer — the need is real, the feature
is the wrong shape:

| You might ask for | Use instead |
|---|---|
| SQL / query DSL | explicit index APIs + [cookbook](cookbook.md) |
| Query planner / auto index selection | `IDX.EXPLAIN` (diagnostic only) |
| Joins | one-hop hydration (`FIELDS`, `VIA`) + app-side assembly |
| Foreign keys / cascades | atomic blocks, prefix bulk ops, CDC consumers |
| CHECK constraints | reads inside atomic blocks (app evaluates, engine commits atomically) |
| JSON-path queries | hash fields ARE the column model |
| Triggers / write-path UDFs | CDC consumers — after commit, decoupled, replayable |
| GROUP BY / aggregation pipelines at query time | `KIND agg` indexes, which keep the groups up to date on every write |
| Time travel | snapshots + CDC retention (recovery-point contract) |
| Transactional outbox | unnecessary — the feed IS the outbox |
| WHERE without an index | deliberately absent: model the access path or don't ship it |

## Performance and correctness targets

These lines only ever get stricter (measured values in
[PERFORMANCE.md](https://github.com/goliajp/kevy/blob/develop/PERFORMANCE.md)):

- Throughput: each build is measured beside the previous one on the
  same machine, and may not lose more than 8% throughput, or spend more
  than 3% more instructions or 5% more cycles per operation.
- Hydrated row-list page p99 < 1ms; view page < 1ms; write fan-out
  through index+view hooks p99 < 200µs — on one server carrying the
  full stack.
- IDX.QUERY p99 < 2ms @ 1M rows; MATCH p95 < 20ms @ 1M docs;
  KNN p95 < 30ms with recall@10 ≥ 0.90 @ 1M×128d.
- Crash honesty: kill -9 mid-write → replay → derived state identical
  to a fresh rebuild. Restore point = snapshot + `(gen, offset)`.
- A feature you do not use costs nothing: with no indexes, views or
  feeds declared, the write path does no work for them.

## Where to start

1. Model your prefixes and access paths ([cookbook §1-2](cookbook.md)).
2. Bulk load, then declare indexes ([migration guide](migration.md)).
3. Compose views for your hot lists ([views](views.md)).
4. Wire your event consumers to the feed ([CDC](cdc.md)).
5. Verify with digests (`PREFIX.DIGEST`, `kevy-cli --kevy diff`).
6. When one node stops being enough, add replicas and pick your rung
   on the consistency ladder ([availability](availability.md)).
