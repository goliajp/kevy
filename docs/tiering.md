# Transparent tiering (`[tiering]` / `with_tier_budget*`)

Tiering gives kevy a **RAM budget**: when the keyspace grows past it,
the coldest values spill to a per-boot value log on disk and page back
in on access. Keys and metadata stay in RAM — so **RAM bounds how many
keys you can hold, disk bounds how much data** — and every command
keeps its exact semantics on a cold key. There is no second API, no
"cold namespace", and no cache-miss error to handle: a cold key is an
ordinary key that costs one positional disk read the first time you
materialize it.

```toml
# kevy.toml
[tiering]
budget = "auto"        # or "70%" or "4gb"
```

```rust
let store = Store::open(Config::default()
    .with_dir("/var/lib/kevy")
    .with_tier_budget(3 << 30))?;   // 3 GB RAM budget, embedded
```

Tiering is **off by default**. With no `[tiering]` section (and no
`with_tier_budget*` call) the engine's paths are byte-identical to an
untiered build — that is a gated claim, not a hope.

## What it is — and what it is not

- **It is a RAM budget.** Values past the budget's demote watermark
  move to a value log (`<data>/tier/`), leaving a stub inside the
  entry's existing value slot — no extra heap. The value's RAM is
  fully reclaimed; the key, its TTL, its type, and its LRU history
  stay resident.
- **It is not durability.** The AOF remains the sole durable truth,
  and tiering adds **zero new crash-safety surface by construction**:
  the value log is a **per-boot spill area** — deleted when the store
  opens, rebuilt during replay — so it is never part of what a crash
  can lose. Your crash guarantees are exactly
  [persistence.md](persistence.md)'s; the tiered persistence suite
  additionally pins the two paths where tiering and persistence
  meet (rewrite/snapshot on a mostly-cold store, and boot past the
  budget).
- **It is not eviction.** A demoted key is still present — `EXISTS`
  says 1, `SCAN` returns it, `TTL` counts down, `GET` answers. The
  eight `maxmemory` delete-eviction policies keep their exact
  semantics; if you set `maxmemory` too, it stays the hard
  delete-eviction backstop above the tier budget. Demotion emits
  **zero** keyspace events (it is not a write and not an eviction —
  clients treat `evicted` as key removal); it counts in a separate
  `demotions_total` gauge, never in `evicted_keys`.
- **The index floor is not spillable — know it before picking a
  budget.** Indexes, views and stored `VALUES` columns stay resident
  (they are what makes cold rows cheap to find), so for an index-heavy
  store the reachable RAM saving is bounded by everything **except**
  that floor. A budget below the floor drives the demote target to 0:
  the tier spills everything spillable once and can then do nothing
  more — visible as `tier_effective_target:0` in `INFO`, and new
  index declarations are refused by name. Size the budget from the
  floor formulas in the budget model below, not from the raw data
  size.

## Enabling it

Server — any of the config surfaces, same key:

```toml
[tiering]
budget = "auto"              # 0.70 x the detected memory bound
# budget = "70%"             # percent of the detected bound
# budget = "4gb"             # absolute
# spill_dir = "/fast/nvme"   # optional; default <data_dir>/tier/
```

```console
kevy --tiering-budget 4gb          # CLI
KEVY_TIER_BUDGET=4gb kevy          # env
kevy-cli CONFIG SET tiering-budget 6gb   # live: budget CHANGES only
```

`CONFIG SET tiering-budget` re-resolves on the next shard tick (the
`maxmemory` precedent). Turning tiering on or off, and moving the
spill dir, need a restart — the value-log lifecycle is boot-scoped.

Embedded — behind the `tier` cargo feature (in the default set;
requires `persist`, since the spill area needs a data dir):

```rust
Config::default().with_tier_budget(bytes)      // absolute
Config::default().with_tier_budget_auto()      // 0.70 x detected bound
Config::default().with_tier_budget_percent(50) // percent of the bound
```

