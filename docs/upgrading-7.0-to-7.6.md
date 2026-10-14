# Upgrading from 7.0 to 7.6

The short version: **a wire client needs no code change, and a 7.0 data
directory opens as it is.** 7.6 is the release after 7.0.0; there were no
7.1 to 7.5 releases, so everything below is new to anyone coming from 7.0.

Look at these before you swap the binary:

- Integer arguments are read the way Redis reads them. `01`, `+1` and
  `-0` used to be accepted by most commands and are now refused
  ([§2](#2-integer-arguments-are-read-as-redis-reads-them)).
- `SAVE` now replies once the snapshot is on disk, and `BGSAVE` /
  `BGREWRITEAOF` answer with Redis's texts instead of `+OK`
  ([§3](#3-replies-that-changed)).
- Going back to 7.0 needs a step if you used the array type, `XNACK` or
  the new hash and string commands (§15).
- `PREFIX.DIGEST` answers differently from every earlier release, so a
  migration check must compute both sides with 7.6 (§5).

7.6 adds 78 commands (§1), including Redis 8.8's array type; moves cold
lists, sets, sorted sets, streams and arrays to disk under tiering, and
reads cold values off the shard thread (§6); and fixes defects that had
been losing or changing data, some since 1.x (§14).

```toml
kevy-embedded = "7.6.0"
```

## TL;DR — what to do

| If you… | What changes | § |
|---|---|---|
| send integer arguments with a leading `+`, a leading zero, or `-0` | refused with `ERR value is not an integer or out of range` | 2 |
| match on reply or error texts | several now read as Redis's | 3 |
| rely on `SAVE` returning before the write, or on `BGSAVE` answering `+OK` | `SAVE` waits for the disk; `BGSAVE` answers `Background saving started` | 3 |
| use keyspace notifications on streams | the events now match Redis's | 4 |
| compare `PREFIX.DIGEST` values across versions | 7.6 values differ from every earlier release | 5 |
| run a tiered server | collections up to 256 KiB move to disk too; cold reads leave the shard thread | 6 |
| search Chinese, Japanese or Korean text | one character finds every document holding it; width and composition variants match; `TYPO` leaves these terms exact | 7 |
| read `IDX.VERIFY`'s `coerce_failures` | it now counts the rows that fail to parse at the moment of the call | 7 |
| run Lua scripts | scripts run in Redis 8.10's environment, so reading or creating an undefined global is refused; the instruction budget is per script; luna-core 4.0.2 fixes a JIT crash | 8 |
| set `KEVY_AOF`, `KEVY_PACKED_ROWS` or `[lua] allow_dialects` | an unknown value now stops the server at startup | 9 |
| use the SQL functions (`kevy-cli --kevy sql`) | `\|\|` binds as in PostgreSQL; overflows are errors | 10 |
| script kevy-cli | a few exit codes and messages changed | 11 |
| run kevy-mcp | admin commands need `--allow-writes` | 12 |
| use a kevy crate as a Rust library | additions only, one deprecation, one approved exception | 13 |
| may go back to 7.0 or 6.4 | see what the directory may hold | 15 |

## What carries over

- The wire protocol, every command 7.0 had, and its replies except those
  listed in §2 and §3.
- The data directory: 7.6 opens a 7.0 (and 6.x) directory without a
  conversion step.
- The Rust API: nothing that compiled against 7.0 stops compiling,
  except code that matches exhaustively on `kevy_verbs::Effect` (§13).

## 1. Commands added

78 commands, which bring kevy to 287. Each is in
[verb-reference.md](verb-reference.md) with its syntax, cost and how it
compares with Redis.

| Group | Commands |
|---|---|
| String | `BITFIELD` `BITFIELD_RO` `DELEX` `DIGEST` `INCREX` `LCS` `MSETEX` `MSETNX` `SUBSTR` |
| Key | `EXPIRETIME` `PEXPIRETIME` `SORT` `SORT_RO` |
| Hash | `HEXPIREAT` `HEXPIRETIME` `HGETDEL` `HGETEX` `HPEXPIRETIME` `HSETEX` `HSTRLEN` |
| List | `BLMOVE` `BLMOVEM` `BLMPOP` `LMOVEM` `LMPOP` `LPUSHX` `RPUSHX` |
| Set | `SDIFFCARD` `SINTERCARD` `SMISMEMBER` `SMOVE` `SUNIONCARD` |
| Sorted set | `BZMPOP` `BZPOPMAX` `ZDIFF` `ZINTER` `ZLEXCOUNT` `ZMPOP` `ZMSCORE` `ZPOPMAX` `ZRANDMEMBER` `ZRANGEBYLEX` `ZRANGESTORE` `ZREMRANGEBYLEX` `ZREVRANGEBYLEX` `ZREVRANK` `ZUNION` |
| Stream | `XACKDEL` `XDELEX` `XNACK` |
| Geo | `GEORADIUS_RO` `GEORADIUSBYMEMBER_RO` |
| HyperLogLog | `PFADD` `PFCOUNT` `PFMERGE` |
| Array | `ARSET` `ARGET` `ARMSET` `ARMGET` `ARGETRANGE` `ARSCAN` `ARDEL` `ARDELRANGE` `ARLEN` `ARCOUNT` `ARINSERT` `ARNEXT` `ARSEEK` `ARRING` `ARLASTITEMS` `AROP` `ARGREP` `ARINFO` — see [arrays.md](arrays.md) |
| Script | `EVAL_RO` `EVALSHA_RO` |
| View | `VIEW.COUNT` |
| Other | `PUBSUB` `RESET` |

`MSETEX` across shards, and `LMOVEM` / `BLMOVEM` with the two keys on
different shards, are not atomic; put the keys in one shard with a
`{hashtag}` when they must move together.

## 2. Integer arguments are read as Redis reads them

Every integer argument is now parsed with Redis's rule: an optional `-`,
then digits, no leading zero, no `+`, and `-0` refused. Under 7.0 most
commands (`EXPIRE`, `LRANGE`, `INCRBY`, `SET … EX`, `ZRANGE`, `LPOS` and
others) accepted `01`, `+1` and `-0`. They now answer
`ERR value is not an integer or out of range`, as Redis does.

## 3. Replies that changed

**Persistence commands.** Under 7.0, `SAVE` replied `+OK` as soon as the
snapshot was frozen, before it reached the disk; `BGSAVE` and
`BGREWRITEAOF` always replied `+OK`, even when a save or rewrite was
already running and nothing was started. 7.6 answers as Redis 8.10.2
does:

| Command | When | 7.6 reply |
|---|---|---|
| `SAVE` | always | `+OK` once every shard's snapshot is on disk |
| `BGSAVE` | idle | `+Background saving started` |
| `BGSAVE` | a snapshot is running | `-ERR Background save already in progress` |
| `BGSAVE` | an AOF rewrite is running | `-ERR Another child process is active (AOF?): can't BGSAVE right now. Use BGSAVE SCHEDULE in order to schedule a BGSAVE whenever possible.` |
| `BGSAVE SCHEDULE` | an AOF rewrite is running | `+Background saving scheduled` (the snapshot starts when the rewrite ends) |
| `BGREWRITEAOF` | idle | `+Background append only file rewriting started` |
| `BGREWRITEAOF` | a snapshot is running | `+Background append only file rewriting scheduled` |
| `BGREWRITEAOF` | a rewrite is running | `-ERR Background append only file rewriting already in progress` |

A command that runs on every shard (`FLUSHALL`, a cross-shard `MSET`,
`SAVE` …) now returns the first error a shard reports; 7.0 returned
`+OK` regardless.

**An AOF the disk refuses.** When the AOF cannot be written or synced
(a full disk, a file-size limit, a read-only remount, an I/O error),
writes and `PING` answer `-MISCONF Errors writing to the AOF file:
<reason>` and reads go on, as in Redis; `INFO persistence` reports
`aof_last_write_status:err`. The bytes the file refused stay queued in
order and land once it takes them again, and `BGREWRITEAOF` still
completes, so moving the log onto a fresh file lets writes back in.
Under 7.0 writes went on answering `+OK` with the data only in memory.
Unlike Redis, `appendfsync always` does not stop the process on a failed
fsync: replies wait for the fsync, new writes get `-MISCONF`, reads are
served.

**Transactions.** Inside `MULTI`, a command is checked against the role
and disk gates when it is queued, as Redis does: a write on a read-only
replica, a write while the AOF is refused (and `PING`), a write fenced by
quorum loss or a migration, and a growing write over `maxmemory` are
answered with their error instead of `+QUEUED`, and `EXEC` then answers
`-EXECABORT`. The `maxmemory` check is made when the command runs on the
connection's own shard; for a key on another shard it is still made at
`EXEC`, in that command's slot of the reply. A `WATCH`ed `EXEC` now runs
every command an unwatched one runs; under 7.0, `PUBLISH`, `COPY`,
`RENAME`, `LMOVE`, `SMOVE`, `MSETNX`, `PUBSUB` and others answered an
error or nil in a watched transaction. And a command queued after one
that completes in several steps across shards (`COPY`, `RENAME`, …) now
sees its result.

**Error texts now read as Redis's.** `SETEX` with a non-integer,
`SPOP`'s count, `LPOS`'s `COUNT` and `MAXLEN`, `ZINTERCARD`'s numkeys,
`EVAL` with a negative numkeys, the `SLOWLOG` subcommands, `ZADD`,
`GEOADD` and `GEODIST` (in Redis's order of checks as well as its
words), a `NaN` in `WEIGHTS` (now refused), `HELLO`'s protocol and
option errors, and `SELECT` with a database other than 0
(`ERR DB index is out of range`).

**Connection details.** `HELLO … SETNAME` names the connection, and
`HELLO`'s reply reports the connection's real id, mode and role.
`SLOWLOG GET` entries carry the client's address and name. A client
name may only hold the characters `!` to `~`, as in Redis; 7.0 refused
only whitespace and control bytes, so it accepted bytes above `~`.

**Cluster ports.** On a shard's cluster port, `DEL`, `UNLINK`, `EXISTS`
and `TOUCH` with keys in different slots answer `-CROSSSLOT`, as Redis
Cluster does. The main port still runs them across shards.

**Replicas.** While a replica loads a snapshot, or has fallen past
`replica_max_staleness_ms`, it serves exactly the commands Redis flags
to run in that state; `PING` now answers `-LOADING` during the load.

**`maxclients`** counts client connections across all shards. Under 7.0
each shard had its own share, so one busy shard refused connections
while the process was below the limit, and the refused connection was
closed without a word; the connection past the limit now gets
`-ERR max number of clients reached` before the close.

**Random picks with repeats.** `SRANDMEMBER`, `HRANDFIELD` and
`ZRANDMEMBER` with a count below -1048576 answer
`ERR count is out of range, at most 1048576 picks with repeats`. Redis
has no bound and builds the whole reply.

**Streams.** `XINFO STREAM … FULL` gains `nacked-count`. `XPENDING`'s
summary form answers an empty array when every pending entry is unowned
(after `XNACK`).

**Inline commands** (a command typed as a bare line, not as a RESP
array) are read as Redis reads them: quotes and escapes are parsed, a
line may end at a bare LF, and an unterminated line longer than 64 KiB
is refused. Under 7.0 quotes were ordinary characters. A command whose
declared size passes 4 GiB is refused.

**`CONFIG GET`** lists `logfile`, `auto-aof-rewrite-bytes` and
`auto-aof-rewrite-interval-secs`, which 7.0 let you set but not read.
**`MEMORY MALLOC-STATS`** reports kevy-alloc's accounting (the fields of
`INFO allocator`) instead of a sentence about the system allocator.

### On the wire

- **RESP3 connections get RESP3's null `_`** wherever a value is absent:
  `GET` of a missing key, a missing field in `HMGET` or `MGET`, an aborted
  `EXEC`. 7.0 sent the RESP2 forms `$-1` / `*-1` on RESP3 too.
- **Doubles print as Redis prints them.** Every score, `GEOPOS` and
  `WITHCOORD` coordinate carries Redis's digits and its choice of form
  (`1.2345e-4`, `1e+20`, `13.361389338970184`); 7.0 printed plain
  decimals (`1e-300` as 302 bytes, coordinates with 17 fixed decimals).
  Under RESP3, `GEOSEARCH` and the `GEORADIUS` family send coordinates as
  doubles.
- **A string stops at 512 MiB, as in Redis.** `SETRANGE` past it answers
  `ERR string exceeds maximum allowed size (proto-max-bulk-len)`, and a
  bit offset of 2^32 or more answers `ERR bit offset is not an integer or
  out of range`. 7.0 allocated whatever the offset asked and exited when
  the allocation failed.

## 4. Keyspace notifications

On a server with more than one shard, an event raised for a key on
another shard than the subscriber's is now delivered; it never was
(since 1.23.0). String, key, pop, move and field-TTL commands publish
Redis's events in Redis's order: `SETEX`, `PSETEX` and a `SET` with a
deadline publish `set` then `expire`; `GETDEL` and `UNLINK` publish
`del`; `INCR`, `DECR` and `DECRBY` publish `incrby`; a deadline already
past publishes `del`; a write refused by `NX` / `XX`, a syntax error or
maxmemory publishes nothing.

Stream commands publish the events Redis publishes:

- `XGROUP` publishes `xgroup-<subcommand>` (`xgroup-create`,
  `xgroup-destroy`, …), and nothing when it changed nothing.
- `XREADGROUP`, `XCLAIM` and `XAUTOCLAIM` publish only
  `xgroup-createconsumer`, when they made a consumer.
- `XACK` publishes nothing, and neither does an `XDEL` that deleted
  nothing.
- An `XADD` that trimmed the stream publishes `xtrim` after `xadd`.

The array type has its own class, `a`; `A` includes it.
`CONFIG GET notify-keyspace-events` answers the letters in Redis's
order rather than as they were set. When a command empties a key, the
`del` event now comes after the last event that names the key; 7.0
sent it after the first one (an `HSETEX` that expired every field was
the visible case).

`notify-keyspace-events` still refuses Redis 8's `m` (keymiss), `o`
(overwritten) and `c` (type changed) classes, which kevy does not
implement.

## 5. Persistence and digests

- **Sorted-set scores in a rewritten AOF read back exactly.** Since
  1.0.0 an AOF rewrite wrote a non-integer score with 17 digits after
  the point, so a score like `1e-20` replayed as `0` and a very large
  one was written out in hundreds of digits. 7.6 writes the shortest
  digits that read back to the same double.
- **An `XADD` that trimmed is recorded as the exact trim it made**, so a
  replay or a replica removes the same entries.
- **New internal records.** Tables keep per-row write times (§7); the
  AOF and the replication stream carry them as `XINTERNAL.CLOCK` and
  `XINTERNAL.STAMPS` records, and a snapshot carries them in a trailer
  after the keyspace. 7.0 and 6.4 skip all three when they read a 7.6
  file (§15).
- **A repaired replay keeps transactions whole.** With
  `replay_resync = true`, a replay that skipped past damage passed the
  transaction markers that followed to the engine as commands, so a
  transaction was no longer all-or-nothing (since 4.0.0). It now stays
  whole or is dropped whole, `ReplayReport::commands` counts only what
  was applied, and the new `ReplayReport::txn_discarded` counts the
  transactions dropped.
- **`PREFIX.DIGEST` and the embedded `prefix_digest` changed.** They
  folded byte strings end to end, so data split differently (a field
  `ab` with value `c`, and a field `a` with value `bc`) gave the same
  digest (since 3.0.0). Each byte string is now framed by its length,
  and a stream's entries and consumer groups are part of the digest.
  Every value differs from every earlier release: to compare two
  servers during a migration (`kevy-cli --kevy digest` / `diff`),
  compute both sides with 7.6.

## 6. Tiering

- **The write backlog is held to an eighth of the budget.** A tiered
  primary or replica, or a tiered server with `[feed]` on, keeps its
  per-shard write backlog to an eighth of the budget across the shards,
  whatever `replication_buffer_size` and `feed_buffer_size` say. Under 7.0
  the backlog could outgrow a small budget, push every value to disk and
  leave growing writes refused for good. A replica further behind than
  the smaller backlog catches up through a snapshot.
- **Collections move to disk too.** Under 7.0 only strings and hashes
  were demoted. 7.6 also demotes lists, sets, sorted sets, streams and
  arrays whose `MEMORY USAGE` weight is at most 256 KiB, which bounds how
  long one cold read takes. A larger collection stays in memory.
- **Cold reads leave the shard thread.** On io_uring a command that needs
  a cold value submits the read and parks its connection; the shard
  serves other connections meanwhile, and the command runs when the
  bytes arrive. On epoll the same happens on a reader thread when the
  machine has more cores than the server has shards, and the read stays
  on the shard thread otherwise. The embedded store reads with the
  shard unlocked. `INFO`'s `staged_reads_total` counts these reads.
- **A cold index bucket that cannot be read fails the query.** Under 7.0
  a `MATCH` or a scalar `RANGE` over a damaged cold bucket returned its
  page with that bucket's rows silently missing. 7.6 answers
  `ERR a cold bucket of this index cannot be read (…); rebuild the index`.
- **A cold value that cannot be read back is an error, not a crash.**
  Under 7.0 a damaged or missing spill file made the read panic and took
  the shard down. 7.6 answers `ERR the value could not be read back from
  the cold tier`, leaves the key in place (it can still be deleted), and
  counts the failure in `INFO` as `cold_read_errors_total`; failed
  value-log compactions are counted as `compact_errors_total`. A rewrite,
  snapshot or reshard that meets such a value fails instead of writing a
  file without it. The Rust methods that cannot return the error keep
  their signatures and document the panic; each has a `try_` form.
- **The compaction level writes a new literal block.** From 256 literals
  on, `kevy-compress`'s high level codes literals as four interleaved
  streams, which decode about 40–70% faster. kevy itself is unaffected:
  the value log is rebuilt on every start. If you use `kevy-compress` on
  its own, frames it writes from 7.6 on cannot be read by earlier
  releases of the crate; 7.6 reads every earlier frame.

## 7. Tables and indexes

- **Text search reads Chinese, Japanese and Korean as a search engine
  does.** A text index rebuilds from the data at startup, so nothing is
  needed to pick this up; queries over these languages return more:
  - A one-character query finds every document holding the character.
    Under 7.0, `MATCH 京` found only documents where 京 stood alone, not
    東京都. Unquoted queries of two or more characters rank and match as
    before; a quoted phrase also scores the last character of each run.
  - Fullwidth letters and digits match ASCII, halfwidth katakana matches
    fullwidth, decomposed kana, hangul and accented Latin match their
    composed form, compatibility ideographs and Kangxi radicals match the
    unified ideograph, and variation selectors are ignored.
  - Han characters outside the basic block and extension A (𠮷, 々),
    kana extensions, hangul jamo and bopomofo are cut into bigrams; under
    7.0 a run of them was one word, found only whole.
  - `TYPO` no longer applies to these terms, and a `*` stem ending in one
    of these characters is matched as written (`東京都*` is the phrase
    東京都) instead of matching nothing.

  [text-search.md](text-search.md#tokenization-dictionary-free) has the
  rules. While a 7.0 replica follows a 7.6 primary (or the other way
  round), each builds its own index, so the two can answer such queries
  differently until both run 7.6.
- **Row write times.** Every row of a declared table now carries the
  second it was last written. `TABLE.VERIFY name SINCE <unix-ms>` adds a
  freshness row — how many rows were not written since that moment, how
  many carry no write time (written before the table was declared, or
  under 7.0), and the oldest write — and the embedded store has
  `Store::table_freshness`. §5 says how the times reach the AOF.
- **`IDX.VERIFY`'s `coerce_failures` counts the rows that fail to parse
  now.** Under 7.0 it was the number of excluded writes since the index
  was built, which only grew. `IDX.LIST` keeps reporting that tally.
- **`-0` is stored as `0`** in an `f64` index, so a row that changes
  from `-0` to `0` no longer leaves a stale entry.
- **A global index refuses split points of the wrong type**: an `i64`
  index given `SPLIT 1.5`, for instance. The Rust API reports it as
  `CatalogError::SplitNotOfType`.
- Defects fixed in the index engine are in §14.

- **`VIEW.QUERY … FILTER field RANGE min max | FILTER field EQ value`**
  keeps the members whose entry in the view's `ORDER BY` index passes
  every clause. `field` must be a `VALUES` field of that index; no row is
  read and the view definition still has no predicate. `VIEW.COUNT name
  [FILTER …]` returns the exact count. The embedded `Store::view_count`
  no longer stops counting at 100,000.

## 8. Lua

- **luna-core 4.0.2.** The trace JIT could run a native function held in
  an upvalue, or a table with `__call`, as if it were a Lua closure, and
  crash the process. 7.0 shipped 4.0.1, which has the defect.
- **The instruction budget is per script.** Since 1.27.0 the budget was
  set once when a VM was built and counted across every script that VM
  ran: after about 200 million instructions in total, an ordinary script
  was reported as timed out, and after that no script was limited. Each
  script now starts with the whole `time_limit_ms` budget.
- **`pcall` and `xpcall` cannot swallow a spent budget**: a script that
  runs out inside them is still stopped.
- **Scripts run in Redis 8.10's environment.** Errors end with
  `script: <sha>, on @user_script:<line>.`; `redis.call` checks the
  command, its argument count and its arguments' types; the `#!lua` line
  and its flags (`no-writes`, `allow-oom`, …) behave as in Redis; reading
  an undefined global or creating one is refused, so a script cannot
  leave state for the next; `print`, `getfenv`, `setfenv` and `newproxy`
  are gone, and `bit`, `struct`, `coroutine`, `os.clock` and
  `redis.setresp` are there. A read-only replica runs `EVAL` and
  `EVALSHA` and refuses only their writes. The script cache keeps the 500
  most recently used `EVAL` scripts; `INFO` reports
  `number_of_cached_scripts` and `evicted_scripts`.
- **`cjson.encode` keeps a string's bytes**: it turned a non-ASCII string
  into other bytes (`"é"` became `"Ã©"`).
- **Known gap:** in the Lua 5.4 and 5.5 dialects, a `__close` or `__gc`
  handler can still run after the budget is spent, and is not limited
  then. luna-core 5.0.0 closes it; kevy will take that release when it
  ships.

## 9. Configuration

- **`KEVY_AOF` and `KEVY_PACKED_ROWS` accept only on or off values**:
  `1`, `true`, `yes`, `on` and `0`, `false`, `no`, `off`. Any other value
  stops the server at startup. Under 7.0 an unknown `KEVY_AOF` meant on,
  and an unknown `KEVY_PACKED_ROWS` meant off.
- **`[lua] allow_dialects` refuses a name it does not know** at startup.
  Under 7.0 unknown names were dropped, so a list of only unknown names
  allowed every dialect.
- **`CONFIG REWRITE` keeps `packed_rows = false`.** Since 5.4.0 it was
  dropped from the rewritten file, so packed rows came back on at the
  next start.
- **`CONFIG REWRITE` escapes control characters** in the strings it
  writes (a path with a newline made the file unreadable, since 1.3.0),
  and the config reader takes TOML's `\b`, `\f`, `\uXXXX` and
  `\UXXXXXXXX` escapes, which 7.0 refused.

## 10. SQL functions

The SQL layer (`kevy-cli --kevy sql …` and the `kevy-sql` /
`kevy-scalar` crates) was checked against PostgreSQL 18.6 and MySQL 9.7
and now answers as they do (since 5.0.0 these cases were wrong):

- `||` binds more loosely than `+` and `-`, as in PostgreSQL:
  `SELECT 1 || 2 + 3` is `'15'`.
- `regexp_replace` and `regexp_split_to_array` keep every character
  around an empty match.
- Integer, date, timestamp and interval arithmetic that overflows is an
  error; 7.0 wrapped around (and a debug build panicked). The smallest
  `bigint` divided by `-1` is an error. An interval literal with a number
  too large for its field is an error.
- `NaN` sorts above every other number and equals only itself; 7.0
  treated it as equal to everything.
- A signed time of day after a date (`'2024-01-01 -5:00:00'`) is
  refused. PostgreSQL reads it as a time-zone offset, which this parser
  does not take; 7.0 read it as a negative hour and answered
  `2023-12-31 19:00:00`.
- `repeat`, `lpad` and `rpad` refuse a result past their length limit.
- `from_unixtime` returns `NULL` for a negative number and for seconds
  past 3001-01-18; `unix_timestamp` returns `0` for a time before 1970.

## 11. kevy-cli

Changes a script may notice:

- `--cluster fix` exits 1 when an open slot cannot be closed (7.0
  exited 0).
- `--cluster reshard` with the target among `--cluster-from` stops the
  reshard, as redis-cli does; 7.0 skipped the target and went on.
  Interactively, an unknown source id is reported and asked again.
- `--kevy import-csv` reports in its row count only rows written without
  an error, and says on stderr how many rows held only a key.
  `--kevy export-csv` says on stderr how many keys under the prefix were
  not hashes (7.0 wrote an empty row for each).
- `--kevy run --atomic` sends `DISCARD` when it stops inside the
  transaction, and an error inside the `EXEC` reply makes it exit 3.
- `--kevy wait-ready --table t` waits while the table has no index yet
  (7.0 answered `ready` at once).
- `--test_hint_file` exits 255 when more than 255 hints fail (7.0 wrapped
  to the count modulo 256).
- After a `--ldb` session the output mode in force before it comes back,
  so on a pipe or with `--raw` the `EVAL` reply prints raw. redis-cli
  switches to the terminal form; on a terminal the two agree.
- `--kevy delete-prefix` and `copy-prefix` match the prefix literally,
  so a `*`, `?` or `[` in it no longer reaches other keys.
- The line editor moves, deletes and transposes whole UTF-8 characters
  and places the cursor by terminal columns.
- `--help` lists the special modes, the cluster manager and `--embed`.
- The library function `kevy_cli::format_reply` renders as redis-cli
  does on a terminal (aligned indexes, `~` for sets, `#` for maps,
  non-printable bytes as `\xHH`, `(true)` / `(false)`), which changes
  the output of `--embed` and `--kevy sql`.

## 12. kevy-mcp

- Commands that change the connection's own state (`QUIT`, `MULTI`,
  `SELECT`, `HELLO` and the like) are refused in every mode, since every
  request shares one connection.
- Admin commands (`CLIENT`, `DEBUG`, `SCRIPT FLUSH` and the like) count
  as writes and need `--allow-writes`; 7.0 ran them through the
  read-only tool.
- A request nested deeper than 128 levels, or holding a number that is
  not finite, is refused as invalid JSON.

## 13. The Rust API

Every public change since 7.0 is an addition, with one exception that was
approved for this release: `kevy_verbs::Effect` gains a variant. A crate
that matches on `Effect` exhaustively needs an arm for it; nothing else
needs a code change.

- **kevy-verbs**: `Effect::Records(Vec<Vec<Vec<u8>>>)`, the several log
  records one command writes (HSETEX, MSETEX, XACKDEL).
- **kevy-rt** `Commands` gains methods, each with a default, so an
  implementation compiles unchanged: `on_aof_fault`, `queue_refusal`,
  `plain_set`, `hello_reply_for`, `write_denied_for`. New free function
  `client_name_ok`.
- **kevy-store**: `StoreError::ColdUnreadable`; `TierStats` fields
  `cold_read_errors_total` and `compact_errors_total`; `try_rename`,
  `try_rename_nx`, `try_take_with_deadline`, `try_clone_with_deadline`,
  `try_take_with_ttl`, `try_clone_with_ttl` and `try_materialize_cold` on
  `Store`, and `try_materialize_cold` on `SnapshotView`. The methods
  without `try_` keep their signatures and panic when a cold value cannot
  be read back, as their docs now say. `VlogFile` and `VlogRef` are
  re-exported from the crate root.
- **kevy-persist**: `ReplayReport::txn_discarded`; `Aof::cut_queued_tail`,
  `Aof::close_fsync_window`, `Aof::unsynced`. `try_dump_store_to_buf`
  also refuses a value it cannot read back.
- **kevy-embedded**: `Snapshot::try_each_prefix`; `ReconcileReport`
  fields `unreadable_count` and `unreadable`; `KevyTierInfo` fields
  `cold_read_errors_total` and `compact_errors_total`;
  `view_query_filtered`, `view_count_filtered`, `zpopmax`, `bzpopmax`.
  Behaviour: `zinterstore` and `zunionstore` refuse a `WEIGHTS` list
  without one weight per key (`InvalidInput`); `Pipeline::commit` under
  `appendfsync always` fsyncs each shard it wrote once, at the end;
  `view_count` counts past 100,000.
- **kevy-client**: `bzpopmax`; `zinterstore_with` and `zunionstore_with`
  refuse a mismatched `WEIGHTS` list on both backends. **kevy-client-async**:
  `ping` reports an unexpected reply as `io::ErrorKind::Other` with the
  reply's kind named, as its error table says; it was `InvalidData`.
- **kevy-index**: `CatalogError::SplitNotOfType`; `Scan::next_entry_where`,
  `Segment::passes`, `MaterializedSet::page_where` and `count_where`.
- **kevy-window**: `cold_page` and `cold_stats` are deprecated in favour
  of `try_cold_page` and `try_cold_stats`.
- **kevy-store** also gains the array type (`ArrayData`, `ArrayValue`,
  `array_text` and the array methods), `RowFreshness` and the write-stamp
  methods, `StoreError::TooLarge` and `STRING_MAX_BYTES`, and the
  absolute-deadline calls (`snapshot_each_at`, `SnapshotView::each_at`).
  `deadline_unix_ms` rounds to the nearest millisecond.
- **kevy-hash**: `hashtag`. **kevy-sys**: the `os` module and a default
  `std` feature (`no_std` users take `default-features = false`).

## 14. Defects fixed that lost or changed data

Each entry names the first release that had the defect.

**Blocking clients**
- A write that served nothing — `LPUSHX` or `ZADD XX` on a missing key,
  an `LPUSH` refused with `WRONGTYPE` — could leave a client blocked in
  `BLPOP`, `BZPOPMIN` or `XREAD` without a reply for ever; and a write
  that added several elements woke only the oldest waiter (since 1.4.0).
- The destination of `LMOVE`, `RPOPLPUSH`, `BLMOVE`, the `*STORE` forms
  of the set and sorted-set commands, `SORT … STORE`, `GEORADIUS …
  STORE`, `RENAME` and `COPY`, and `GEOADD`, did not wake a client
  blocked on that key, nor did those writes from another shard or from a
  script (since 2.1.0).

**Persistence**
- An AOF rewrite wrote non-integer sorted-set scores with 17 digits
  after the point, so a score like `1e-20` replayed as `0` (since 1.0.0).
- With `replay_resync = true`, a replay past damage stopped keeping
  transactions all-or-nothing (since 4.0.0).
- `SAVE` replied before the snapshot was on disk, and `SAVE` / `BGSAVE`
  / `BGREWRITEAOF` did nothing while a save or rewrite was running yet
  replied `+OK` (since 1.16.0).
- `CONFIG REWRITE` dropped `packed_rows = false` (since 5.4.0).
- A disk that refused the AOF went unreported: writes kept answering
  `+OK` with the data only in memory, `appendfsync everysec` quietly
  became never (since 1.0.0); a write that failed partway was retried
  whole, writing its first part twice so a replay stopped there, and
  `BGREWRITEAOF` and shutdown waited on it for ever (since 5.1.0, the
  epoll and kqueue reactors).
- On io_uring, with several AOF writes in flight, a write that came back
  short could have the later writes land before its remainder (since
  5.0.0).
- On io_uring, a plain `SET` of a value of 4 KiB or more went straight
  into the store: `maxmemory`, read-only replicas, `MULTI`, indexes,
  views, tables and tiering did not see it, and its `+OK` could overtake
  an earlier reply on the same connection (since 1.29.0).

**Replication and election**
- A single-source replica with several shards put a key on a shard a
  client command for that key does not reach, so `GET` found nothing
  (since 3.8.0).
- A node outside the peer list could make up a quorum with its
  heartbeats and have its vote counted (since 1.19.0); and the
  system-wide election back-off drew the same delay on every retry, so
  two candidates could keep retrying in step (since 3.18.0).

**Commands**
- `SPOP` and `SRANDMEMBER` with a count far larger than the set made the
  shard allocate for the whole count and panic (since 4.0.0).
- `HDEL` left a deleted field's TTL behind, so a field later created
  again with `HINCRBY` or `HINCRBYFLOAT` took the old TTL and was deleted
  when it ran out (since 3.0.0).
- `PREFIX.DIGEST` gave the same digest for data split at different
  boundaries (since 3.0.0; §5).
- On a server with more than one shard, a pipeline could run out of
  order: a write followed by `RENAME`, `COPY`, `MSETNX`, `SMOVE` or a
  multi-key pop or read was missed by it, a read of a `RENAME` / `COPY` /
  `LMOVE` / `SMOVE` / `*STORE` destination behind it read the old value,
  and a `WATCH` followed by its transaction checked nothing (since 1.4.0;
  `WATCH` since 1.3.0). Commands after a blocked one now wait for it, as
  in Redis.
- Under `WATCH`, `EXEC` answered an error or nil instead of running
  `PUBLISH`, `COPY`, `RENAME`, `LMOVE`, `SMOVE`, `MSETNX` and others
  (since 1.3.0).
- `COPY`, a cross-shard `RENAME`, a replay after an AOF rewrite and a
  snapshot moved a key's deadline by 1 ms about half the time, and a
  deadline past about the year 2554 was cut short.

**Lua**
- The instruction budget ran across scripts, so a long-lived VM
  eventually reported an ordinary script as timed out and then stopped
  limiting any script (since 1.27.0).
- A script that wrote a key it was not handed left a `WATCH` on that key
  standing, so the transaction it guarded committed over the write.

**Indexes and views**
- A cursor below a `RANGE`'s lower bound returned rows under the bound;
  `-0` and `0` were two values, leaving a stale entry after a rewrite; a
  purely numeric key outside an index's prefix hid keys inside it; a
  reversed `RANGE` on a composite index still returned rows; an `agg`
  sum stayed `NaN` for ever after one infinity was taken out again, and
  `top_groups` compared large integers as doubles; a view whose member
  lost its order value did not ask for a rebuild; a damaged view side
  file made the server panic at startup (each since the feature
  appeared: `IDX.VERIFY` since 3.0.0, `agg` since 3.8.0).

**The embedded client (`kevy-client`)**
- On the embedded backend, `scan` treated `count` as a total and lost
  keys, `randomkey` was not random, and `mget` failed on a key holding
  another type (since 1.1.0).
- The cluster clients (`kevy-client`, `kevy-client-async`) panicked on a
  `CLUSTER SLOTS` reply naming a slot past 16383 or a backward range
  (since 1.18.0).

**The server process**
- `maxclients` was enforced per shard, and the refused connection was
  closed without an error (since 1.37.0).
- A process that stopped and restarted the runtime kept its old listening
  sockets accepting connections on io_uring (since 1.0.1).
- On kevy-alloc, a new thread could take a dead thread's allocator
  identity and free its memory as its own, so `INFO memory` and the
  tiering guard read nonsense and a debug build aborted; seen as a primary
  aborting during `FAILOVER` (since 5.0.0; the server runs on kevy-alloc
  by default since 7.0.0).
- A cold value whose spill file was damaged or missing made a read of it
  abort the shard (since 4.0.0, row segments since 5.0.0; §6).

## 15. Mixing versions and going back

7.6 writes every data record in a form 7.0 and 6.4 already read: the
newer `SET` options, `GETEX`, `INCREX`, `MSETEX`, `HSETEX`, `HGETEX`,
`HGETDEL`, `DELEX`, `XDELEX`, `XACKDEL` and `LMOVEM` reach the AOF and the
replication stream as `SET`, `PEXPIREAT`, `PERSIST`, `DEL`, `MSET`,
`HSET`, `HDEL`, `HPEXPIREAT`, `XDEL`, `XACK` and list moves. A write that
changed nothing is no longer recorded. Measured with the 7.0.0 and 6.4.0
release binaries opening a directory 7.6 wrote:

| What 7.6 left | 7.0.0 | 6.4.0 |
|---|---|---|
| An AOF | every key and value, except arrays (skipped) and entries `XNACK` released, which stay pending to the consumer that had them | the same |
| An AOF after `BGREWRITEAOF` | as above, and an entry `XNACK` released is gone from the pending list | as above, and a pending entry whose stream entry was deleted is gone too |
| A snapshot without arrays | loads | loads |
| A snapshot with arrays | refuses to start (`unknown opcode 12`) | drops the whole snapshot and starts with what the AOF holds |

The internal records 7.6 adds (`XINTERNAL.CLOCK`, `XINTERNAL.STAMPS`,
the snapshot's write-time trailer) are skipped by both, and tables lose
only their per-row write times.

**Going back to 7.0 or 6.4:** delete or move the array keys, run
`BGREWRITEAOF`, wait for `aof_rewrite_in_progress:0`, stop the server,
and remove the `dump-*.rdb` files if any array was ever saved in one;
then start the older release on the directory. Entries released with
`XNACK` come back pending to their last consumer: claim them again.

**Replication:** run replicas at the same version as the primary or a
newer one, and upgrade the replicas first. A 7.6 replica of a 7.0 or 6.4
primary works. A 7.0 or 6.4 replica of a 7.6 primary takes the live
stream, but the snapshot it is sent when it first connects fails to load
as soon as the primary holds an array, leaving the replica with only
part of the data.

7.6 itself now says so when a replay meets a record it cannot apply: a
command it does not know (a log a newer release wrote) or one it
refuses is counted and named on stderr instead of reported as a clean
replay.

## Getting it

```toml
kevy-embedded = "7.6.0"
```
