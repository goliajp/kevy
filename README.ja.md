# kevy

[English](README.md) · [简体中文](README.zh-CN.md) · **日本語**

[![CI](https://github.com/goliajp/kevy/actions/workflows/ci.yml/badge.svg?branch=develop)](https://github.com/goliajp/kevy/actions/workflows/ci.yml?query=branch%3Adevelop)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)
![Rust stable](https://img.shields.io/badge/rust-stable-orange.svg)

純粋なRustで書かれた、依存ゼロのRedis互換キーバリューストアです。
スタンドアロンサーバーとして、プロセス内ライブラリとして、あるいはその
両方として利用できます。どの形態でもRESP2を話すため、`redis-cli`や
あらゆるRedisクライアントライブラリがそのまま動作します。

```sh
cargo install kevy
kevy --port 6379 &
redis-cli -p 6379 SET hello world
redis-cli -p 6379 GET hello
```

## kevyとは

kevyは同一のエンジンから三つの形態で提供されます。

- **サーバー** — Redisワイヤ互換のデーモンです。RESP2を話し、150個の
  コマンドについてvalkey 9.1と返答をバイト単位で照合しています。
- **組み込みライブラリ** — `kevy-embedded`はネットワークのない同じ
  エンジンです。Rustバイナリに組み込んで`Store`を直接呼び出せます。
  純粋なRust、依存ゼロ。素の`core` KVからインデックス／レプリケー
  ションのフルサーフェスまでfeatureで段階化されており、両極端にも
  届きます——ブラウザ（npmの[`@goliapkg/kevy`](docs/ja/wasm.md)）と
  600 KB以内の静的IoTビルド（[docs/iot.md](docs/iot.md)）です。
- **クライアント** — `kevy-client`（ブロッキング）と`kevy-client-async`
  （ランタイムごとにfeature flag一つ：tokio / smol / async-std）が
  あります。どちらもサーバーのURL（`kevy://host:port`）を受け取り、
  ブロッキング版は同じ形のURLでプロセス内ストア（`mem://name`）も
  開けるので、同一のコードがどちらでも動きます。

## サービングエンジン

kevyは、従来なら「RDS+前段キャッシュ」で構成していたアプリケーションの
プライマリストアになることを想定しています。Redis互換に加えて、宣言型
セカンダリインデックス（range / unique / CJK全文検索 / ベクトルANN。
サーバーサイドでBM25とKNNを融合するハイブリッド検索付き）とワンホップの
hydration、合成可能なビュー（仮想およびマテリアライズドtop-K）、正確な
復旧ポイントを持つCDCフィード（組み込みのoutbox）、チェックサム検証付きの
移行ツールチェーンがあります。インデックスとビューは書き込みパスで維持
され、データから再構築もできるので、データとずれることはありません。
verbコントラクトは自己記述的です（`COMMAND DOCS`、自動生成リファレンス、
`kevy-mcp`のMCPサーバー）。可用性の面では、ハートビート/ACKによるラグの
報告を持つストリーミングレプリケーション、計画的なゼロロスの引き継ぎ
（`FAILOVER`）、クォーラムによるクラッシュ選出、そしてオプトインの整合性
ラダー（`WAIT`、read-your-writesトークン、上限付きステイルネス、
クォーラムでフェンスされた書き込み）があります。詳細は
[docs/availability.md](docs/availability.md)を参照してください。
公開Rust APIのエラー型は一つ（`KevyError`）、builderも一つで、Rust API
Guidelinesに従っています（[docs/rust-api-7.0.md](docs/rust-api-7.0.md)）。
ランタイムはインスタンススコープで、一つのプロセスで独立した複数のkevyを
走らせられます。そして同じエンジンがブラウザにもエッジデバイスにも
届きます（下の二つのセクション）。
データセットはRAMに収まる必要がありません。**透過的ティアリング**はストアにRAM予算を
与えます——コールドな値は使い捨てのディスク上value logへ退避し、
アクセス時に戻ります。コールドキーでもすべてのコマンドの意味は
厳密に不変で、AOFの永続化コントラクトはバイト単位で無変更——RAMが
キー数の上限を、ディスクがデータ量の上限を決めます。**TABLE
レイヤー**は宣言時に、型付きカラム・セカンダリインデックス・複合
`ORDER BY`パス、さらには`kevy-sql`によるPG/MySQLスキーマファイル
までを名前付きインデックスへコンパイルします。単一テーブルの
読み取りは参照のままで、index-onlyクエリは全行がコールドでも
RAMだけで答えます。
[docs/ja/tiering.md](docs/ja/tiering.md)と
[docs/ja/tables.md](docs/ja/tables.md)を参照してください。
主要な数値はリリースのたびに再計測されます。hydrated
行リストページのp99 < 1ms、書き込みファンアウトのp99 < 200µs、
ANN recall ≥ 0.9 — [設計マップ](docs/designing-on-kevy.md)、
[クックブック](docs/cookbook.md)、
[性能ページ](PERFORMANCE.md)を参照してください。

## どれを使えばよいか

| 状況 | 選ぶもの |
|---|---|
| すでにRedisクライアントライブラリがあり、より速く軽いRedisが欲しい | サーバー（`kevy`）|
| Rustアプリがあり、別プロセスを起動したくない | 組み込みライブラリ（`kevy-embedded`）|
| RustからkevyまたはRedisサーバーと話したい | `kevy-client`（ブロッキング）|
| `tokio` / `smol` / `async-std`のRustで書いている | `kevy-client-async` |
| URL一つで組み込みとサーバーを切り替えられる同一コードが欲しい | `kevy-client` + `kevy-embedded` |

## インストール

**kevyサーバーに繋ぐのに、kevy製のパッケージは要りません。** RESPを話す
ので、お使いの言語に既にあるRedisクライアントがそのまま繋がります。kevy
独自の動詞（`IDX.*`／`VIEW.*`／`TABLE.*`／`FEED.*`）は、そのクライアントの
raw コマンド経路から届きます。うち6言語は、push のたびにCIで実サーバーへ
同じ梯子を流しています（**clientgate**）。

| 言語 | 入れるクライアント | kevyの動詞は |
|---|---|---|
| Node | `npm i redis` ／ `npm i ioredis` | `sendCommand([...])` ／ `call(...)` |
| Go | `go get github.com/redis/go-redis/v9` | `client.Do(ctx, ...)` |
| .NET | `dotnet add package StackExchange.Redis` | `db.Execute(...)` |
| Python | `pip install redis` | `execute_command(...)` |
| C | `hiredis`（パッケージマネージャで）| `redisCommand(...)` |
| Rust | `cargo add kevy-client` | 型付きAPI＋`cmd(...)` |

言語ごとの完全な例は [docs/clients.md](docs/clients.md)（英語）にあります。

ブラウザではエンジン自体がnpmパッケージです——`npm install @goliapkg/kevy`
（[ブラウザで](#ブラウザで)）。Node／Python／C#／Go／Java／Kotlin／
Flutter／React Native／Electronの公式パッケージは [`bindings/`](bindings)
にあり、いずれも各言語のレジストリに公開されています。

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

Swiftには載せるレジストリがありません。SwiftPMが本リポジトリのタグから
`KevyKit`を解決します（[bindings/apple/KevyKit](bindings/apple/KevyKit)を参照）。

Rust側はcrates.ioにあります。

```sh
# サーバー
cargo install kevy
# ……またはRustツールチェーンなしで（Linux x86_64 / aarch64、macOS Apple Silicon）
npm install -g @goliapkg/kevy-bin

# 組み込みライブラリ
cargo add kevy-embedded

# ブロッキングクライアント
cargo add kevy-client

# 非同期クライアント(ランタイムfeatureを一つ選ぶ)
cargo add kevy-client-async --features tokio
```

ビルド済みのサーバーバイナリは各[GitHub Release](https://github.com/goliajp/kevy/releases)
に添付されており、Linux x86_64、Linux aarch64、macOS Apple Siliconに
対応しています。マルチアーキテクチャのDockerイメージは
[Docker Hub](https://hub.docker.com/r/goliakk/kevy)と
[GitHub Container Registry](https://github.com/goliajp/kevy/pkgs/container/kevy)
の両方に公開されています。

```sh
docker run --rm -p 6379:6379 goliakk/kevy:latest
```

## クイックスタート

### サーバー

```sh
kevy --port 6379 &
redis-cli -p 6379 SET foo bar
redis-cli -p 6379 GET foo
```

設定の優先順位はCLIフラグ → 環境変数 → TOMLファイル → 組み込み
デフォルトの順です。注釈付きの完全なスキーマは
[`crates/kevy/kevy.toml.example`](crates/kevy/kevy.toml.example)にあります。

### 組み込みライブラリ

```rust
use kevy_embedded::{Config, Store};

let store = Store::open(Config::default().without_aof())?;
store.set(b"key", b"value")?;
assert_eq!(store.get(b"key")?, Some(b"value".to_vec()));
# Ok::<(), kevy_embedded::KevyError>(())
```

`Store`は`Clone`であり、すべてのメソッドが`&self`を取るため、クローンを
スレッド間で自由に移動できます。ファイルバックドストアにするには
`Config::default().with_persist("/var/lib/myapp")`を使ってください。

### ブロッキングクライアント

```rust
use kevy_client::Connection;

let mut conn = Connection::connect("tcp://127.0.0.1:6379")?;
conn.set(b"k", b"v")?;
let v = conn.get(b"k")?;
assert_eq!(v.as_deref(), Some(&b"v"[..]));
# Ok::<(), kevy_client::KevyError>(())
```

同じURLの表面に`mem://app`を渡せばプロセス内のバックエンドに接続できる
ため、同じコードパスがテストでは組み込みストアに、本番ではネットワーク
経由のサーバーに対して動作します。

### 非同期クライアント

```rust,no_run
use kevy_client_async::AsyncConnection;

# async fn run() -> std::io::Result<()> {
let mut conn = AsyncConnection::connect("tcp://127.0.0.1:6379").await?;
conn.set(b"k", b"v").await?;
let v = conn.get(b"k").await?;
# Ok(())
# }
```

デフォルトのランタイムfeatureは`tokio`です。`smol`か`async-std`を
使うには`default-features = false`にしてそれを有効にします。ランタイムが
一つもない場合と二つ以上の場合、クレートはコンパイルできません。非同期
クライアントが接続するのはサーバーだけです（`kevy://`、`redis://`、
`tcp://`、そして`connect_secure_url`経由の`kevys://`）。

## ブラウザで

kevyはブラウザの中で本物のストアとして動きます。npmパッケージ
[`@goliapkg/kevy`](https://www.npmjs.com/package/@goliapkg/kevy)は、
`wasm32-unknown-unknown`向けにコンパイルしたエンジンを手書きの
ESモジュールローダーに包んで出荷します——wasm-bindgenなし、境界の
両側とも依存ゼロ。七ファイル、回線上はgzipで688 KBです。

```sh
npm install @goliapkg/kevy
```

```js
import { open } from "@goliapkg/kevy";

const db = await open({ persist: { name: "app" } });
db.set("session", "abc123", { ttlMs: 60_000 });
db.subscribe("events", (payload) => { /* どのタブからでも発火 */ });
```

- **永続化**：書き込みはkevyのappend-onlyログとしてOPFSに流れます
  （IndexedDBフォールバック）。ネイティブkevyとバイト互換なので、
  ブラウザで書いたログはサーバーでそのままreplayできます。
- **タブ間pub/sub**：BroadcastChannelブリッジ経由。サーバーと同じ
  at-most-once契約です。
- **ストアとして速いべきところで速い**：ポイント読み取りは
  IndexedDBの77–86×、ポイント書き込みは166–189×、永続書き込みは
  そのレートの12.6–17.4×です
  （[`bench/WASM-BENCH.md`](bench/WASM-BENCH.md)）。

ローダーAPIとABI契約は[docs/ja/wasm.md](docs/ja/wasm.md)を、
[kevy.golia.jp/demo](https://kevy.golia.jp/demo/)ではこの全部が
ライブで動きます——永続化とタブ間pub/sub付きのブラウザREPL、
バックエンドなしです。

## エッジデバイスで（IoT）

同じ組み込みライブラリは下方向にもスケールします。`kevy-embedded`は
featureで段階化されています（`core` / `persist` / `index` / `text` /
`vector` / `replicate` / `listener` / `tier` / `streams-geo`、それに
オプトインの`host-log`。デフォルトは`host-log`以外の全部入り）。`core`
段だけを使うプログラムは最大600 KB（x86_64の実測で454 KB）の静的musl
バイナリになり、空のストアを2 MB未満のRSSで開きます。どちらかの数値を
超えると[`bench/iotgate.sh`](bench/iotgate.sh)が失敗します。

- `aarch64`と`armv7`の静的muslクロスビルドはCIでゲートされています。
- さらにLinuxの外へ：`kevy-store`とそれが依存するクレート（`kevy-hash`、
  `kevy-bytes`、`kevy-map`、`kevy-ranktree`、`kevy-sparse`、
  `kevy-num`）、それに`kevy-madvise`は`no_std` + `alloc`でビルドでき、
  CIがCortex-Mターゲット（`thumbv7em-none-eabihf`）で確認しています。

ティア表、予算、センサーキャッシュの例は[docs/iot.md](docs/iot.md)を
参照してください。

## パフォーマンス

ベアメタルベンチマークスイートからの代表的な抜粋です（16コアのLinux
マシン、サーバーとクライアントは互いに重ならないコアにピン留め、TCP
loopback）。下記のKV行は`bench/arena.sh`を2026-10-01に再測定した値（kevy 7.0.0）
です。エンジンごとに4コアを与え、セルごとに15の計測窓（5窓を3ラウンド）の
中央値を取っています。スループットは各サーバー自身のコマンドカウンタで
読んだものです。`≥`の付いた数字は負荷生成側が追いつかなかったときの値で、
エンジンは少なくともその速さが出ます。競合のそうした数字には倍率を付けて
いません（下のDragonflyのGET）。詳細な手法、全ワークロード、注意点は
[`PERFORMANCE.md`](PERFORMANCE.md)にあり、すべての数値は
[`bench/`](bench/)のスクリプトから再現可能です。

| ワークロード | kevy | valkey 9.1 | 比率 |
|---|---:|---:|---:|
| `GET -c 50 -P 16` | 8.73 M/s | 4.04 M/s | **2.16×** |
| `SET -c 50 -P 16` | ≥ 7.41 M/s | 2.01 M/s | **≥ 3.68×** |
| Pub/subファンアウト（50 subs）| 23.1 M/s | 5.1 M/s | **4.52×** |
| 組み込み`get`（ヒット）| 9.0 M/s | — | （in-processのRedisは無い）|

同じ`GET -c 50 -P 16`の面を、同一マシン上で四つのエンジンと対戦
——kevyは8.73 M/sでそれぞれに対して（同じ測定。手法は
[`PERFORMANCE.md`](PERFORMANCE.md)）：

| エンジン | kevyのリード |
|---|---:|
| valkey 9.1.2 | **2.16×** |
| redis 8.10.2 | **1.60×** |
| dragonfly 2.0.0 | — |

これらの比率は**2026-07-19以前に公表した値より低い**ですが、原因は
エンジンではなく物差しです。以前の数値は`redis-benchmark`自身の
報告レートで、`--threads`下では同ベンチの250 msサンプリングタイマーの
倍数に量子化されるため系統的に低く出ます——しかもエンジンごとに
低く出る度合いが違うので、比率も歪みます。サーバー側で数えると
量子化は消え、kevy自身の数値はむしろ**上がりました**（6.39 →
7.24 M/s）。競合はそれ以上に上がった、というだけです。

Pub/subと組み込みの2行はそれぞれ別のハーネスによるもので、今回の
再測定の対象外です。

サービング面はredis-stack 7.4.7（RediSearch）と同一シード・
同一コーパスでrecallを揃えて比較（[`PERFORMANCE.md`](PERFORMANCE.md)）：

| クエリ種別 | kevy | RediSearch | 判定 |
|---|---:|---:|---|
| 全文検索（BM25 top-10）| 330 qps | 273 qps | **+21% qps**、p95同等 |
| ANN KNN @ recall 1.000 | 0.48 ms | 0.79 ms | **1.64×高速** |
| GROUP BY top-100 | 1.9 ms | 202.9 ms | **110×**（書き込み時集約）|
| 数値レンジ + hydrate | 0.19 ms | 0.43 ms | **2.3×** |

完全なサーバーはストリップ後768 KBのバイナリで、5 MB未満のRSSで
起動します。

**アップグレードは？** 今のホップは[docs/ja/upgrading-6.4-to-7.0.md](docs/ja/upgrading-6.4-to-7.0.md)
です。プロトコル経由のクライアントはコードの変更不要で、データ
ディレクトリはそのまま開けます。バイナリを差し替える前に `maxmemory`
を確認してください（同じデータで `used_memory` が約 1.5 倍に読めます）。
レプリカがあるならプライマリを先に上げます。Rust から使う場合は
[docs/rust-api-7.0.md](docs/rust-api-7.0.md)に従い、Go からは `kevy-go/v7`
を import し、`kevy-cli doctor` などのツールを裸の単語で呼ぶスクリプトは
ツールを `--kevy` の後ろに移します。6.4 に戻す前にすること、直した
データ喪失の欠陥もガイドにあり、バージョン混在についての記述はどれも
6.4.0 のバイナリに対して実測しています。その前のホップは
[docs/ja/upgrading-6.3-to-6.4.md](docs/ja/upgrading-6.3-to-6.4.md)と
[docs/ja/upgrading-6.2-to-6.3.md](docs/ja/upgrading-6.2-to-6.3.md)です。
[docs/UPGRADING.md](docs/UPGRADING.md)はそれより古いメジャーを扱います——
3.x → 4.0（ワイヤとディスクはそのまま。Rust APIは一度だけ変わり、
リネームごとに対照表と規則があります）と2.x → 3.x（バイナリ差し替え +
依存バージョンアップ）です。アップグレード方向では、スナップショットと
AOFはメジャーをまたいでそのまま読み込めます。

## 互換性

150個のコマンドがvalkey 9.1と返答をバイト単位で照合されており、Redisの
5つのデータ型（String、Hash、List、Set、Sorted Set）すべてに加えて
Streams、Pub/Sub（channel + pattern）、トランザクション（`MULTI` /
`EXEC` / `WATCH` / `UNWATCH`）、ブロッキングpop、および標準的な
操作・永続化系verbをカバーしています。各照合ではRedisにも同じ
コマンドを送り、valkeyとRedisの返答が異なる場合は、kevyの返答が
そのどちらかと一致することを求めます。コマンドの完全な一覧は
[`MIGRATION-FROM-VALKEY.md`](MIGRATION-FROM-VALKEY.md)にあります。

kevyに対してエンドツーエンドで検証済みのクライアントライブラリ：

| 言語 | ライブラリ | バージョン |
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

いずれもデフォルトの`kevy --port 6379`インスタンスに対して無修正で
動作します。

## クレート

| クレート | 役割 |
|---|---|
| [`kevy`](crates/kevy) | サーバーバイナリとライブラリのエントリポイント |
| [`kevy-embedded`](crates/kevy-embedded) | Redis形状のRust APIを持つプロセス内KV |
| [`kevy-client`](crates/kevy-client) | ブロッキングRESPクライアント。サーバーまたはプロセス内バックエンドに対するURLファサード——**6.2.1からworkspaceと同じバージョン**（以前は独自の2.x線。[docs/upgrading-6.2.0-to-6.2.1.md](docs/upgrading-6.2.0-to-6.2.1.md)参照） |
| [`kevy-client-async`](crates/kevy-client-async) | tokio / smol / async-std向けの`kevy-client`の非同期版——**6.2.1からworkspaceと同じバージョン**。`kevy-client`と同じ |
| [`kevy-cluster-rw`](crates/kevy-cluster-rw) | プライマリ書き込み・レプリカ読み取りのクライアントラッパー |
| [`kevy-cli`](crates/kevy-cli) | redis-cli互換のREPLと、`--kevy`の後に置く運用ツール：バックアップとリストア、移行ツールチェーン（import / export / verify / diff / inspect / digest）、SQLスキーマのコンパイル |
| [`kevy-config`](crates/kevy-config) | CLI/env/fileの優先順位を持つTOML設定スキーマ |
| [`kevy-resp-client`](crates/kevy-resp-client) | 低レベルRESP2クライアントプリミティブ |
| [`kevy-bytes`](crates/kevy-bytes) | インラインまたはヒープの小文字列最適化付きownedバイト文字列 |
| [`kevy-hash`](crates/kevy-hash) | 単一信頼ドメインのキースペース向け高速非暗号学的ハッシュ |
| [`kevy-map`](crates/kevy-map) | SIMDグループスキャン付きSwiss-tableハッシュマップ |
| [`kevy-resp`](crates/kevy-resp) | ゼロアロケーションRESP2 / 3パーサ |
| [`kevy-ring`](crates/kevy-ring) | 上限付きロックフリーSPSCキュー |
| [`kevy-madvise`](crates/kevy-madvise) | Linux `MADV_HUGEPAGE`ラッパー。他環境ではno-op |
| [`kevy-uring`](crates/kevy-uring) | 純粋Rustのio_uringバインディング。liburingにリンクしない |
| [`kevy-geo`](crates/kevy-geo) | 地理空間コマンドプリミティブ |
| [`kevy-wasm`](crates/kevy-wasm) | ブラウザビルド。手書きC ABI + `@goliapkg/kevy`ローダー |
| [`kevy-lua`](crates/kevy-lua) | Luaスクリプトブリッジ（[luna](https://github.com/goliajp/luna)ランタイムによる）|

公開しているその他のクレートは、サーバーと組み込みライブラリを構成する
部品です：`kevy-store`、`kevy-verbs`、`kevy-rt`、`kevy-persist`、
`kevy-sys`、`kevy-elect`、`kevy-replicate`、`kevy-scope`、
`kevy-lua-host`、`kevy-index`、`kevy-text`、`kevy-vector`、
`kevy-window`、`kevy-sql`、`kevy-mcp`（MCPサーバー）、`kevy-alloc`、
`kevy-compress`、`kevy-crypto`、`kevy-noise`、`kevy-num`、
`kevy-ranktree`、`kevy-scalar`、`kevy-seg`、`kevy-sparse`、`kevy-time`、
`kevy-vlog`、`kevy-tmpdir`、`kevy-bench`。ほとんどのプログラムは上の表の
クレートだけを使います。`kevy-ffi`、`kevy-jni`、`kevy-napi`（各言語
バインディングのネイティブ側）、`kevy-chaos`、`kevy-pubsub-bench`、
`kevy-testnet`は公開していません。

**AIエージェント・ツール向け**：[`llms.txt`](llms.txt)（マシン
ファーストの索引）· [verbリファレンス](docs/verb-reference.md)
（全286 verb。サーバー自身のメタデータから生成され、`COMMAND DOCS`が
返すのと同じ行です）。

## トピックガイド

| トピック | ドキュメント |
|---|---|
| RDSワークロードのマッピング（SQL → kevy）| [`docs/rds-workloads.md`](docs/rds-workloads.md) |
| 移行プレイブックとツールチェーン | [`docs/migration.md`](docs/migration.md) |
| 設定チューニング | [`docs/ja/tuning.md`](docs/ja/tuning.md) |
| 永続化（AOF + RDB）| [`docs/ja/persistence.md`](docs/ja/persistence.md) |
| Pub/Sub | [`docs/ja/pubsub.md`](docs/ja/pubsub.md) |
| レプリケーション | [`docs/ja/replication.md`](docs/ja/replication.md) |
| クラスタモード | [`docs/ja/cluster.md`](docs/ja/cluster.md) |
| Luaスクリプト | [`docs/lua.md`](docs/lua.md) |
| Unixドメインソケット | [`docs/ja/uds.md`](docs/ja/uds.md) |
| 非同期クライアント | [`docs/ja/async.md`](docs/ja/async.md) |
| ブラウザ / WASM | [`docs/ja/wasm.md`](docs/ja/wasm.md) |
| IoTとfeatureティア | [`docs/iot.md`](docs/iot.md) |
| accept-shardサイジング | [`docs/accept-shards.md`](docs/accept-shards.md) |
| エラー応答リファレンス | [`docs/error-replies.md`](docs/error-replies.md) |

## スコープ外

kevyはやらないことについて正直です。チャーターにより、以下は永続的に
スコープ外で、追加する計画はありません。

- **クライアント向けのAUTHとTLS。** kevyは信頼されたネットワークを前提とします。どちらかが
  必要なら、TLS終端のサイドカー（envoy、stunnel）と認証プロキシを前段に
  置いてください。手順は[`docs/deploy-behind-a-proxy.md`](docs/ja/deploy-behind-a-proxy.md)にあります。
  kevy自身の暗号化は任意で、設定しない限りオフです。Rustクライアント向けの暗号化クライアントポート（`kevys://`）と、
  ノード間のレプリケーションと選挙の暗号化リンクがあります。[`docs/encrypted-links.md`](docs/ja/encrypted-links.md)を参照してください。
- **マルチDCのアクティブ-アクティブおよびDC間レプリケーション。** 単一DCのみです。
- **マルチデータベース`SELECT`。** サーバーごとに一つのキースペースです。
- **ACL。** 信頼ドメインは一つです。
- **gossipディスカバリとオンラインリシャーディング。** クラスタトポロジは
  宣言的で、リシャーディングはオフラインです。

これらのいずれかが必要なら、Redis Cluster、Valkey、またはホスト型KV
サービスが適しています。

## ビルドとテスト

```sh
cargo build --workspace --release
cargo test  --workspace
```

stable Rust 1.97.0、Rust 2024 editionです。Linux（`x86_64`、`aarch64`）と
macOSでビルドできます。`kevy-embedded`とその依存クロージャは
`wasm32-unknown-unknown`および`wasm32-wasip1`向けにもビルドできます。

## ロードマップと安定性

ワークスペースは7.xラインに乗っています。永続化フォーマット、RESP
ワイヤプロトコル、公開Rust API、CLIフラグ、環境変数、TOMLスキーマ、
エビクションセマンティクスは各メジャーラインを通じて追加のみです。
さらにアップグレード方向では、オンディスクフォーマットはメジャーを
またいで引き継がれます。各メジャーは一つ前のメジャーのスナップショット
とAOFをそのまま開けます（7.0は6.4のディレクトリをそのまま開けます。
[docs/UPGRADING.md](docs/UPGRADING.md)と各ホップのガイドを参照）。一つ
前のメジャーに戻すのは文書化された手順が必要で、そのまま使えることは
保証しません。追加機能は既存コードを壊すことなくマイナーリリースで
導入されます。

## ライセンス

MITまたはApache-2.0のいずれか、お好きな方でライセンスされています。

© 2026 GOLIA K.K.