A memory-only store (`mem://`, or a `Config` without a data dir) and
the wasm build **reject** the tiering config with a named error at
open — there is no disk to spill to, and a silently-ignored budget
would be a wrong answer wearing a successful boot.

`auto` = 0.70 × the detected memory bound: on Linux,
`min(cgroup v2 memory.max, /proc/meminfo MemAvailable)`; on macOS,
`hw.memsize` (a hand-bound `sysctl` in `kevy-sys`, the workspace's one
sanctioned OS boundary). The bound is **re-probed on the shard tick**,
so a container whose limit is resized adjusts live. A host where no
bound is detectable refuses `auto`/percent at boot, by name — use an
absolute budget.

## The budget model

One budget for the whole process, split evenly across shards. Each
shard holds `used_memory` to a unified watermark:

```
demote target = budget·19/20 − index_reserved_bytes − overhead − growth reserve
```

- **Indexes and views are the premium fixed layer** — they are never
  spilled (they are the access paths that make cold rows cheap to
  find), so their bytes are subtracted off the top. If the index floor
  alone exceeds the budget, `IDX.CREATE` / `TABLE.DECLARE` **refuse**
  with a named error rather than admitting an index the budget cannot
  hold.
- **Cold keys are charged once, from the moment they are inserted.**
  A key's slot in the keyspace table and its key bytes are part of
  `used_memory` whether its value is hot or cold, so a demotion takes
  the value's bytes off and leaves the key's; the target does not
  subtract the stubs again. When the fixed floors exceed the 19/20 line
  the effective target saturates to 0 — visible in `INFO`, not hidden.
- **The overhead is measured, not assumed.** Receive rings, connection
  buffers, allocator overhead, an index holding more than it reports:
  the server reads what the allocator holds live (kevy-alloc's own
  figures; on a build with the system allocator, glibc's `mallinfo2` or
  macOS's zone statistics) once a second while RSS is past half the
  budget, and whatever `used_memory` and the index floor do not cover
  is taken off the target (`tier_overhead_bytes`).
- **Each shard keeps working memory that never spills.** The value log
  holds up to 256 KiB of raw values per shard, samples for the next
  file's compression dictionary, and the AOF holds its write buffers.
  Both are live, so they reach the target through
  `tier_overhead_bytes`. A budget that does not clear them across all
  shards drives `tier_effective_target` to 0 with every value already
  cold, and growing writes stay refused (`tier_refusing_writes:1`).
  A two-shard server with the AOF on measured about 1 MB of it once the
  samples were full; size the budget well above that.
- **The write backlog takes at most an eighth of the budget.** A
  primary (or a replica, which keeps one for promotion) and a server
  with `[feed]` on keep a copy of every applied write in a per-shard
  ring that cannot be demoted. On a tiered server the rings together are
  held to an eighth of the budget, whatever `replication_buffer_size`
  and `feed_buffer_size` say, with 64 KiB a shard at least; the boot log
  names the cap when it applies. A replica that falls further behind
  than that catches up through a snapshot.
- **The keyspace table's next growth is set aside before it lands.**
  The table doubles; within the last eighth before a doubling, the
  bytes it will add are reserved, so demotion makes room first. A
  mapped table hands its pages back as it empties into the new one, so
  a growth costs what it adds and never both tables at once.
- The 19/20 factor is the hysteresis band: demotion starts above it
  and stops below it, so the store does not oscillate on the line.
- Spilling is **budgeted**: at most 32 records per demotion call, with
  continuation on the shard tick — a single `SET` never funds an
  unbounded synchronous spill storm.

### What the budget bounds: the process

The budget is a bound on **resident memory**, RSS ≤ budget × 1.05, not
only on the store's own accounting. Two things stand between the two,
and a separate thread in the server (never a shard) handles them:

- **Freed memory the allocator keeps.** A demoted value leaves a hole
  where it sat. The server's allocator, kevy-alloc, returns every 4 KiB
  page that holds nothing live on the shard tick, and a compaction pass
  copies values out of sparse spans so their pages empty too
  ([alloc.md](alloc.md)). On a build with the system allocator
  (`--no-default-features`), the blocks go back to glibc's free lists
  and stay resident until the allocator is asked to return whole pages:
  when RSS exceeds what is live by more than 1% of the budget, the
  server trims the heap (`malloc_trim`), at most once a second — once
  every five seconds after a trim that found next to nothing whole to
  return.
- **Live memory past the line.** If what the process holds live stays
  past budget × 1.05 for two consecutive readings a second apart —
  demotion has nothing left it can demote — every shard refuses growing
  writes with `-OOM command not allowed when the process holds more
  memory than the tiering budget allows` until it falls back under.
  Reads, deletes and every other shrinking command keep working.

On the system allocator, the reading and the trim lock each allocator
arena while they walk it (milliseconds on a fragmented heap), which is
why they run on
their own thread and only when RSS calls for them; `heap_walk_us_total`
and `heap_trim_us_total` say what they cost. The embedded store does
not run this thread: an embedded process's RSS is its host's.

Measured on a 16-core x86_64 Linux box on the system allocator (glibc 2.41), D1's rows (five
fields, one of 900 bytes) at ten million rows on a 3 GiB budget, before
any index: RSS at the end of the load went from 1.30 × budget to
0.99 ×, and its peak during the load from 1.30 × to 1.10 ×. What remains
is the keyspace table's last doubling: the eight shards' tables double
within a second of each other, 0.6 GB at once on a 3 GiB budget, paid
for by demoting rows whose blocks the allocator hands back only as
their neighbours are freed too, over the following seconds. At ten
million keys the table is 1.2 GB of the budget. The hash-workload
gate (`bench/tierrssgate.sh`, 600,000 rows on 256 MiB) holds RSS at
1.00–1.05 × budget through load, cold reads and overwrite where the
previous release reached 1.33 ×.

