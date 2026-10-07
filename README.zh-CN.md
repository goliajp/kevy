# kevy

[English](README.md) · **简体中文** · [日本語](README.ja.md)

[![CI](https://github.com/goliajp/kevy/actions/workflows/ci.yml/badge.svg?branch=develop)](https://github.com/goliajp/kevy/actions/workflows/ci.yml?query=branch%3Adevelop)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)
![Rust stable](https://img.shields.io/badge/rust-stable-orange.svg)

一个纯 Rust、零依赖、兼容 Redis 的键值存储。可以作为独立服务器，
也可以作为进程内库，或两者并用——每种形态都讲 RESP2，所以
`redis-cli` 和所有 Redis 客户端库无需任何修改即可工作。

```sh
cargo install kevy
kevy --port 6379 &
redis-cli -p 6379 SET hello world
redis-cli -p 6379 GET hello
```

## kevy 是什么

kevy 以三种形态交付，全部构建自同一个引擎：

- **服务器**——兼容 Redis 线协议的守护进程。讲 RESP2，150 条命令的
  回复逐字节对照 valkey 9.1 校验。
- **嵌入式库**——`kevy-embedded` 是去掉网络层的同一个引擎。把它放进
  Rust 二进制里，直接调用 `Store`。纯 Rust、零依赖，feature 分档从
  裸 `core` KV 一路到完整的索引/复制面——并且两个极端都够得着：
  浏览器（npm 上的 [`@goliapkg/kevy`](docs/zh/wasm.md)）和
  600 KB 以内的静态 IoT 构建（[docs/iot.md](docs/iot.md)）。
- **客户端**——`kevy-client`（阻塞式）与 `kevy-client-async`（每种
  运行时一个 feature flag：tokio / smol / async-std）。两者都接受
  服务器 URL（`kevy://host:port`）；阻塞式客户端还能用同一种 URL
  打开进程内 store（`mem://name`），所以同一段代码两边都能跑。

## 服务引擎

kevy 的定位是给原本要跑「RDS + 前置缓存」的应用当主存储。在 Redis
兼容之上，它有声明式二级索引（range / unique / CJK 全文 / 向量 ANN，
含服务端混合 BM25 + KNN 融合）加一跳 hydration、可组合视图（虚拟与
物化 top-K）、带精确恢复点的 CDC feed（内建 outbox），以及带校验和
验证的迁移工具链。索引和视图在写路径里同步维护，也能从数据重建，所以
不会和数据产生偏差。verb 契约可以自描述（`COMMAND DOCS`、生成的参考
文档、`kevy-mcp` 里的 MCP 服务器）。可用性方面有带心跳/ACK 滞后报告
的流式复制、计划内零丢失交接（`FAILOVER`）、多数派崩溃选举，以及按需
启用的一致性阶梯（`WAIT`、读己之写 token、有界陈旧读、多数派围栏
写入）——见 [docs/zh/availability.md](docs/zh/availability.md)。
公开 Rust API 只有一个错误类型（`KevyError`）和一个 builder，并遵循
Rust API Guidelines（[docs/rust-api-7.0.md](docs/rust-api-7.0.md)）。
运行时按实例作用域化，一个进程可以跑多个互不干扰的 kevy；同一个引擎
还能进浏览器、上边缘设备（见下面两节）。
数据集不必装进 RAM。**透明分层存储**给
整个 store 一个 RAM 预算——冷值下沉到可丢弃的磁盘 value log、访问时
换回，冷键上每条命令语义精确不变，AOF 持久化契约逐字节不动——RAM
决定键的上限、磁盘决定数据的上限。**TABLE 层**在声明期把关系式声明
——类型化列、二级索引、复合 `ORDER BY` 路径、乃至 `kevy-sql` 直接编
译 PG/MySQL schema 文件——编译成具名索引，单表读路径始终是一次查表，
index-only 查询即使全表皆冷也只读 RAM。见
[docs/zh/tiering.md](docs/zh/tiering.md) 与
[docs/zh/tables.md](docs/zh/tables.md)。
这些主要指标在每次发布前都会重新测量：hydrated
行列表页 p99 < 1ms、写扇出 p99 < 200µs、ANN recall ≥ 0.9——见
[设计地图](docs/designing-on-kevy.md)、[cookbook](docs/cookbook.md)
与[性能页](PERFORMANCE.md)。

## 我应该选哪一个

| 场景 | 选择 |
|---|---|
| 我已有 Redis 客户端库，想要一个更快、更轻的 Redis | 服务器（`kevy`）|
| 我有一个 Rust 应用，不想再跑一个单独的进程 | 嵌入式库（`kevy-embedded`）|
| 我写 Rust，想跟 kevy 或 Redis 服务器通信 | `kevy-client`（阻塞式）|
| 我写 Rust，基于 `tokio` / `smol` / `async-std` | `kevy-client-async` |
| 我想让同一份代码用一个 URL 在嵌入式和服务器之间切换 | `kevy-client` + `kevy-embedded` |

## 安装

**连 kevy 服务器不需要装任何 kevy 包。** 它说 RESP，你手上已有的 Redis
客户端直接连得上——kevy 自己的动词（`IDX.*`、`VIEW.*`、`TABLE.*`、
`FEED.*`）走该客户端的原始命令通道即可。其中六种语言每次 push 都会在
CI 里对一台真实服务器跑同一套梯子（**clientgate**）：

| 语言 | 装这个客户端 | kevy 动词走 |
|---|---|---|
| Node | `npm i redis` / `npm i ioredis` | `sendCommand([...])` / `call(...)` |
| Go | `go get github.com/redis/go-redis/v9` | `client.Do(ctx, ...)` |
| .NET | `dotnet add package StackExchange.Redis` | `db.Execute(...)` |
| Python | `pip install redis` | `execute_command(...)` |
| C | `hiredis`（用你的包管理器）| `redisCommand(...)` |
| Rust | `cargo add kevy-client` | 类型化接口，外加 `cmd(...)` |

各语言完整示例见 [docs/clients.md](docs/clients.md)（英文）。

浏览器场景下引擎本身就是一个 npm 包——`npm install @goliapkg/kevy`
（见[在浏览器里](#在浏览器里)）。Node、Python、C#、Go、Java、Kotlin、
Flutter、React Native、Electron 的官方包在 [`bindings/`](bindings) 下，
都已进入各自语言的包仓库：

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

Swift 没有包仓库可上：SwiftPM 直接从本仓库的 tag 解析 `KevyKit`
（见 [bindings/apple/KevyKit](bindings/apple/KevyKit)）。

Rust 侧已在 crates.io：

```sh
# 服务器
cargo install kevy
# ……或者不装 Rust 工具链（Linux x86_64 / aarch64、macOS Apple Silicon）
npm install -g @goliapkg/kevy-bin

# 嵌入式库
cargo add kevy-embedded

# 阻塞客户端
cargo add kevy-client

# 异步客户端(选一个运行时 feature)
cargo add kevy-client-async --features tokio
```

预构建的服务器二进制随每个 [GitHub Release](https://github.com/goliajp/kevy/releases)
附带，覆盖 Linux x86_64、Linux aarch64 和 macOS Apple Silicon。
多架构 Docker 镜像同时发布到 [Docker Hub](https://hub.docker.com/r/goliakk/kevy)
和 [GitHub Container Registry](https://github.com/goliajp/kevy/pkgs/container/kevy)：

```sh
docker run --rm -p 6379:6379 goliakk/kevy:latest
```

## 快速开始

### 服务器

```sh
kevy --port 6379 &
redis-cli -p 6379 SET foo bar
redis-cli -p 6379 GET foo
```

配置优先级从高到低为：CLI 参数 → 环境变量 → TOML 文件 → 内置默认值。
完整的带注释 schema 见 [`crates/kevy/kevy.toml.example`](crates/kevy/kevy.toml.example)。

### 嵌入式库

```rust
use kevy_embedded::{Config, Store};

let store = Store::open(Config::default().without_aof())?;
store.set(b"key", b"value")?;
assert_eq!(store.get(b"key")?, Some(b"value".to_vec()));
# Ok::<(), kevy_embedded::KevyError>(())
```

`Store` 实现了 `Clone`，所有方法都接收 `&self`，所以克隆可以在线程
之间自由移动。要用文件支持的存储，使用
`Config::default().with_persist("/var/lib/myapp")`。

### 阻塞客户端

```rust
use kevy_client::Connection;

let mut conn = Connection::connect("tcp://127.0.0.1:6379")?;
conn.set(b"k", b"v")?;
let v = conn.get(b"k")?;
assert_eq!(v.as_deref(), Some(&b"v"[..]));
# Ok::<(), kevy_client::KevyError>(())
```

同一套 URL 表面也接受 `mem://app` 作为进程内后端，所以同一套代码
路径在测试中跑嵌入式存储、在生产中跑联网服务器。

### 异步客户端

```rust,no_run
use kevy_client_async::AsyncConnection;

# async fn run() -> std::io::Result<()> {
let mut conn = AsyncConnection::connect("tcp://127.0.0.1:6379").await?;
conn.set(b"k", b"v").await?;
let v = conn.get(b"k").await?;
# Ok(())
# }
```

默认的运行时 feature 是 `tokio`。要用 `smol` 或 `async-std`，设
`default-features = false` 再打开那一个；一个运行时都没有，或者同时开
两个，crate 都不能编译。异步客户端只连服务器（`kevy://`、`redis://`、
`tcp://`，以及通过 `connect_secure_url` 连的 `kevys://`）。

## 在浏览器里

kevy 在浏览器里是一个真正的存储：npm 包
[`@goliapkg/kevy`](https://www.npmjs.com/package/@goliapkg/kevy) 把
编译到 `wasm32-unknown-unknown` 的引擎装进一个手写的 ES module
loader——没有 wasm-bindgen，边界两侧都是零依赖；七个文件，
过网络时 gzip 后 714 KB。

```sh
npm install @goliapkg/kevy
```

```js
import { open } from "@goliapkg/kevy";

const db = await open({ persist: { name: "app" } });
db.set("session", "abc123", { ttlMs: 60_000 });
db.subscribe("events", (payload) => { /* 任何 tab 里都会触发 */ });
```

- **可持久**：写入以 kevy append-only log 的形式流入 OPFS
  （IndexedDB 兜底），与原生 kevy 字节同格——浏览器里写出的日志
  可以在服务器上原样 replay。
- **跨 tab pub/sub**：走 BroadcastChannel 桥，与服务器同样的
  at-most-once 契约。
- **在存储该快的地方快**：点读是 IndexedDB 的 77–86×，点写
  166–189×，持久写吞吐是其 12.6–17.4×
  （[`bench/WASM-BENCH.md`](bench/WASM-BENCH.md)）。

loader API 与 ABI 契约见 [docs/zh/wasm.md](docs/zh/wasm.md)；
[kevy.golia.jp/demo](https://kevy.golia.jp/demo/) 是这一切的在线
版本——一个带持久化和跨 tab pub/sub 的浏览器 REPL，没有任何后端。

## 在边缘设备上（IoT）

同一个嵌入式库也能向下伸缩。`kevy-embedded` 按 feature 分档
（`core` / `persist` / `index` / `text` / `vector` / `replicate` /
`listener` / `tier` / `streams-geo`，另有可选的 `host-log`；默认除
`host-log` 外全开）。只用 `core` 档的程序编译成静态 musl 二进制最多
600 KB（x86_64 实测 454 KB），空 store 打开后 RSS 不到 2 MB；任何一个
数字超出，[`bench/iotgate.sh`](bench/iotgate.sh) 都会失败。

- `aarch64` 与 `armv7` 的静态 musl 交叉构建在 CI 里有门禁。
- 再往下到 Linux 之外：`kevy-store` 和它依赖的 crate（`kevy-hash`、
  `kevy-bytes`、`kevy-map`、`kevy-ranktree`、`kevy-sparse`、
  `kevy-num`），再加上 `kevy-madvise`，支持 `no_std` + `alloc`；CI
  在 Cortex-M 目标（`thumbv7em-none-eabihf`）上检查它们。

档位表、预算与传感器缓存示例见 [docs/iot.md](docs/iot.md)。

## 性能

来自裸机基准测试套件的一段代表性切片（16 核 Linux 机器，服务器和
客户端分别 pin 在不相交的核心上，TCP loopback）。下面的 KV 行来自
`bench/arena.sh`，2026-10-01 重测（kevy 7.0.0）：每个引擎 4 核，逐格取
15 个计时窗口（3 轮，每轮 5 个）的中位数；吞吐读的是各服务端自己的命令计数器。
带 `≥` 的数字是压测端喂不满时的读数，引擎至少有这么快；竞品这样的数字不算倍数
（下面 Dragonfly 的 GET）。完整方法、每种 workload 以及
注意事项见 [`PERFORMANCE.md`](PERFORMANCE.md)；每个数字都可以由
[`bench/`](bench/) 里的脚本复现。

| Workload | kevy | valkey 9.1 | 比值 |
|---|---:|---:|---:|
| `GET -c 50 -P 16` | 8.73 M/s | 4.04 M/s | **2.16×** |
| `SET -c 50 -P 16` | ≥ 7.41 M/s | 2.01 M/s | **≥ 3.68×** |
| Pub/sub 扇出（50 订阅）| 23.1 M/s | 5.1 M/s | **4.52×** |
| 嵌入式 `get`（命中）| 9.0 M/s | — | （Redis 无进程内形态）|

同一个 `GET -c 50 -P 16` 面，同一台机器上对打四个引擎——kevy
以 8.73 M/s 分别对阵（同一批运行；方法见
[`PERFORMANCE.md`](PERFORMANCE.md)）：

| 引擎 | kevy 领先 |
|---|---:|
| valkey 9.1.2 | **2.16×** |
| redis 8.10.2 | **1.60×** |
| dragonfly 2.0.0 | — |

这些比值**低于 2026-07-19 之前公布的数字**，原因在尺子，不在引擎。
早先的数字读的是 `redis-benchmark` 自报速率，而它在 `--threads` 下
只能被自己的 250 ms 采样计时器量化，因此系统性偏低——而且各引擎
偏低的程度不同，比值也就跟着失真。改成服务端计数后量化消失：kevy
自己的数字反而**上升**（6.39 → 7.24 M/s），只是每个竞品上升得更多。

Pub/sub 与嵌入式两行来自各自的测试台，不在本次重测范围内。

Serving 面对打 redis-stack 7.4.7（RediSearch），同种子同语料、
recall 对齐（[`PERFORMANCE.md`](PERFORMANCE.md)）：

| 查询类 | kevy | RediSearch | 判定 |
|---|---:|---:|---|
| 全文检索（BM25 top-10）| 330 qps | 273 qps | **+21% qps**，p95 持平 |
| ANN KNN @ recall 1.000 | 0.48 ms | 0.79 ms | **快 1.64×** |
| GROUP BY top-100 | 1.9 ms | 202.9 ms | **110×**（写时聚合）|
| 数值范围 + hydrate | 0.19 ms | 0.43 ms | **2.3×** |

一个完整的服务器是一个 768 KB 的 stripped 二进制，启动后驻留内存
不到 5 MB。

**要升级？** 当前这一跳是 [docs/zh/upgrading-6.4-to-7.0.md](docs/zh/upgrading-6.4-to-7.0.md)：
协议客户端不用改代码，数据目录原样打开。换二进制之前，先检查
`maxmemory`（同样的数据，`used_memory` 读数约高 1.5 倍）；有副本的话，
先升级主节点。Rust 调用方照 [docs/rust-api-7.0.md](docs/rust-api-7.0.md)
改，Go 调用方改用 `kevy-go/v7`，把 `kevy-cli doctor` 等工具当裸词调用的
脚本要把工具挪到 `--kevy` 后面。指南还写了退回 6.4 之前要做什么、修掉了
哪些丢数据的缺陷；里面每一条关于新旧版本混用的说法，都对 6.4.0 的二进制
实测过。更早的几跳见 [docs/zh/upgrading-6.3-to-6.4.md](docs/zh/upgrading-6.3-to-6.4.md)
和 [docs/zh/upgrading-6.2-to-6.3.md](docs/zh/upgrading-6.2-to-6.3.md)。
[docs/UPGRADING.md](docs/UPGRADING.md) 讲更老的 major——3.x → 4.0（wire
与磁盘原样延续；Rust API 做了一次性变更，每个改名都有对照表和一条规则）
以及 2.x → 3.x（换二进制 + 升依赖）。沿升级方向，快照和 AOF 跨 major
原样加载。

## 兼容性

150 条命令的回复对照 valkey 9.1 逐字节校验，覆盖全部五种 Redis 数据
类型（String、Hash、List、Set、Sorted Set）外加 Streams、Pub/Sub
（频道 + 模式）、事务（`MULTI` / `EXEC` / `WATCH` / `UNWATCH`）、
阻塞式 pop，以及标准的运维操作和持久化 verb。每条校验同时问 Redis；
valkey 和 Redis 回答不同时，kevy 的回答必须是两者之一。完整命令清单见
[`MIGRATION-FROM-VALKEY.md`](MIGRATION-FROM-VALKEY.md)。

针对 kevy 端到端验证过的客户端库：

| 语言 | 库 | 版本 |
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

全部针对一个默认的 `kevy --port 6379` 实例不加修改地运行通过。

## Crate 一览

| Crate | 角色 |
|---|---|
| [`kevy`](crates/kevy) | 服务器二进制和库入口 |
| [`kevy-embedded`](crates/kevy-embedded) | 进程内 KV，提供 Redis 形态的 Rust API |
| [`kevy-client`](crates/kevy-client) | 阻塞式 RESP 客户端；URL 立面统一服务器和进程内后端——**从 6.2.1 起与 workspace 同版本**（之前是自己的 2.x 版本线，见 [docs/upgrading-6.2.0-to-6.2.1.md](docs/upgrading-6.2.0-to-6.2.1.md)） |
| [`kevy-client-async`](crates/kevy-client-async) | `kevy-client` 的异步镜像，支持 tokio / smol / async-std——**从 6.2.1 起与 workspace 同版本**，和 `kevy-client` 一样 |
| [`kevy-cluster-rw`](crates/kevy-cluster-rw) | 主写 / 从读的客户端封装 |
| [`kevy-cli`](crates/kevy-cli) | 兼容 redis-cli 的 REPL，`--kevy` 后面是运维工具：备份与恢复、迁移工具链（import / export / verify / diff / inspect / digest）、SQL schema 编译 |
| [`kevy-config`](crates/kevy-config) | TOML 配置 schema，处理 CLI/env/file 的优先级 |
| [`kevy-resp-client`](crates/kevy-resp-client) | 底层 RESP2 客户端原语 |
| [`kevy-bytes`](crates/kevy-bytes) | 拥有所有权的字节串，带 inline-or-heap 短字符串优化 |
| [`kevy-hash`](crates/kevy-hash) | 面向单信任域 keyspace 的快速非加密哈希 |
| [`kevy-map`](crates/kevy-map) | Swiss-table 哈希表，带 SIMD 分组扫描 |
| [`kevy-resp`](crates/kevy-resp) | 零分配的 RESP2 / 3 parser |
| [`kevy-ring`](crates/kevy-ring) | 有界无锁 SPSC 队列 |
| [`kevy-madvise`](crates/kevy-madvise) | Linux `MADV_HUGEPAGE` 封装；其他平台是 no-op |
| [`kevy-uring`](crates/kevy-uring) | 纯 Rust io_uring 绑定——不链接 liburing |
| [`kevy-geo`](crates/kevy-geo) | 地理空间命令原语 |
| [`kevy-wasm`](crates/kevy-wasm) | 浏览器构建：手写 C ABI + `@goliapkg/kevy` loader |
| [`kevy-lua`](crates/kevy-lua) | Lua 脚本桥接（基于 [luna](https://github.com/goliajp/luna) 运行时）|

其余已发布的 crate 是服务器和嵌入式库的组成部分：`kevy-store`、
`kevy-verbs`、`kevy-rt`、`kevy-persist`、`kevy-sys`、`kevy-elect`、
`kevy-replicate`、`kevy-scope`、`kevy-lua-host`、`kevy-index`、
`kevy-text`、`kevy-vector`、`kevy-window`、`kevy-sql`、`kevy-mcp`
（MCP 服务器）、`kevy-alloc`、`kevy-compress`、`kevy-crypto`、
`kevy-noise`、`kevy-num`、`kevy-ranktree`、`kevy-scalar`、`kevy-seg`、
`kevy-sparse`、`kevy-time`、`kevy-vlog`、`kevy-tmpdir` 和
`kevy-bench`。大多数程序只用上表里的 crate。`kevy-ffi`、`kevy-jni`、
`kevy-napi`（各语言绑定的原生部分）、`kevy-chaos`、
`kevy-pubsub-bench` 和 `kevy-testnet` 不发布。

**给 AI agent 与工具**：[`llms.txt`](llms.txt)（机器优先的索引）·
[verb 参考](docs/verb-reference.md)（全部 286 个 verb，由服务器
自身的元数据生成——与 `COMMAND DOCS` 返回的是同一批行）。

## 主题指南

| 主题 | 文档 |
|---|---|
| RDS workload 映射（SQL → kevy）| [`docs/zh/rds-workloads.md`](docs/zh/rds-workloads.md) |
| 迁移手册与工具链 | [`docs/migration.md`](docs/migration.md) |
| 配置调优 | [`docs/zh/tuning.md`](docs/zh/tuning.md) |
| 持久化（AOF + RDB）| [`docs/zh/persistence.md`](docs/zh/persistence.md) |
| Pub/Sub | [`docs/zh/pubsub.md`](docs/zh/pubsub.md) |
| 复制 | [`docs/zh/replication.md`](docs/zh/replication.md) |
| Cluster 模式 | [`docs/zh/cluster.md`](docs/zh/cluster.md) |
| Lua 脚本 | [`docs/lua.md`](docs/lua.md) |
| Unix 域套接字 | [`docs/zh/uds.md`](docs/zh/uds.md) |
| 异步客户端 | [`docs/zh/async.md`](docs/zh/async.md) |
| 浏览器 / WASM | [`docs/zh/wasm.md`](docs/zh/wasm.md) |
| IoT 与 feature 档位 | [`docs/iot.md`](docs/iot.md) |
| Accept-shard 容量规划 | [`docs/accept-shards.md`](docs/accept-shards.md) |
| 错误回复参考 | [`docs/error-replies.md`](docs/error-replies.md) |

## 不在范围

kevy 对自己不做什么很诚实。按章程，以下事项**永久**不在范围内，
也没有添加计划：

- **面向客户端的 AUTH 和 TLS。** kevy 假设运行在可信网络上。如果需要任一，
  请在前面放一个 TLS 终止 sidecar（envoy、stunnel）和一个认证代理，
  做法见 [`docs/deploy-behind-a-proxy.md`](docs/zh/deploy-behind-a-proxy.md)。
  kevy 自己的加密是可选的，默认关闭：给 Rust 客户端用的加密客户端端口（`kevys://`），
  以及节点之间复制和选举的加密链路，见 [`docs/encrypted-links.md`](docs/zh/encrypted-links.md)。
- **多 DC active-active 与跨 DC 复制。** 仅单 DC。
- **多数据库 `SELECT`。** 一台服务器只有一个 keyspace。
- **ACL。** 单一信任域。
- **Gossip 发现与在线 resharding。** Cluster 拓扑是声明式的；
  resharding 是离线的。

如果上述需求里有任何一项是必须的，Redis Cluster、Valkey 或者一个
托管的 KV 服务才是合适的选择。

## 构建与测试

```sh
cargo build --workspace --release
cargo test  --workspace
```

Stable Rust 1.97.0，Rust 2024 edition。在 Linux（`x86_64`、`aarch64`）
和 macOS 上构建。`kevy-embedded` 及其依赖闭包也可以构建到
`wasm32-unknown-unknown` 与 `wasm32-wasip1`。

## 路线图与稳定性

workspace 当前处在 7.x 线上。持久化格式、RESP 线协议、公开的
Rust API、CLI 参数、环境变量、TOML schema 以及驱逐语义在每条主线内
**只增不减**——而且沿升级方向，磁盘格式跨 major 延续：每个 major 都能
原样打开上一个 major 的快照和 AOF（7.0 原样打开 6.4 的目录；见
[docs/UPGRADING.md](docs/UPGRADING.md) 和每一跳的指南）。退回上一个
major 要按文档走一步，不保证原样可用。新增功能在 minor 发布里落地，
不破坏既有代码。

## License

按 MIT 或 Apache-2.0 二选一授权，由你选择。

© 2026 GOLIA K.K.
