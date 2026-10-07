# Moving from valkey or Redis to kevy

This guide is for an application that runs on valkey or Redis today and
is moving to the kevy server. It covers what carries over unchanged,
what behaves differently, which commands exist, how persistence differs,
how to move the data, and what to change in client configuration.

kevy is compared against the versions pinned in
[`bench/COMPETITOR-ANCHORS.json`](bench/COMPETITOR-ANCHORS.json):
valkey 9.1.2 and Redis 8.10.2. Statements below about "valkey" and
"Redis" refer to those versions.

## What stays the same

- The wire protocol. kevy speaks RESP2, and RESP3 after `HELLO 3`.
  `redis-cli`, `valkey-cli` and the usual client libraries connect
  without code changes; the libraries verified end to end are listed
  in the [README](README.md#compatibility).
- Command names, arguments, reply shapes and error prefixes
  (`WRONGTYPE`, `ERR wrong number of arguments …`, `EXECABORT`,
  `OOM`, `NOSCRIPT`, `MOVED`, `CROSSSLOT`, `READONLY`). The full list
  is in [docs/error-replies.md](docs/error-replies.md).
- Anything kevy answers under a Redis command name means what Redis
  means by it. kevy's own features live under their own prefixes
  (`IDX.*`, `VIEW.*`, `FEED.*`, `TABLE.*`, `PREFIX.*`, `REPL.*`) and
  never change an existing verb ([docs/boundaries.md](docs/boundaries.md)).
- Data types: strings, hashes (including per-field TTLs), lists, sets,
  sorted sets, streams with consumer groups, geo, HyperLogLog, and the
  array type Redis added in 8.8. A HyperLogLog is stored in Redis's own
  byte layout.
- Transactions (`MULTI` / `EXEC` / `DISCARD` / `WATCH` / `UNWATCH`),
  pub/sub with channels and patterns, keyspace notifications, blocking
  pops, Lua scripting through `EVAL` / `EVALSHA` / `SCRIPT`.
- The eight eviction policies, with the same names: `noeviction`
  (default), `allkeys-lru`, `allkeys-lfu`, `allkeys-random`,
  `volatile-lru`, `volatile-lfu`, `volatile-random`, `volatile-ttl`.
- `appendfsync` with `always`, `everysec` (default) and `no`, and the
  `auto_aof_rewrite_percentage` / `auto_aof_rewrite_min_size` rewrite
  rule (defaults `100` / 64 MiB).

## What is different

### One server is many shards

A kevy server splits its keyspace across shards, one per CPU core by
default (`--threads 0`). Every command on one key runs atomically, as in
Redis. A command that touches several keys is atomic only when all of
them live on the same shard. Across shards:

- `MSET`, `MSETNX`, multi-key `DEL`, `RENAME`, `SMOVE`, `LMOVE` /
  `BLMOVE` / `RPOPLPUSH`, `LMPOP` / `ZMPOP`, `BITOP`, `PFMERGE`, the
  `*STORE` forms and `COPY` run in steps, so another client can see a
  partial result.
- `MGET`, multi-key `EXISTS` and the set/zset algebra reads are not a
  point-in-time snapshot.
- A `MULTI` / `EXEC` block is atomic per shard, not globally isolated.
- A Lua script runs on the shard of `KEYS[1]`; a `redis.call` on a key
  of another shard answers `-CROSSSLOT`.
- Multi-key blocking pops (`BLPOP`, `BRPOP`, `BLMPOP`, `BZMPOP`) serve
  keys on the connection's own shard before remote ones, instead of
  strict left-to-right priority.

To keep Redis's atomic behaviour, put related keys on one shard with a
shared hash tag, as in Redis Cluster: `{user:42}:cart` and
`{user:42}:total` always land together. A server started with
`--threads 1` has one shard, and every multi-key command is atomic.

### Security: no AUTH, no TLS, no ACL

kevy has no `AUTH` command, no users and no TLS on its client port, and
will not add them. It never sends `NOAUTH`, `WRONGPASS` or `NOPERM`. It
binds `127.0.0.1` by default. For clients that need TLS or
authentication, put a TCP proxy in front of it (stunnel, HAProxy,
nginx `stream`), as [docs/deploy-behind-a-proxy.md](docs/deploy-behind-a-proxy.md)
describes.

kevy has its own encryption, off unless configured: a second client
port that speaks only an encrypted protocol (Noise `IK`), reached with a
`kevys://` URL that names the server's public key. The Rust clients and
`kevy-cli -u` accept `kevys://`; the other language bindings do not and
need the TLS proxy. Replication and election links between nodes can be
encrypted the same way. See [docs/encrypted-links.md](docs/encrypted-links.md).

### One database

`SELECT 0` works; any other index answers `-ERR DB index is out of
range`. `MOVE` and `SWAPDB` do not exist, `FLUSHDB` is an alias of
`FLUSHALL`, and `COPY` takes no `DB` argument. Run one kevy instance per
database you use today, or fold the databases into one keyspace with key
prefixes.

### Cluster

kevy does not implement the Redis Cluster bus. It has two layers of its
own ([docs/cluster.md](docs/cluster.md)):

- Single-node cluster mode (`--cluster`): one process exposes each shard
  as a virtual cluster node on its own port (`port + 1 + i` by default).
  `CLUSTER SLOTS` / `SHARDS` / `NODES` report the real CRC16 slot
  partition, so `redis-cli -c` and cluster-aware client libraries route
  each key straight to its shard. On these ports a multi-key command
  whose keys span slots answers `-CROSSSLOT`, as Redis Cluster does; the
  main port still accepts it and runs it across shards.
- Multi-node: a primary streams to replicas (kevy servers or in-process
  `kevy-embedded` stores), writes can be split by key prefix across
  hosts (scoped writers, `-MISDIRECTED` redirects), and `kevy-elect`
  runs quorum failover.

Topology comes from config. There is no gossip, no `CLUSTER MEET` /
`FORGET` / `SETSLOT` effect (they answer `OK` and do nothing), no
`MIGRATE` / `ASK`, no online resharding, and no shard pub/sub
(`SSUBSCRIBE` / `SPUBLISH`).

### Replication

kevy replicates over its own per-shard links, not the Redis `PSYNC`
handshake, so a kevy server cannot replicate from or to valkey or
Redis. The verbs differ where Redis's form does not fit
([docs/replication.md](docs/replication.md),
[docs/availability.md](docs/availability.md)):

- `REPLICAOF host port` takes the primary's replication port base, not
  its client port (by default the client port + 10000). Chain
  replication is refused.
- `FAILOVER host port [TIMEOUT ms] | ABORT`: the target is required and
  positional.
- `WAIT` waits on every shard and returns the minimum; a timeout of `0`
  is capped at 60 seconds. `WAITAOF` does not exist.
- Read-your-writes tokens (`REPL.TOKEN` / `REPL.WAIT`) and a staleness
  bound for replica reads (`-STALE`) have no Redis counterpart.

### Lua scripts

Scripts run on luna, a pure-Rust Lua interpreter. The default dialect is
Lua 5.1, which is what scripts written for Redis expect, and a
`#!lua version=5.4` (or 5.2, 5.3, 5.5) first line opts one script into
a newer dialect. Redis 7's `#!lua flags=` list is honoured. `redis.*`,
`KEYS`, `ARGV`, `cjson` and `cmsgpack` behave as in Redis
([docs/lua.md](docs/lua.md)). Differences:

- A script has an instruction budget (`[lua] time_limit_ms`, default
  5000). A script that runs past it is aborted with an error. There is
  no `BUSY` state and no `SCRIPT KILL`.
- `SCRIPT` supports `LOAD`, `EXISTS` and `FLUSH`. `EVAL` caches its
  source, so `EVALSHA` works without `SCRIPT LOAD`.
- Scripts replicate by source, so a script that calls a random verb
  such as `SPOP` draws different members on a replica or an AOF replay.
- `FUNCTION`, `FCALL` and `FCALL_RO` do not exist.

### Connection behaviour

- There is no RESP2 subscriber mode: after `SUBSCRIBE` a connection may
  still send any command.
- `CLIENT` supports `ID`, `GETNAME`, `SETNAME`, `INFO`, `LIST`, `KILL`
  and `NO-EVICT`. `PAUSE`, `REPLY`, `TRACKING`, `UNBLOCK` and
  `NO-TOUCH` are unknown, so client-side caching through `CLIENT
  TRACKING` is not available.
- `HELLO` accepts and ignores `AUTH` credentials, as Redis does for a
  passwordless default user.
- `INFO` reports `redis_version:7.4.0` for clients that check it, plus a
  `kevy_version` line. It has no `commandstats`, `latencystats`,
  `errorstats` or `cpu` sections.
- `CONFIG` knows 23 parameters, named as in Redis where Redis has one.
  `CONFIG GET *` lists them.
- `SCAN` cursors encode the shard and position, so a cursor is valid
  only on the server that issued it, like Redis Cluster cursors.
- `UNLINK` frees the value inline, like `DEL`.

Every verb with a difference from Redis says so in the `Redis` column of
[docs/verb-reference.md](docs/verb-reference.md). Read that column for
the verbs your application uses before you switch.

## Command coverage

### What kevy serves

[docs/verb-reference.md](docs/verb-reference.md) lists the 286 verbs
the server answers, generated from the same table `COMMAND DOCS`
answers from. Of those, 170 are marked `full` (behave as Redis), 83
`differs` (each with the difference written out), and 33 `kevy-only`.

### What kevy does not serve

`python3 tools/check_command_coverage.py` compares kevy's verbs with the
command set captured from Redis 8.10.2 (599 commands, counting each
subcommand separately). Every Redis command kevy does not serve is
listed in [`bench/COMMAND-COVERAGE.json`](bench/COMMAND-COVERAGE.json)
with the reason; none is left unexplained. The groups:

| Not served | Why |
|---|---|
| `AUTH`, `ACL` | no authentication or users (see above) |
| `SSUBSCRIBE`, `SUNSUBSCRIBE`, `SPUBLISH`, `ASKING`, `READONLY`, `READWRITE`, `RESTORE-ASKING`, `TRIMSLOTS`, `PUBSUB SHARDCHANNELS` / `SHARDNUMSUB` | Redis Cluster protocol |
| `PSYNC`, `SYNC`, `REPLCONF`, `WAITAOF` | Redis replication wire protocol |
| `MOVE`, `SWAPDB` | one database |
| `DUMP`, `RESTORE`, `MIGRATE` | these carry values in Redis's RDB payload format; move data with `kevy-cli` (below) |
| `FUNCTION`, `FCALL`, `FCALL_RO` | Lua runs through `EVAL` / `EVALSHA` only |
| `MODULE` | no loadable modules |
| `FT.*`, `JSON.*`, `TS.*`, `BF.*`, `CF.*`, `CMS.*`, `TOPK.*`, `TDIGEST.*`, `V*` vector sets, and the `SEARCH.*` / `TIMESERIES.*` aliases | the modules the Redis 8 image ships; kevy answers search with its own `IDX.*` / `VIEW.*` / `TABLE.*` surface ([docs/indexes.md](docs/indexes.md), [docs/vector-search.md](docs/vector-search.md)) |
| `MONITOR`, `LATENCY`, `OBJECT`, `LASTSAVE`, `LOLWUT` | operator diagnostics; `INFO` and kevy's own counters cover the same questions |
| `BACKUP`, `HOTKEYS`, `HIMPORT`, `PFDEBUG`, `PFSELFTEST`, `XCFGSET`, `XIDMPRECORD` | Redis-internal or Redis 8 operator surfaces with no kevy counterpart |

A client that sends one of these gets `-ERR unknown command`.

### Reply-for-reply checks against valkey and Redis

[`bench/compat3.sh`](bench/compat3.sh) starts valkey 9.1.2, Redis 8.10.2
and kevy in Docker, sends each of them the same command sequence through
`valkey-cli --no-raw`, and compares the replies byte for byte, reply
type included. kevy must answer as valkey does; where valkey and Redis
answer differently, kevy must give one of their two answers. It drives
150 distinct verbs (`python3 tools/check_compat_claim.py` counts them):

| Family | Verbs |
|---|---|
| String (29) | `APPEND BITCOUNT BITFIELD BITFIELD_RO BITOP BITPOS DECR DECRBY GET GETBIT GETDEL GETEX GETRANGE GETSET INCR INCRBY INCRBYFLOAT LCS MGET MSET MSETNX PSETEX SET SETBIT SETEX SETNX SETRANGE STRLEN SUBSTR` |
| Keys (17) | `COPY DEL EXISTS EXPIRE EXPIREAT EXPIRETIME PERSIST PEXPIRE PEXPIREAT PEXPIRETIME RENAME RENAMENX SORT SORT_RO TOUCH TTL TYPE` |
| Hash (20) | `HDEL HEXISTS HEXPIRE HEXPIREAT HEXPIRETIME HGET HGETALL HINCRBY HINCRBYFLOAT HKEYS HLEN HMGET HPERSIST HPEXPIREAT HPEXPIRETIME HSET HSETNX HSTRLEN HTTL HVALS` |
| List (19) | `BLMOVE BLMPOP BLPOP BRPOP BRPOPLPUSH LINDEX LINSERT LLEN LMPOP LPOP LPUSH LPUSHX LRANGE LREM LSET LTRIM RPOP RPUSH RPUSHX` |
| Set (11) | `SADD SCARD SDIFF SINTER SINTERCARD SISMEMBER SMEMBERS SMISMEMBER SMOVE SREM SUNION` |
| Sorted set (28) | `BZMPOP BZPOPMAX ZADD ZCARD ZCOUNT ZDIFF ZINCRBY ZINTER ZINTERSTORE ZLEXCOUNT ZMPOP ZMSCORE ZPOPMAX ZPOPMIN ZRANDMEMBER ZRANGE ZRANGEBYLEX ZRANGEBYSCORE ZRANGESTORE ZRANK ZREM ZREMRANGEBYLEX ZREVRANGE ZREVRANGEBYLEX ZREVRANK ZSCORE ZUNION ZUNIONSTORE` |
| Stream (15) | `XACK XADD XAUTOCLAIM XCLAIM XDEL XGROUP XINFO XLEN XPENDING XRANGE XREAD XREADGROUP XREVRANGE XSETID XTRIM` |
| Geo (5) | `GEOADD GEODIST GEOHASH GEOPOS GEOSEARCH` |
| HyperLogLog (3) | `PFADD PFCOUNT PFMERGE` |
| Other (3) | `PUBSUB RESET SLOWLOG` |

valkey has no array type, so the same script checks the 18 array verbs
against Redis alone: `ARCOUNT ARDEL ARDELRANGE ARGET ARGETRANGE ARGREP
ARINFO ARINSERT ARLASTITEMS ARLEN ARMGET ARMSET ARNEXT AROP ARRING
ARSCAN ARSEEK ARSET`.

Run it yourself with `bash bench/compat3.sh` (needs Docker). It exits
non-zero on any reply kevy gives that the references do not.

## Persistence

| | valkey / Redis | kevy |
|---|---|---|
| Files | one RDB, one AOF (or a multi-part AOF directory) | one snapshot (`dump-<id>.rdb`) and one AOF (`aof-<id>.aof`) per shard, in `data_dir` |
| Snapshot format | RDB | kevy's own format; the `.rdb` name is kept, the contents are not RDB |
| AOF format | RESP commands | RESP commands in checksummed records (`KEVYAOF2` header, a length and a CRC32C per record) |
| `SAVE` / `BGSAVE` / `BGREWRITEAOF` | one file | one file per shard; replies as Redis's (`Background saving started`, …) |
| `appendfsync` | `always` / `everysec` / `no` | same names; `CONFIG SET appendfsync` applies at once |
| Auto-rewrite | percentage + minimum size | the same two, plus an absolute size cap and a time interval |
| `SHUTDOWN [SAVE \| NOSAVE]` | same syntax | drains every shard and fsyncs the AOF tail; `SAVE` adds a final snapshot per shard |
| Persistence errors | `-MISCONF` refuses writes | logged; the server keeps serving and never sends `-MISCONF` |

On start each shard loads its snapshot, then replays its AOF. A torn last
record from a crash is dropped, not applied. TTLs are stored as absolute
deadlines, so time spent down counts against them.

Do not copy data files between kevy and valkey or Redis: kevy does not
read RDB files, and valkey and Redis do not read kevy's snapshot or AOF.
Move data with the tools in the next section. Durability per `appendfsync` and write
path, recovery, and the file list are in
[docs/persistence.md](docs/persistence.md).

## Moving the data

`kevy-cli` is a `redis-cli`-compatible client that also carries kevy's
data tools. It connects to valkey and Redis as well as kevy, with the
usual `-h`, `-p` (default 6379), `-a`, `--user`, `-n` and
`-u redis://…` / `valkey://…` options.

### 1. Export from valkey or Redis

```sh
kevy-cli -h old-host -p 6379 -a "$PASSWORD" --kevy export dump.resp
kevy-cli -h old-host -p 6379 --kevy export --prefix user: users.resp
```

`export` walks `SCAN` and writes each key as `DEL` followed by a
rebuild command: `SET`, `HSET`, `RPUSH`, `SADD`, `ZADD`, or `ARMSET`
for an array, with `PEXPIREAT` for a key's TTL and `HPEXPIREAT` for hash
field TTLs. The deadlines are absolute, so a slow migration does not
extend lifetimes. Each key is read at one point in time; there is no
snapshot across keys, so stop writes or capture them separately if you
need a consistent cut.

Limits to check before you rely on the file:

- Streams are not exported. `export` prints `SKIPPED n key(s) of type
  'stream'` when it leaves any behind; move streams separately.
- One database per run. Use `-n` to export each numbered database and
  load each into its own kevy instance, or re-key them.
- `SCAN` covers the node it is sent to. For a Redis Cluster source,
  export from each primary.

### 2. Import into kevy

```sh
kevy-cli -h new-host -p 6004 --kevy import --strict dump.resp
kevy-cli -h new-host -p 6004 --kevy import --resume dump.resp   # after an interruption
```

Import sends 512 commands per batch and records its byte offset in
`dump.resp.progress` after each batch, so `--resume` continues from
there. Because every key starts with `DEL`, replaying a range twice
gives the same result. `--strict` stops at the first error reply.

The file is a plain RESP command stream, so it also works with
`redis-cli --pipe`, in both directions. For large keyspaces, pipe it
through `gzip` (`--resume` needs a real file):

```sh
kevy-cli -h old-host -p 6379 --kevy export /dev/stdout | gzip > dump.resp.gz
gunzip -c dump.resp.gz | kevy-cli -p 6004 --kevy import --strict /dev/stdin
```

### 3. Verify

`DUMP` / `RESTORE` are not available, and `kevy-cli --kevy digest` and
`diff` use `PREFIX.DIGEST`, which only kevy serves. To check the copy
against the source, compare key counts per prefix
(`kevy-cli --kevy inspect user:` runs against either server) and sample
values and `PTTL`s. Once the data is in kevy, `digest` and `diff` compare
kevy servers with each other, for example a staging copy and production:

```sh
kevy-cli -h kevy-a -p 6004 --kevy diff kevy-b:6004 user: order: session:
```

[docs/migration.md](docs/migration.md) has the complete toolchain
(`copy-prefix`, `delete-prefix`, CSV import and export, backups) and a
phased playbook for moving a live workload with dual writes and
rollback points.

## Running kevy in place of valkey

The `kevy` binary listens on `127.0.0.1:6004` by default; the Docker
image listens on `0.0.0.0:6379` with its data in `/data`.

```sh
cargo install kevy                         # or: npm install -g @goliapkg/kevy-bin
kevy --bind 0.0.0.0 --port 6379 --dir /var/lib/kevy

docker run -p 6379:6379 -v kevy-data:/data goliakk/kevy:latest
```

A `kevy.toml` with the settings a Redis deployment usually carries:

```toml
[server]
bind     = "0.0.0.0"     # IPv4 address
port     = 6379
threads  = 0             # shards; 0 = one per CPU
data_dir = "/var/lib/kevy"

[persistence]
aof         = true
appendfsync = "everysec"

[memory]
maxmemory        = "2gb"
maxmemory_policy = "allkeys-lru"
```

```sh
kevy --config /etc/kevy/kevy.toml
```

Settings are applied in this order, first wins: CLI flags, environment
variables (`KEVY_BIND`, `KEVY_PORT`, `KEVY_THREADS`, `KEVY_DIR`,
`KEVY_AOF`, `KEVY_CLUSTER`, `KEVY_TIER_BUDGET`), the TOML file, built-in
defaults. Every key is documented in
[`crates/kevy/kevy.toml.example`](crates/kevy/kevy.toml.example).

## Client configuration

- Host and port: point the client at kevy's address. Use port 6379 if
  you want to change nothing else.
- Password: remove it. kevy has no `AUTH` command, so a client that
  sends `AUTH` at connect time gets `-ERR unknown command`. Credentials
  inside `HELLO` are ignored.
- TLS: either connect through a TLS proxy, or, from Rust, use the
  encrypted port with a `kevys://` URL.
- Database index: leave it at 0.
- Cluster mode: a cluster-aware client (`redis-cli -c`, redis-py
  `RedisCluster`, ioredis `Cluster`) works against a kevy
  server started with `--cluster` and follows `-MOVED` as usual. Against
  the main port, use the client's ordinary single-node mode.
- RESP3: clients that send `HELLO 3` get RESP3 replies.
- Client-side caching (`CLIENT TRACKING`) is not available; turn it off
  in clients that enable it.

Then run your test suite against kevy. Before switching production,
read the `Redis` column of [docs/verb-reference.md](docs/verb-reference.md)
for every verb the application sends, and check its multi-key commands
for keys that need a shared hash tag.

## When to stay on valkey or Redis

- You need AUTH, ACL users or TLS terminated by the server itself.
- You need more than one numbered database on one server and cannot
  split them into instances.
- You need Redis Cluster's gossip, online resharding, or shard pub/sub.
- You depend on Redis 8's modules (`FT.*`, `JSON.*`, `TS.*`, the
  probabilistic types, vector sets) verb for verb.
- You need `FUNCTION` / `FCALL`, `CLIENT TRACKING`, `MONITOR`, or
  `DUMP` / `RESTORE`.
- You need multi-key commands that are atomic across arbitrary keys and
  cannot co-locate them with hash tags or run kevy with one shard.
- You need to load existing RDB files directly.

## Reporting a difference

If kevy answers a command differently from valkey or Redis and the
verb reference does not list that difference, it is a bug. Open an issue
with the exact command in `redis-cli` syntax, the valkey or Redis reply,
the kevy reply, and the versions of both servers (`kevy --version`,
`INFO server`).