### RAM per key, hot vs cold

```
hot  key ≈ today's cost (entry + key + value)
cold key ≈ 96 B (entry overhead) + key heap bytes     # value fully reclaimed
```

The cold-key formula is gated at ±20 % against measured RSS
(`bench/memgate.sh`). Two consequences worth planning around, both
from the capacity model:

- **A ~64 B value can never tier profitably** — the stub is about as
  big as the value. Values below the 64-byte spill threshold are
  never spilled. The data:RAM ratio grows linearly with value size;
  every capacity gate names its value size for exactly this reason.
- **Measured, 2026-08-05.** The ratio curve is no longer only a model.
  Same budget and keys, only the value size varied (`INFO Tiering`'s
  `stub_bytes` is the floor doing the work):

  | value size | data:RAM achieved |
  |---:|---:|
  | 256 B | **2.65×** |
  | 1 KiB | **10.43×** |
  | 4 KiB | **39.2×** (full scale, 2 GB budget, 80 GB of data) |

  The floor is ~96 B per entry at a 9-byte key (~143 B at a 48-byte
  key), flat across every scale tested, which makes the ceiling
  predictable: **max data:RAM ≈ value_size / (96 B + key heap)**. That
  predicts 2.67× / 10.7× / 42.7× for the three rows above. An
  interactive version of this formula lives at
  <https://kevy.golia.jp/capacity/>.

  **What that 96 B is matters for where the lever is.** It is the
  keyspace entry (`ENTRY_OVERHEAD`: the inline key cell plus the
  `Entry`), which **every** key pays whether it is tiered or not — the
  cold stub itself is 24 B inline and owns no heap. Tiering returns the
  value and can never return the key that names it, so no tiering knob
  moves this number; only the store's entry layout does, and that
  changes what every key costs in every workload.

  **At 256 B the budget is not merely tight, it is unholdable**:
  `used_memory` crosses a 16 MB budget by 200 000 entries and reaches
  77 MB at 800 000, because demoting a 256 B value frees less than the
  stub it leaves behind. Narrow records are the case to size by hand.
