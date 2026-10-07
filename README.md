# kevy

**English** · [简体中文](README.zh-CN.md) · [日本語](README.ja.md)

[![CI](https://github.com/goliajp/kevy/actions/workflows/ci.yml/badge.svg?branch=develop)](https://github.com/goliajp/kevy/actions/workflows/ci.yml?query=branch%3Adevelop)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)
![Rust stable](https://img.shields.io/badge/rust-stable-orange.svg)

A pure-Rust, zero-dependency, Redis-compatible key–value store. Use it as
a standalone server, an in-process library, or both — every form speaks
RESP2, so `redis-cli` and every Redis client library work unchanged.

```sh
cargo install kevy
kevy --port 6379 &
redis-cli -p 6379 SET hello world
redis-cli -p 6379 GET hello
```

## What kevy is

kevy ships in three forms, all built from the same engine:

- **Server** — a Redis-wire-compatible daemon. Speaks RESP2, replies are
  reply-checked byte-for-byte against valkey 9.1 for 150 commands.
- **Embedded library** — `kevy-embedded` is the same engine without the
  network. Drop it into a Rust binary and call `Store` directly. Pure
  Rust, zero dependencies, feature-tiered from a bare `core` KV up to
  the full index/replication surface — and it reaches both extremes:
  the browser ([`@goliapkg/kevy`](docs/wasm.md) on npm) and static IoT
  builds under 600 KB ([docs/iot.md](docs/iot.md)).
- **Clients** — `kevy-client` (blocking) and `kevy-client-async` (one
  feature flag per runtime: tokio / smol / async-std). Both take a
  server URL (`kevy://host:port`); the blocking client also opens an
  in-process store from the same kind of URL (`mem://name`), so the
  same code runs against either.

## A serving engine

kevy is built to be the primary store for applications that would
otherwise run an RDS with a cache in front. On top of Redis parity it
has declared secondary indexes (range / unique / CJK full-text /
vector ANN, with server-side hybrid BM25 + KNN fusion) with one-hop
hydration, composable views (virtual and materialized top-K), a CDC
feed with exact recovery points (the built-in outbox), and a migration
toolchain with checksummed verification. Indexes and views are
maintained in the write path and can be rebuilt from the data, so they
do not drift from it. The verb contract describes itself
(`COMMAND DOCS`, generated references, an MCP server in `kevy-mcp`).
For availability there is streaming replication with heartbeat/ACK lag
reporting, planned zero-loss handover (`FAILOVER`), quorum crash
elections, and an opt-in consistency ladder (`WAIT`, read-your-writes
tokens, bounded staleness, quorum-fenced writes) — see
[docs/availability.md](docs/availability.md).
The public Rust API has one error type (`KevyError`) and one builder,
and follows the Rust API Guidelines
([docs/rust-api-7.0.md](docs/rust-api-7.0.md)). The runtime is
instance-scoped, so one process can run several independent kevys, and
the same engine ships to the browser and to the edge (the two sections
below).
The dataset does not have to fit in RAM. **Transparent tiering** gives the store a RAM budget —
cold values spill to a disposable on-disk value log and page back on
access, every command keeps its exact semantics on a cold key, and
the AOF durability contract is untouched, so RAM bounds your keys
and disk bounds your data. The **TABLE layer** compiles relational
declarations — typed columns, secondary indexes, composite `ORDER BY`
paths, even a PG/MySQL schema file via `kevy-sql` — into named
indexes at declare time, so the single-table read path stays a
lookup and index-only queries answer from RAM even when every row is
cold. See [docs/tiering.md](docs/tiering.md) and
[docs/tables.md](docs/tables.md).
The headline numbers are re-measured before every release: hydrated row-list pages p99 < 1ms, write fan-out p99 < 200µs, ANN
recall ≥ 0.9 — see [the design map](docs/designing-on-kevy.md),
[the cookbook](docs/cookbook.md), and
[the performance page](PERFORMANCE.md).

## Which one do I want?

| Situation | Use this |
|---|---|
| I have a Redis client library and want a faster, lighter Redis | The server (`kevy`) |
| I have a Rust app and don't want to run a separate process | The embedded library (`kevy-embedded`) |
| I write Rust and want to talk to a kevy or Redis server | `kevy-client` (blocking) |
| I write Rust on `tokio` / `smol` / `async-std` | `kevy-client-async` |
| I want the same code to switch between embed and server with one URL | `kevy-client` + `kevy-embedded` |

## Install

**Talking to a kevy server needs no kevy package.** It speaks RESP, so
the Redis client your language already has connects unchanged — kevy's
own verbs (`IDX.*`, `VIEW.*`, `TABLE.*`, `FEED.*`) come through that
client's raw-command channel. Six of them run the same ladder against a
live server in CI on every push (**clientgate**):

| Language | Client to install | kevy verbs via |
|---|---|---|
| Node | `npm i redis` / `npm i ioredis` | `sendCommand([...])` / `call(...)` |
| Go | `go get github.com/redis/go-redis/v9` | `client.Do(ctx, ...)` |
| .NET | `dotnet add package StackExchange.Redis` | `db.Execute(...)` |
| Python | `pip install redis` | `execute_command(...)` |
| C | `hiredis` (your package manager) | `redisCommand(...)` |
| Rust | `cargo add kevy-client` | typed, plus `cmd(...)` |

Full examples per language: [docs/clients.md](docs/clients.md).

For the browser, the engine itself ships as an npm package —
`npm install @goliapkg/kevy` ([In the browser](#in-the-browser)).
First-party packages for Node, Python, C#, Go, Java, Kotlin, Flutter,
React Native and Electron live under [`bindings/`](bindings), and are on
their language registries:

```sh
npm i @goliapkg/kevy-ts                          # Node / TypeScript
pip install kevy                                 # Python
dotnet add package kevy                          # C#
go get github.com/goliajp/kevy-go/v7             # Go
flutter pub add flutter_kevy                     # Flutter
npx expo install expo-kevy                       # React Native (Expo)
npm i react-native-kevy-nitro                    # React Native (Nitro)
npm i @goliapkg/kevy-electron                    # Electron
```
```xml
<dependency>                                     <!-- Java / Kotlin -->
  <groupId>jp.golia</groupId><artifactId>kevy</artifactId><version>7.0.0</version>
</dependency>
```

The Go module is the remote client; its embedded engine is cgo against
a static library, which a Go module cannot carry, so that half builds
from this tree with `-tags kevy_embedded` (see
[bindings/go](bindings/go)). Swift has no registry to be on: SwiftPM
resolves `KevyKit` from this repository's tags (see
[bindings/apple/KevyKit](bindings/apple/KevyKit)).

The Rust surface is on crates.io:

```sh
# Server
cargo install kevy
# …or without a Rust toolchain (Linux x86_64 / aarch64, macOS Apple Silicon)
npm install -g @goliapkg/kevy-bin

# Embedded library
cargo add kevy-embedded

# Blocking client
cargo add kevy-client

# Async client (pick one runtime feature)
cargo add kevy-client-async --features tokio
```

Pre-built server binaries are attached to every [GitHub Release](https://github.com/goliajp/kevy/releases)
for Linux x86_64, Linux aarch64, and macOS Apple Silicon. A multi-arch
Docker image is published to both [Docker Hub](https://hub.docker.com/r/goliakk/kevy)
and [GitHub Container Registry](https://github.com/goliajp/kevy/pkgs/container/kevy):

```sh
docker run --rm -p 6379:6379 goliakk/kevy:latest
```

## Quick start

### Server

```sh
kevy --port 6379 &
redis-cli -p 6379 SET foo bar
redis-cli -p 6379 GET foo
```

Configuration precedence is CLI flags → environment variables → TOML
file → built-in defaults. The full annotated schema lives in
[`crates/kevy/kevy.toml.example`](crates/kevy/kevy.toml.example).

### Embedded library

```rust
use kevy_embedded::{Config, Store};

let store = Store::open(Config::default().without_aof())?;
store.set(b"key", b"value")?;
assert_eq!(store.get(b"key")?, Some(b"value".to_vec()));
# Ok::<(), kevy_embedded::KevyError>(())
```

`Store` is `Clone` and every method takes `&self`, so a clone can move
between threads freely. For a file-backed store use
`Config::default().with_persist("/var/lib/myapp")`.

### Blocking client

```rust
use kevy_client::Connection;

let mut conn = Connection::connect("tcp://127.0.0.1:6379")?;
conn.set(b"k", b"v")?;
let v = conn.get(b"k")?;
assert_eq!(v.as_deref(), Some(&b"v"[..]));
# Ok::<(), kevy_client::KevyError>(())
```

The same URL surface accepts `mem://app` for an in-process backend, so
the same code paths run against an embedded store in tests and a
networked server in production.

### Async client

```rust,no_run
use kevy_client_async::AsyncConnection;

# async fn run() -> std::io::Result<()> {
let mut conn = AsyncConnection::connect("tcp://127.0.0.1:6379").await?;
conn.set(b"k", b"v").await?;
let v = conn.get(b"k").await?;
# Ok(())
# }
```

`tokio` is the default runtime feature. For `smol` or `async-std`, set
`default-features = false` and enable that one feature; with no runtime
feature, or with two, the crate does not compile. The async client
talks to servers only (`kevy://`, `redis://`, `tcp://`, and `kevys://`
through `connect_secure_url`).

## In the browser

kevy runs in the browser as a real store: the npm package
[`@goliapkg/kevy`](https://www.npmjs.com/package/@goliapkg/kevy) ships
the engine compiled to `wasm32-unknown-unknown` behind a hand-written
ES-module loader — no wasm-bindgen, zero dependencies on either side
of the boundary; seven files, 714 KB gzipped over the wire.

```sh
npm install @goliapkg/kevy
```

```js
import { open } from "@goliapkg/kevy";

const db = await open({ persist: { name: "app" } });
db.set("session", "abc123", { ttlMs: 60_000 });
db.subscribe("events", (payload) => { /* fires from any tab */ });
```

- **Durable**: writes stream to OPFS (IndexedDB fallback) as a kevy
  append-only log, byte-compatible with native kevy — a log written
  in the browser replays on a server.
- **Cross-tab pub/sub** over a BroadcastChannel bridge, with the same
  at-most-once contract as the server.
- **Fast where a store needs to be**: 77–86× IndexedDB on point reads,
  166–189× on point writes, and 12.6–17.4× its durable-write rate
  ([`bench/WASM-BENCH.md`](bench/WASM-BENCH.md)).

[docs/wasm.md](docs/wasm.md) has the loader API and the ABI contract;
[kevy.golia.jp/demo](https://kevy.golia.jp/demo/) is the whole thing
live — a browser REPL with persistence and cross-tab pub/sub, no
backend.

## On the edge (IoT)

The same embedded library scales down. `kevy-embedded` is
feature-tiered (`core` / `persist` / `index` / `text` / `vector` /
`replicate` / `listener` / `tier` / `streams-geo`, plus the opt-in
`host-log`; the default is everything except `host-log`). A program
that uses only the `core` tier builds to a static musl binary of at
most 600 KB (454 KB measured on x86_64) that opens an empty store in
under 2 MB of RSS; [`bench/iotgate.sh`](bench/iotgate.sh) fails when
either number is exceeded.

- Static musl cross-builds for `aarch64` and `armv7` are gated in CI.
- Below Linux entirely: `kevy-store` and the crates it depends on
  (`kevy-hash`, `kevy-bytes`, `kevy-map`, `kevy-ranktree`,
  `kevy-sparse`, `kevy-num`), plus `kevy-madvise`, build `no_std` +
  `alloc`; CI checks them on a Cortex-M target (`thumbv7em-none-eabihf`).

See [docs/iot.md](docs/iot.md) for the tier table, the budgets, and a
sensor-cache example.

## Performance

A representative slice from the bare-metal benchmark suite (16-core
Linux box, server and client pinned to disjoint cores, TCP loopback).
The KV rows below are `bench/arena.sh`, re-measured 2026-10-01 (kevy 7.0.0):
each engine on 4 cores, the per-cell median of 15 timed windows (3
rounds of 5), throughput read from each server's own command counter.
A `≥` marks a number the load generator set, so the engine does at least
that; a competitor held back that way gets no ratio (Dragonfly's GET
below). Full method, every workload, and the caveats live
in [`PERFORMANCE.md`](PERFORMANCE.md); every figure is reproducible
from a script in [`bench/`](bench/).

| Workload | kevy | valkey 9.1 | Ratio |
|---|---:|---:|---:|
| `GET -c 50 -P 16` | 8.73 M/s | 4.04 M/s | **2.16×** |
| `SET -c 50 -P 16` | ≥ 7.41 M/s | 2.01 M/s | **≥ 3.68×** |
| Pub/sub fan-out (50 subs) | 23.1 M/s | 5.1 M/s | **4.52×** |
| Embedded `get` (hit) | 9.0 M/s | — | (no in-process Redis) |

The same `GET -c 50 -P 16` face, four engines on one box — kevy at 8.73 M/s against each (the same runs; method in
[`PERFORMANCE.md`](PERFORMANCE.md)):

| Engine | kevy's lead |
|---|---:|
| valkey 9.1.2 | **2.16×** |
| redis 8.10.2 | **1.60×** |
| dragonfly 2.0.0 | — |

These ratios are **lower than the ones published before 2026-07-19**,
and the reason is the ruler, not the engines. The earlier figures read
`redis-benchmark`'s own reported rate, which under `--threads` is
quantized to multiples of its 250 ms sampling timer and therefore
understated — unevenly, so the ratio moved too. Counting server-side
removes the quantization; kevy's own number went UP (6.39 → 7.24 M/s)
and every competitor's went up more.

The pub/sub and embedded rows are from their own harnesses and were
not part of this re-measurement.

And the serving face vs redis-stack 7.4.7 (RediSearch), same seeded
corpora, recall-aligned ([`PERFORMANCE.md`](PERFORMANCE.md)):

| Query class | kevy | RediSearch | Verdict |
|---|---:|---:|---|
| Full-text (BM25 top-10) | 330 qps | 273 qps | **+21% qps**, p95 tie |
| ANN KNN @ recall 1.000 | 0.48 ms | 0.79 ms | **1.64× ahead** |
| GROUP BY top-100 | 1.9 ms | 202.9 ms | **110×** (write-time aggregates) |
| Numeric range + hydrate | 0.19 ms | 0.43 ms | **2.3×** |

A complete server is a 768 KB stripped binary that boots into under
5 MB of RSS.

**Upgrading?** [docs/upgrading-6.4-to-7.0.md](docs/upgrading-6.4-to-7.0.md)
is the current hop: nothing to change for a wire client and the data
directory opens as it is. Before swapping the binary, check a `maxmemory`
setting (`used_memory` reads about 1.5 times higher for the same data) and,
with replicas, upgrade the primary first. A Rust caller follows
[docs/rust-api-7.0.md](docs/rust-api-7.0.md), a Go caller imports
`kevy-go/v7`, and a script that runs `kevy-cli doctor` or another tool as
a bare word puts it after `--kevy`. The guide also says what to do before
going back to 6.4, and which data-losing defects were fixed; every
statement in it about mixing versions was measured against the 6.4.0
binary.
The hops before it are
[docs/upgrading-6.3-to-6.4.md](docs/upgrading-6.3-to-6.4.md) and
[docs/upgrading-6.2-to-6.3.md](docs/upgrading-6.2-to-6.3.md).
[docs/UPGRADING.md](docs/UPGRADING.md) covers the
older majors — 3.x → 4.0 (wire and disk carry over; the Rust
API changed once, with a table and a rule for every rename) and
2.x → 3.x (binary swap + dependency bump). Snapshots and AOF load
as-is across majors in the upgrade direction.

## Compatibility

150 commands are reply-checked byte-for-byte against valkey 9.1,
covering all five Redis data types (String, Hash, List, Set, Sorted
Set) plus Streams, Pub/Sub (channel + pattern), Transactions (`MULTI` /
`EXEC` / `WATCH` / `UNWATCH`), Blocking pops, and the standard
operations and persistence verbs. Each check also asks Redis; where
valkey and Redis answer differently, kevy must give one of their two
answers. The full command list is in
[`MIGRATION-FROM-VALKEY.md`](MIGRATION-FROM-VALKEY.md).

Client libraries verified end-to-end against kevy:

| Language | Library | Version |
|---|---|---|
| Java | [Jedis](https://github.com/redis/jedis) | 5.x |
| .NET | [StackExchange.Redis](https://stackexchange.github.io/StackExchange.Redis/) | 2.x |
| Go | [go-redis](https://github.com/redis/go-redis) | v9 |
| Python | [redis-py](https://github.com/redis/redis-py) | 5.x |
| Python | [Celery](https://docs.celeryq.dev/) | 5.6 |
| Ruby | [Sidekiq](https://sidekiq.org/) | 6.5 |
| Node.js | [ioredis](https://github.com/redis/ioredis) | 5.7 |
| Node.js | [BullMQ](https://github.com/taskforcesh/bullmq) | 5.79 |
| Node.js | [Bee Queue](https://github.com/bee-queue/bee-queue) | 1.7 |
| Node.js | [node-redlock](https://github.com/mike-marcacci/node-redlock) | 5 |

All run unmodified against a default `kevy --port 6379` instance.

## Crates

| Crate | Role |
|---|---|
| [`kevy`](crates/kevy) | The server binary and library entry-point |
| [`kevy-embedded`](crates/kevy-embedded) | In-process KV with the Redis-shaped Rust API |
| [`kevy-client`](crates/kevy-client) | Blocking RESP client; URL facade for server or in-process backend — **carries the workspace version since 6.2.1** (was a 2.x line of its own; see [docs/upgrading-6.2.0-to-6.2.1.md](docs/upgrading-6.2.0-to-6.2.1.md)) |
| [`kevy-client-async`](crates/kevy-client-async) | Async mirror of `kevy-client` for tokio / smol / async-std — **workspace version since 6.2.1**, like `kevy-client` |
| [`kevy-cluster-rw`](crates/kevy-cluster-rw) | Primary-write / replica-read client wrapper |
| [`kevy-cli`](crates/kevy-cli) | redis-cli-compatible REPL, plus operator tools after `--kevy`: backup and restore, the migration toolchain (import / export / verify / diff / inspect / digest), SQL schema compilation |
| [`kevy-config`](crates/kevy-config) | TOML config schema with CLI/env/file precedence |
| [`kevy-resp-client`](crates/kevy-resp-client) | Low-level RESP2 client primitive |
| [`kevy-bytes`](crates/kevy-bytes) | Owned byte string with inline-or-heap small-string optimization |
| [`kevy-hash`](crates/kevy-hash) | Fast non-cryptographic hash for single-trust-domain keyspaces |
| [`kevy-map`](crates/kevy-map) | Swiss-table hashmap with SIMD group scan |
| [`kevy-resp`](crates/kevy-resp) | Zero-allocation RESP2 / 3 parser |
| [`kevy-ring`](crates/kevy-ring) | Bounded lock-free SPSC queue |
| [`kevy-madvise`](crates/kevy-madvise) | Linux `MADV_HUGEPAGE` wrapper; no-op elsewhere |
| [`kevy-uring`](crates/kevy-uring) | Pure-Rust io_uring bindings — no liburing linked |
| [`kevy-geo`](crates/kevy-geo) | Geospatial command primitives |
| [`kevy-wasm`](crates/kevy-wasm) | The browser build: hand-written C ABI + the `@goliapkg/kevy` loader |
| [`kevy-lua`](crates/kevy-lua) | Lua scripting bridge (backed by the [luna](https://github.com/goliajp/luna) runtime) |

The other published crates are the parts the server and the embedded
library are built from: `kevy-store`, `kevy-verbs`, `kevy-rt`,
`kevy-persist`, `kevy-sys`, `kevy-elect`, `kevy-replicate`,
`kevy-scope`, `kevy-lua-host`, `kevy-index`, `kevy-text`,
`kevy-vector`, `kevy-window`, `kevy-sql`, `kevy-mcp` (the MCP server),
`kevy-alloc`, `kevy-compress`, `kevy-crypto`, `kevy-noise`, `kevy-num`,
`kevy-ranktree`, `kevy-scalar`, `kevy-seg`, `kevy-sparse`, `kevy-time`,
`kevy-vlog`, `kevy-tmpdir` and `kevy-bench`. Most programs use only the
crates in the table. `kevy-ffi`, `kevy-jni` and `kevy-napi` (the
native side of the language bindings), `kevy-chaos`,
`kevy-pubsub-bench` and `kevy-testnet` are not published.

**For AI agents & tools**: [`llms.txt`](llms.txt) (machine-first index) ·
[verb reference](docs/verb-reference.md) (all 286 verbs, generated from the
server's own metadata — the same rows `COMMAND DOCS` serves).

## Topic guides

| Topic | Doc |
|---|---|
| RDS workload mapping (SQL → kevy) | [`docs/rds-workloads.md`](docs/rds-workloads.md) |
| Migration playbook & toolchain | [`docs/migration.md`](docs/migration.md) |
| Configuration tuning | [`docs/tuning.md`](docs/tuning.md) |
| Persistence (AOF + RDB) | [`docs/persistence.md`](docs/persistence.md) |
| Pub/Sub | [`docs/pubsub.md`](docs/pubsub.md) |
| Replication | [`docs/replication.md`](docs/replication.md) |
| Cluster mode | [`docs/cluster.md`](docs/cluster.md) |
| Deploying behind a proxy (TLS) | [`docs/deploy-behind-a-proxy.md`](docs/deploy-behind-a-proxy.md) |
| Encrypted links between nodes | [`docs/encrypted-links.md`](docs/encrypted-links.md) |
| Lua scripting | [`docs/lua.md`](docs/lua.md) |
| Unix-domain socket | [`docs/uds.md`](docs/uds.md) |
| Async client | [`docs/async.md`](docs/async.md) |
| Browser / WASM | [`docs/wasm.md`](docs/wasm.md) |
| Electron apps | [`docs/electron.md`](docs/electron.md) |
| Tauri apps | [`docs/tauri.md`](docs/tauri.md) |
| IoT & feature tiers | [`docs/iot.md`](docs/iot.md) |
| Accept-shard sizing | [`docs/accept-shards.md`](docs/accept-shards.md) |
| The server's allocator (`kevy-alloc`) | [`docs/alloc.md`](docs/alloc.md) |
| Error reply reference | [`docs/error-replies.md`](docs/error-replies.md) |

## Out of scope

kevy is honest about what it does not do. By charter, these are
permanently out of scope and there is no plan to add them:

- **AUTH and TLS.** kevy assumes a trusted network. Front it with a
  TLS-terminating sidecar (stunnel, HAProxy, nginx `stream`) and an
  authentication proxy if you need either —
  [`docs/deploy-behind-a-proxy.md`](docs/deploy-behind-a-proxy.md) is
  the recipe, including why an HTTP reverse proxy cannot do this job.
  kevy's own encryption is optional and off unless configured: an
  encrypted client port for Rust clients over `kevys://`, and encrypted
  replication and election links between nodes —
  [`docs/encrypted-links.md`](docs/encrypted-links.md).
- **Multi-DC active-active and cross-DC replication.** Single-DC only.
- **Multi-database `SELECT`.** One keyspace per server.
- **ACL.** Single trust domain.
- **Gossip discovery and online resharding.** Cluster topology is
  declarative; resharding is offline.

If you need any of these, Redis Cluster, Valkey, or a hosted KV service
is the right fit.

## Build and test

```sh
cargo build --workspace --release
cargo test  --workspace
```

Stable Rust 1.97.0, Rust 2024 edition. Builds on Linux (`x86_64`,
`aarch64`) and macOS. `kevy-embedded` and its dependency closure also
build for `wasm32-unknown-unknown` and `wasm32-wasip1`.

## Roadmap and stability

The workspace is on the 7.x line. Persistence format, RESP wire
protocol, public Rust API, CLI flags, env vars, TOML schema, and
eviction semantics are add-only across each major line — and the
on-disk formats carry across majors in the upgrade direction: each
major opens the snapshots and AOF of the one before it as they are
(7.0 opens a 6.4 directory as it is; see
[docs/UPGRADING.md](docs/UPGRADING.md) and each hop's guide). Going
back a major is a documented step, not a guarantee. Additive features
land in minor releases without breaking earlier code.

## License

Licensed under either of MIT or Apache-2.0, at your option.

© 2026 GOLIA K.K.