- **Worked example (sized from the model, not measured into it)**:
  10 M rows × ~1 KiB (≈10 GB of data) with 2
  secondary indexes + stored VALUES columns fits a **4 GB** budget:
  stub floor 10 M × ~108 B ≈ 1.1 GB, index floor 10 M × (2 × 94–105
  per index at a ~12-byte key + ~30 VALUES bytes) ≈ 2.2–2.4 GB
  ≈ 3.3–3.5 GB ≤ 4 GB. At 4 KiB values the
  ratio gate is ≥ 10× data:RAM (5 M × 4 KiB = 20 GB on a 2 GB
  budget; stub floor ≈ 540 MB). Per-key fixed costs dominate narrow
  rows: size a deployment from the formulas above — the stub and
  index floors are hard lower bounds a budget must clear before any
  value can stay hot.

## Semantics on cold keys

Every command is transparent. The stub carries the value's **type
tag**, so the whole metadata surface answers with **zero disk reads**:

- `SCAN` / `KEYS` / `RANDOMKEY` / `DBSIZE` see cold keys — there is
  one key table, so SCAN's guarantee is unchanged. `SCAN … TYPE t`
  filters from the tag without touching disk.
- `TYPE`, `EXISTS`, `TTL`/`EXPIRE`-family, `RENAME`, `DEL`,
  `PERSIST` never read the value. `DEL`/overwrite on a cold key
  credits the value log's dead-bytes and frees the stub — no read.
- **A `WRONGTYPE` refusal never pays a disk read**: type checks
  resolve from the stub before any I/O (`LPUSH` on a cold string is
  refused as cheaply as on a hot one).
- `SET`-family `NX`/`XX` read existence from the stub;
  `FLUSHALL` clears the map and resets the value log.
- Hash **field TTLs stay RAM-resident** for cold hashes and survive a
  demote/promote round trip; fields that expired while cold are purged
  at promotion.
- `WATCH` is not bumped by a demotion or promotion — tier movement is
  not a write.

These are not narrative claims: the **transparency suite** replays the
same operation sequence against a tiered and an untiered store and asserts
byte-identical replies for semantic commands — order-free replies
(`HGETALL`, `KEYS`, `SCAN`, `RANDOMKEY`, whose element order is map
order by contract) are shape-compared instead — (memory-reporting
commands are shape-compared — they legitimately differ), with
demotion points forced deterministically, never timing-dependent.
Lists, sets, sorted sets, streams and arrays are checked command by
command the same way, every key pushed to disk before each command
and each command run twice, so both the first (served) and the second
(promoting) read are compared, along with what each write records.

### Promotion policy

- A cold value **promotes on its second materializing access**. The
  first cold read serves the bytes straight from the log without
  installing them (a probation mark is stamped); the second installs.
  One stray read of an archival key does not churn the hot tier.
- **Bulk paths never promote**: hydration (`FIELDS`, `VIEW.HYDRATE`),
  index backfill, `PREFIX.DIGEST`, scope moves, exports, and
  snapshot/AOF-rewrite serialization all read cold values through a
  no-promote peek. An `IDX.CREATE` backfill over a fully-cold table
  reads one record per row and installs none of them.
- The zero-copy shared lane (`kevy_get_shared` over the C ABI) reads a
  cold value per call and never promotes — shared-lane readers pay the
  read until a normal access path promotes the key.
- `MEMORY USAGE` on a cold key reports the **stub's** RAM footprint
  (what the key actually costs you now); the original value size rides
  inside the stub for re-accounting at promotion.

## What spills

Every type spills, each value whole as one record:

- **Strings** above the 64-byte threshold.
- **Hashes** — one record carrying all the fields, which is what makes
  a cold table row cost one read, not one per field.
- **Lists, sets, sorted sets, streams and arrays** up to **256 KiB**
  of in-memory weight (`MEMORY USAGE`). A stream's record carries its
  consumer groups, pending entries and consumers; an array's keeps its
  numbers as numbers. Such a value is encoded and written, and later
  read back and decoded, whole on the shard thread, at 1.5–2 µs per
  KiB on the reference box (sorted sets read back slower), so the cap
  keeps either step within the half millisecond a tick spends
  demoting. A heavier collection stays in memory; the segmented forms
  (past 16,384 elements) are always past the cap.

Small values held inline (a short list or set kept in the key's own
slot) never spill. A read of a cold value is served from one record
read without bringing the value back; the second read brings it back,
and a write brings it back first. A command of the wrong type is
refused from the stub's type tag, without reading the record.

## `INFO` — the `# Tiering` section

Present only when tiering is enabled (an untiered server's `INFO` is
byte-identical to a build without tiering at all); identical on
server and embedded listener.

| field | meaning |
|---|---|
| `tiering_enabled` | `1` (the section is absent when off) |
| `tier_budget_bytes` | the resolved budget (auto/percent → bytes, live) |
| `tier_effective_target` | `budget·19/20 − reserved − overhead − growth reserve`, saturating at 0 — 0 means the fixed floors alone exceed the watermark |
| `cold_keys` | keys currently demoted |
| `cold_bytes` | original (pre-demotion) bytes of those values |
| `stub_bytes` | RAM the stubs of cold keys occupy — an estimate, already inside `used_memory` |
| `index_reserved_bytes` | the index/view floor subtracted from the watermark |
| `vlog_size_bytes` | value log size on disk |
| `vlog_live_bytes` | bytes still referenced (the rest is compactable) |
| `vlog_files` | value-log segment files |
| `vlog_epoch` | compaction epoch (retired-file counter) |
| `demotions_total` | values spilled since boot |
| `promotions_total` | values paged back in since boot |
| `peek_preads_total` | no-promote cold reads (one per cold **row**) |
| `batch_submissions_total` | batched cold-read submissions (hydration pages) |
| `cold_read_errors_total` | cold values that could not be read back from their spill file (the command got an error reply; nonzero means a damaged or missing spill file) |
| `compact_errors_total` | value-log compaction passes that failed (retried on the next pass) |
| `staged_reads_total` | cold reads done before their command ran, off the shard thread (server on io_uring) or with the shard unlocked (embedded) |
| `vlog_raw_bytes` | value bytes before compression, over the vlog files on disk |
| `vlog_payload_bytes` | compressed payload bytes on disk |
| `vlog_frame_header_bytes` | per-record frame headers on disk (tag + original length) |
| `vlog_dict_bytes` | compression dictionaries held in memory, one per vlog file |
| `tier_rss_line_bytes` | budget × 1.05, the RSS the server holds itself under |
| `tier_refusing_writes` | `1` while growing writes are refused for live memory past that line |
| `tier_live_bytes` | what the allocator held live at the last reading, plus the keyspace tables mapped outside it |
| `tier_overhead_bytes` | the part of that neither `used_memory` nor the index floor accounts for, taken off the target |
| `heap_walks_total` / `heap_walk_us_total` | allocator readings, and the time they took |
| `heap_trims_total` / `heap_trimmed_bytes` / `heap_trim_us_total` | heap trims, the RSS they gave back, and the time they took |

`vlog_size_bytes / cold_bytes` is the space-amplification ratio the
acceptance gate clamps at ≤ 2.0×; `peek_preads_total` is how you
verify a hydration page paid one read per row, not per field.

`(vlog_payload_bytes + vlog_frame_header_bytes) / vlog_raw_bytes` is the
compression ratio over what the vlog holds, dead records included. What
compression leaves is those two terms plus the dictionaries; the payload is
the data's own entropy plus whatever repetition the encoder did not find,
and the two cannot be told apart from inside the log. The rest of
`vlog_size_bytes` is record framing: 12 bytes and the key per record.

## Performance expectations

Stated honestly, with whether each number is measured:

- **Hot path: structurally unchanged.** The hot-value read/write path
  gains exactly one never-taken match arm. That is a statement about
  the code, not a measurement: **no gate measures the hot path of a
  tiered server today**, with tiering on or off — perfgate's angles do
  not include a tiered configuration.
- **Cold point read = one positional read** plus a CRC check and a
  decode. The `kevy-vlog` microbench measures `read_at` at 0.64–14 µs
  across record sizes (dev-box NVMe). The end-to-end SLAs the
  gate clamps — scalar p99 ≤ 100 µs embedded / ≤ 300 µs server,
  whole-hash-row materialization ≤ 200 µs / ≤ 500 µs — are **measured
  on the server side**: the envelope run holds scalar p99 at 79–171 µs
  and whole-hash-row at 145 µs across datasets from 20 GB to 120 GB on
  a 2 GB budget, with latency flat as the dataset grows 6×. The
  embedded numbers remain targets — the envelope drives the server.
- **Embedded reads a single key's cold record with the shard
  unlocked.** A command on one key takes the shard's lock, finds the
  key cold, notes where its record is (pinning the file against
  compaction), releases the lock, reads the record, and takes the lock
  again; if the key changed meanwhile, the read made under the lock
  serves it instead. Other keys on the shard are served during the
  disk read. Commands over several keys and batched hydration still
  read under the lock, stalling that shard's readers for the read —
  ~µs-class on NVMe, potentially ms-class on cloud block storage. For
  those the embedded config caps the largest spillable value at
  **256 KiB by default** (`max_spill_value`;
  `with_max_spill_value(bytes)`, 0 = unlimited) — an over-cap value
  simply stays hot. The server leaves this cap unlimited for strings
  and hashes (thread-per-core shards don't share a lock); a list, set,
  sorted set, stream or array has its own 256 KiB cap on both, for the
  reason given under [What spills](#what-spills).
- **The server reads a single key's cold record off the shard thread.** When a command on one key finds the key
  cold, its record's read goes to the ring and the shard serves other
  connections and other shards' requests meanwhile; when the read is
  in, the command runs with the record in hand. This holds whether the
  connection's own shard owns the key or the request was forwarded
  from another shard. A connection's replies, and the requests each
  shard forwards, keep their order: commands behind a waiting one wait
  with it. If the key changed while the read was out, the command
  reads under the shard as before. The io_uring reactor reads on its
  ring. The epoll reactor (used where io_uring is unavailable, such as
  under Docker's default seccomp profile) hands the read to a few
  reader threads per shard, but only when the process may use more
  cores than it has shards: next to shards that busy-poll every core, a
  reader thread waits for a time slice while its shard waits for it,
  which measured slower than reading on the shard. With the default
  `--threads` (one shard per core) epoll therefore reads on the shard;
  run fewer shards than cores to move those reads off it.
  `staged_reads_total` counts the reads served off the shard.
- **Batched hydration: one read per row.** A `FIELDS` hydration page
  or `VIEW.HYDRATE` over cold rows coalesces its reads by log
  position and submits them as one batch (io_uring: linked reads on a
  secondary ring; poller/embedded: an ordered positional-read loop).
  One read decodes **all** requested fields of a row — counters
  assert `preads == cold rows`, never `rows × fields`.
- **Index-only queries touch zero rows** — FILTER/SORT/COUNT answer
  from RAM-resident index columns, so on a fully-cold table they
  perform zero disk reads (counter-asserted). This is the reason to
  declare `VALUES` columns on a tiered table: see
  [tables.md](tables.md).
- **Spill never stalls the reactor unboundedly**: demotion is
  budgeted per call with tick continuation. The stall target
  (spill-induced p99 ≤ 1 ms) is a target only: no gate measures it
  today.
- **Idle costs converge to nearly nothing.** Two mechanisms, both
  required — an idempotent tick that repeats its work is not one that
  converges:
  - The per-tick index/view floor feed is served from a
    **generation cache**: an idle store recomputes nothing, and under
    write load every segment statistic is a running counter (O(1))
    rather than a walk over the index structures.
  - The demote sampler **backs off exponentially** when a tick's
    batch moves nothing while over target — including the
    `effective_target = 0` state, which previously guaranteed one
    full sample walk per tick forever. Any demotion (tick or write
    path) resets the backoff; the write path itself always samples
    immediately, so a fresh spillable value never waits out the
    window (bounded at ~6 s).

## Operational notes

- The value log lives under `<data>/tier/` (or `[tiering] spill_dir`),
  is **deleted at every open**, and is rebuilt as replay spills past
  the watermark. Do not back it up; do not point two stores at one
  spill dir.
- Segments rotate at 256 MiB; a sealed segment compacts when its live
  ratio falls below 50 % (space amplification ≤ 2.0× live cold bytes,
  gated). Compaction respects pins — a snapshot or AOF rewrite in
  flight keeps its segment files readable until it finishes.
- Every record carries a CRC32C; bit rot in the spill area is refused
  at read, not served.
- **Boot with dataset > budget works**: replay checks the watermark as
  it goes and spills inline instead of OOMing before tiering ever runs.
  The same inline demotion rides reshard and replica snapshot-load.
  Measured 2026-08-05 — a 2.3 GB AOF against a 64 MB budget (36×)
  replays clean, all 300 000 rows present, `used_memory` settling at
  35 MB, comfortably inside the bound.

  Boot RSS, measured 2026-10-09 on kevy 7.6.0 with kevy-alloc, the
  server's default allocator (`tiergate` L11: 64 MiB budget, 189,597
  keys replayed, 2 threads): peak `used_memory` 61,390,976 bytes
  against the 70,464,307-byte cap, peak RSS **111,394,816 bytes —
  1.66× the budget**. Replay runs before the server accepts writes, so
  the process bound's write refusal does not apply during boot: what
  holds through boot is the **logical** bound. `tiergate`'s L11 line measures boot RSS when run
  with `TIERGATE_RUN_L11=1` on a dedicated machine.
- Snapshot / `BGREWRITEAOF` / replication full-sync on a mostly-cold
  store stream cold values from the pinned log **without promoting
  anything** — peak extra RAM is one value, and zero cold values are
  lost from a rewrite. **Measured 2026-08-05, not gated:** 60 000 keys
  with 54 912 of them cold, `BGREWRITEAOF`, restart — all 60 000 back,
  every spot-checked key across the range its full length, AOF clean.
  `tiergate`'s L10 line for this is still `PENDING`, so the claim rests
  on that measurement rather than on CI.
- **`used_memory` ≤ budget × 1.05 sustained** is its own gate line
  (`tiergate` L8), including the auto-probe answering correctly in a
  cgroup container and on bare metal. It is the *logical* bound — the
  gate reports RSS beside it rather than clamping it. Measured
  2026-10-09 on kevy 7.6.0 (256 MiB budget, about 1 GB of data,
  `--threads 1`): `used_memory` 251,433,024 bytes against the
  281,857,228-byte cap, RSS 299,806,720 bytes — 1.12× the budget (the
  gate reports this as fragmentation 1.19×, RSS over `used_memory`).

## How the numbers are measured

The mechanisms on this page are covered by tests that run in this
tree. The envelope numbers (cold-read p99, value-log space
amplification under churn, the capacity ratio) are measured on a
dedicated machine by `bench/capacity-envelope.sh`.

## See also

- [tables.md](tables.md) — the TABLE.* layer tiering was designed
  with: indexes hot, rows cold, index-only queries touching zero rows.
- [persistence.md](persistence.md) — the durability contract that is
  deliberately untouched by tiering.
- [tuning.md](tuning.md) — memory knobs (`maxmemory` and friends)
  that coexist with the tier budget.
- [`bench/tiergate.sh`](../bench/tiergate.sh) /
  [`bench/capacity-envelope.sh`](../bench/capacity-envelope.sh) — the
  acceptance gate and the envelope runner behind every number quoted
  or pended on this page.
