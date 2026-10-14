# 从 7.0 升级到 7.6

简单说：**走协议的客户端不用改代码，7.0 的数据目录原样打开。** 7.6 是 7.0.0 之后的下一个版本，中间没有发布 7.1 到 7.5，所以下面列的东西，对从 7.0 升上来的人都是新的。

换二进制之前，先看这几件事：

- 整数参数改成按 Redis 的规则读取。`01`、`+1` 和 `-0` 以前大多数命令都接受，现在会被拒绝（[§2](#2-整数参数按-redis-的规则读取)）。
- `SAVE` 现在等快照落盘后才回复；`BGSAVE` / `BGREWRITEAOF` 回复 Redis 的文本，不再是 `+OK`（[§3](#3-变了的回复)）。
- 用过 array 类型、`XNACK` 或新增的哈希和字符串命令的话，退回 7.0 要多做一步（§15）。
- `PREFIX.DIGEST` 的结果和之前每个版本都不一样，所以迁移时做核对，两边都要用 7.6 来算（§5）。

7.6 新增了 78 条命令（§1），其中有 Redis 8.8 的 array 类型；分层存储会把冷的列表、集合、有序集合、流和 array 下沉到磁盘，读冷值也不再占用 shard 线程（§6）；还修了一批会丢数据或改数据的缺陷，有的从 1.x 就存在（§14）。

```toml
kevy-embedded = "7.6.0"
```

## 一句话对照表：要做什么

| 如果你…… | 会变什么 | § |
|---|---|---|
| 发送带前导 `+`、前导零或 `-0` 的整数参数 | 以 `ERR value is not an integer or out of range` 拒绝 | 2 |
| 匹配回复或错误的文本 | 有几条改成了 Redis 的文本 | 3 |
| 依赖 `SAVE` 在写盘之前返回，或者依赖 `BGSAVE` 回复 `+OK` | `SAVE` 等磁盘写完；`BGSAVE` 回复 `Background saving started` | 3 |
| 对流用 keyspace 通知 | 事件改成和 Redis 一致 | 4 |
| 跨版本比较 `PREFIX.DIGEST` 的值 | 7.6 的值和之前每个版本都不一样 | 5 |
| 跑分层存储的服务器 | 不超过 256 KiB 的集合类型也会下沉到磁盘；读冷值不占用 shard 线程 | 6 |
| 检索中文、日文或韩文 | 查一个字能找到所有含这个字的文档；全角半角、分解形式能互相匹配；`TYPO` 对这些词精确匹配 | 7 |
| 读 `IDX.VERIFY` 的 `coerce_failures` | 现在数的是调用那一刻解析失败的行 | 7 |
| 跑 Lua 脚本 | 脚本在 Redis 8.10 的环境里运行，读取或新建未定义的全局变量会被拒绝；指令预算按单个脚本算；luna-core 4.0.2 修了一个 JIT 崩溃 | 8 |
| 设了 `KEVY_AOF`、`KEVY_PACKED_ROWS` 或 `[lua] allow_dialects` | 不认识的值现在会让服务器在启动时停下 | 9 |
| 用 SQL 函数（`kevy-cli --kevy sql`）| `\|\|` 的优先级和 PostgreSQL 一样；溢出报错 | 10 |
| 在脚本里调用 kevy-cli | 有几个退出码和提示信息变了 | 11 |
| 跑 kevy-mcp | 管理命令要加 `--allow-writes` | 12 |
| 把 kevy 的 crate 当 Rust 库用 | 只有新增，一处标为弃用，一处经批准的例外 | 13 |
| 可能退回 7.0 或 6.4 | 看目录里可能有什么 | 15 |

## 哪些东西原样沿用

- 协议、7.0 已有的每一条命令，以及它们的回复，§2 和 §3 列出的除外。
- 数据目录：7.6 直接打开 7.0（以及 6.x）的目录，不需要转换。
- Rust API：对 7.0 能编译的代码都还能编译，只有对 `kevy_verbs::Effect` 做穷尽匹配的代码例外（§13）。

## 1. 新增的命令

新增 78 条命令，kevy 的命令总数到了 287 条。每条命令的语法、开销以及和 Redis 的对比，都在 [verb-reference.md](../verb-reference.md)（英文）里。

| 类别 | 命令 |
|---|---|
| 字符串 | `BITFIELD` `BITFIELD_RO` `DELEX` `DIGEST` `INCREX` `LCS` `MSETEX` `MSETNX` `SUBSTR` |
| 键 | `EXPIRETIME` `PEXPIRETIME` `SORT` `SORT_RO` |
| 哈希 | `HEXPIREAT` `HEXPIRETIME` `HGETDEL` `HGETEX` `HPEXPIRETIME` `HSETEX` `HSTRLEN` |
| 列表 | `BLMOVE` `BLMOVEM` `BLMPOP` `LMOVEM` `LMPOP` `LPUSHX` `RPUSHX` |
| 集合 | `SDIFFCARD` `SINTERCARD` `SMISMEMBER` `SMOVE` `SUNIONCARD` |
| 有序集合 | `BZMPOP` `BZPOPMAX` `ZDIFF` `ZINTER` `ZLEXCOUNT` `ZMPOP` `ZMSCORE` `ZPOPMAX` `ZRANDMEMBER` `ZRANGEBYLEX` `ZRANGESTORE` `ZREMRANGEBYLEX` `ZREVRANGEBYLEX` `ZREVRANK` `ZUNION` |
| 流 | `XACKDEL` `XDELEX` `XNACK` |
| Geo | `GEORADIUS_RO` `GEORADIUSBYMEMBER_RO` |
| HyperLogLog | `PFADD` `PFCOUNT` `PFMERGE` |
| Array | `ARSET` `ARGET` `ARMSET` `ARMGET` `ARGETRANGE` `ARSCAN` `ARDEL` `ARDELRANGE` `ARLEN` `ARCOUNT` `ARINSERT` `ARNEXT` `ARSEEK` `ARRING` `ARLASTITEMS` `AROP` `ARGREP` `ARINFO`，见 [arrays.md](arrays.md) |
| 脚本 | `EVAL_RO` `EVALSHA_RO` |
| 视图 | `VIEW.COUNT` |
| 其他 | `PUBSUB` `RESET` |

跨 shard 的 `MSETEX`，以及两个键在不同 shard 上的 `LMOVEM` / `BLMOVEM`，都不是原子的；几个键必须一起变的话，用 `{hashtag}` 把它们放进同一个 shard。

## 2. 整数参数按 Redis 的规则读取

现在每个整数参数都按 Redis 的规则解析：可以有一个 `-`，后面是数字，不许有前导零，不许有 `+`，`-0` 也拒绝。7.0 下大多数命令（`EXPIRE`、`LRANGE`、`INCRBY`、`SET … EX`、`ZRANGE`、`LPOS` 等）都接受 `01`、`+1` 和 `-0`。现在它们和 Redis 一样回复 `ERR value is not an integer or out of range`。

## 3. 变了的回复

**持久化命令。** 7.0 下，`SAVE` 在快照冻结后、还没写到磁盘时就回复 `+OK`；`BGSAVE` 和 `BGREWRITEAOF` 总是回复 `+OK`，即使已经有保存或重写在跑、这次什么都没启动。7.6 的回复和 Redis 8.10.2 一样：

| 命令 | 什么时候 | 7.6 的回复 |
|---|---|---|
| `SAVE` | 任何时候 | 每个 shard 的快照都落盘后回复 `+OK` |
| `BGSAVE` | 空闲 | `+Background saving started` |
| `BGSAVE` | 正在做快照 | `-ERR Background save already in progress` |
| `BGSAVE` | 正在重写 AOF | `-ERR Another child process is active (AOF?): can't BGSAVE right now. Use BGSAVE SCHEDULE in order to schedule a BGSAVE whenever possible.` |
| `BGSAVE SCHEDULE` | 正在重写 AOF | `+Background saving scheduled`（重写结束后开始做快照）|
| `BGREWRITEAOF` | 空闲 | `+Background append only file rewriting started` |
| `BGREWRITEAOF` | 正在做快照 | `+Background append only file rewriting scheduled` |
| `BGREWRITEAOF` | 正在重写 | `-ERR Background append only file rewriting already in progress` |

在每个 shard 上都要执行的命令（`FLUSHALL`、跨 shard 的 `MSET`、`SAVE` 等），现在返回第一个报错的 shard 给出的错误；7.0 不管怎样都返回 `+OK`。

**磁盘拒绝写 AOF 时。** AOF 写不进去或 sync 不了的时候（磁盘满、文件大小上限、重新挂载成只读、I/O 错误），写入和 `PING` 回复 `-MISCONF Errors writing to the AOF file: <reason>`，读取照常，和 Redis 一样；`INFO persistence` 报 `aof_last_write_status:err`。文件没收下的字节按原来的顺序留在队列里，等文件能写了再写进去；`BGREWRITEAOF` 照样能做完，所以把日志换到一个新文件上，写入就能恢复。7.0 下写入照样回复 `+OK`，数据只在内存里。和 Redis 不同的是，`appendfsync always` 遇到 fsync 失败不会让进程退出：回复等 fsync 完成，新的写入收到 `-MISCONF`，读取照常。

**事务。** 在 `MULTI` 里，命令入队时就检查角色和磁盘状态，和 Redis 一样：只读副本上的写入、AOF 被拒期间的写入（以及 `PING`）、因为失去 quorum 或正在迁移而被挡住的写入、超过 `maxmemory` 还会让数据变大的写入，都直接回复各自的错误，不再回复 `+QUEUED`，之后的 `EXEC` 回复 `-EXECABORT`。命令在连接自己的 shard 上执行时，入队时就检查 `maxmemory`；键在别的 shard 上时，仍然在 `EXEC` 时检查，错误出现在回复里这条命令对应的位置。带 `WATCH` 的 `EXEC` 现在能执行不带 `WATCH` 时能执行的所有命令；7.0 下 `PUBLISH`、`COPY`、`RENAME`、`LMOVE`、`SMOVE`、`MSETNX`、`PUBSUB` 等在带 `WATCH` 的事务里会回复错误或 nil。另外，排在跨 shard、分几步完成的命令（`COPY`、`RENAME` 等）后面的命令，现在能看到前一条的结果。

**错误文本改成了 Redis 的文本。** 涉及的有：`SETEX` 收到非整数、`SPOP` 的数量、`LPOS` 的 `COUNT` 和 `MAXLEN`、`ZINTERCARD` 的 numkeys、`EVAL` 收到负的 numkeys、`SLOWLOG` 的各个子命令、`ZADD`、`GEOADD` 和 `GEODIST`（措辞和检查顺序都和 Redis 一致）、`WEIGHTS` 里的 `NaN`（现在会被拒绝）、`HELLO` 的协议和选项错误，以及 `SELECT` 选 0 以外的数据库（`ERR DB index is out of range`）。

**连接信息。** `HELLO … SETNAME` 会设置连接名，`HELLO` 的回复给出连接真实的 id、模式和角色。`SLOWLOG GET` 的条目带上了客户端的地址和名字。客户端名只能包含 `!` 到 `~` 之间的字符，和 Redis 一样；7.0 只拒绝空白和控制字节，所以会接受 `~` 以上的字节。

**集群端口。** 在 shard 的集群端口上，`DEL`、`UNLINK`、`EXISTS` 和 `TOUCH` 的键落在不同 slot 时回复 `-CROSSSLOT`，和 Redis Cluster 一样。主端口仍然跨 shard 执行它们。

**副本。** 副本在加载快照时，或者落后超过 `replica_max_staleness_ms` 时，只执行 Redis 标记为在这种状态下可以执行的命令；加载期间 `PING` 现在回复 `-LOADING`。

**`maxclients`** 现在按所有 shard 的客户端连接合计。7.0 下每个 shard 各有一份配额，所以进程总数还没到上限时，某个忙的 shard 就会拒绝连接，而且被拒的连接直接关闭，不给任何提示；现在超过上限的连接在关闭前会收到 `-ERR max number of clients reached`。

**允许重复的随机抽取。** `SRANDMEMBER`、`HRANDFIELD` 和 `ZRANDMEMBER` 的数量小于 -1048576 时，回复 `ERR count is out of range, at most 1048576 picks with repeats`。Redis 没有这个上限，会把整个回复生成出来。

**流。** `XINFO STREAM … FULL` 多了 `nacked-count`。所有待处理条目都没有所属消费者时（`XNACK` 之后），`XPENDING` 的摘要形式回复空数组。

**inline 命令**（直接打成一行、不是 RESP 数组的命令）改成按 Redis 的方式读取：解析引号和转义，一行可以只以 LF 结尾，没有结束符又超过 64 KiB 的行会被拒绝。7.0 下引号只是普通字符。声明的大小超过 4 GiB 的命令会被拒绝。

**`CONFIG GET`** 列出 `logfile`、`auto-aof-rewrite-bytes` 和 `auto-aof-rewrite-interval-secs`，这几项 7.0 能设置但读不出来。**`MEMORY MALLOC-STATS`** 报告 kevy-alloc 的统计（也就是 `INFO allocator` 里的那些字段），不再是一句关于系统分配器的话。

### 协议上的变化

- **RESP3 连接在没有值的地方收到 RESP3 的空值 `_`**：`GET` 一个不存在的键、`HMGET` 或 `MGET` 里不存在的字段、被中止的 `EXEC`。7.0 在 RESP3 连接上也发 RESP2 的 `$-1` / `*-1`。
- **double 按 Redis 的格式打印。** 每个分数、`GEOPOS` 和 `WITHCOORD` 的坐标，位数和写法（`1.2345e-4`、`1e+20`、`13.361389338970184`）都和 Redis 一致；7.0 打印的是普通小数（`1e-300` 写成 302 个字节，坐标固定 17 位小数）。在 RESP3 下，`GEOSEARCH` 和 `GEORADIUS` 系列命令把坐标作为 double 发送。
- **字符串最长 512 MiB，和 Redis 一样。** `SETRANGE` 超过这个长度时回复 `ERR string exceeds maximum allowed size (proto-max-bulk-len)`，2^32 及以上的位偏移回复 `ERR bit offset is not an integer or out of range`。7.0 会按偏移量要求的大小分配内存，分配失败时进程退出。

## 4. Keyspace 通知

有多个 shard 的服务器上，键所在的 shard 和订阅者不同时，这个键触发的事件现在能送达了；以前一直送不到（从 1.23.0 起）。字符串、键、弹出、移动和字段 TTL 相关的命令，按 Redis 的顺序发布 Redis 的事件：`SETEX`、`PSETEX` 和带过期时间的 `SET` 先发布 `set`，再发布 `expire`；`GETDEL` 和 `UNLINK` 发布 `del`；`INCR`、`DECR` 和 `DECRBY` 发布 `incrby`；过期时间已经过去时发布 `del`；因为 `NX` / `XX`、语法错误或 maxmemory 被拒绝的写入不发布任何事件。

流命令发布的事件和 Redis 一样：

- `XGROUP` 发布 `xgroup-<subcommand>`（`xgroup-create`、`xgroup-destroy` 等），什么都没改时不发布。
- `XREADGROUP`、`XCLAIM` 和 `XAUTOCLAIM` 只在新建了消费者时发布 `xgroup-createconsumer`。
- `XACK` 不发布任何事件；什么都没删掉的 `XDEL` 也不发布。
- 裁剪了流的 `XADD` 在 `xadd` 之后发布 `xtrim`。

array 类型有自己的类别 `a`，`A` 包含它。`CONFIG GET notify-keyspace-events` 按 Redis 的顺序给出这些字母，不再按设置时的顺序。命令把一个键清空时，`del` 事件现在排在最后一个提到这个键的事件之后；7.0 把它排在第一个之后（能看出来的情况是一次让所有字段都过期的 `HSETEX`）。

`notify-keyspace-events` 仍然拒绝 Redis 8 的 `m`（keymiss）、`o`（overwritten）和 `c`（type changed）类别，kevy 没有实现它们。

## 5. 持久化和摘要

- **重写过的 AOF 里，有序集合的分数读回来分毫不差。** 从 1.0.0 起，AOF 重写把非整数分数写成小数点后 17 位，所以像 `1e-20` 这样的分数重放后变成 `0`，很大的分数会写出几百位数字。7.6 写出能读回同一个 double 的最短数字。
- **裁剪了流的 `XADD` 按它实际做的裁剪记录**，所以重放和副本删掉的是同样的条目。
- **新的内部记录。** 表会记下每一行的写入时间（§7）；AOF 和复制流用 `XINTERNAL.CLOCK` 和 `XINTERNAL.STAMPS` 两种记录携带这些时间，快照则把它们放在键空间后面的一段尾部数据里。7.0 和 6.4 读 7.6 的文件时，这三样都会跳过（§15）。
- **修复后的重放保持事务完整。** 设了 `replay_resync = true` 时，跳过损坏部分的重放会把后面的事务标记当成命令交给引擎，事务就不再是要么全做、要么全不做（从 4.0.0 起）。现在事务要么完整保留，要么整个丢掉；`ReplayReport::commands` 只计实际应用的命令，新增的 `ReplayReport::txn_discarded` 记丢掉了多少个事务。
- **`PREFIX.DIGEST` 和嵌入式的 `prefix_digest` 变了。** 它们原来把字节串首尾相接地合进摘要，所以切分方式不同的数据（字段 `ab` 值 `c`，和字段 `a` 值 `bc`）会得到同样的摘要（从 3.0.0 起）。现在每个字节串前面都带上它的长度，流的条目和消费组也算进摘要。所以每个值都和之前所有版本不同：迁移期间要比较两台服务器（`kevy-cli --kevy digest` / `diff`）时，两边都用 7.6 来算。

## 6. 分层存储

- **写入积压缓冲最多占预算的八分之一。**开了分层的主节点、副本，以及开了 `[feed]` 的服务端，每个分片的写入积压缓冲合计不超过预算的八分之一，不论 `replication_buffer_size` 和 `feed_buffer_size` 设成多少。7.0 下积压缓冲可能长过较小的预算，把所有值都赶到磁盘，之后会增长内存的写入一直被拒。落后超过较小积压缓冲的副本改用快照追上。
- **集合类型也会下沉到磁盘。** 7.0 下只有字符串和哈希会下沉。7.6 还会下沉 `MEMORY USAGE` 不超过 256 KiB 的列表、集合、有序集合、流和 array，这样一次冷读的耗时有上限。更大的集合留在内存里。
- **读冷值不占用 shard 线程。** 在 io_uring 上，需要冷值的命令提交读请求后把连接挂起；这期间 shard 继续服务其他连接，数据到了再执行这条命令。在 epoll 上，机器的核数多于服务器的 shard 数时，同样的事由一个读盘线程来做，否则仍在 shard 线程上读。嵌入式存储读盘时不持有 shard 的锁。`INFO` 的 `staged_reads_total` 记录这类读取的次数。
- **读不出来的冷索引桶会让查询失败。** 7.0 下，对损坏的冷桶做 `MATCH` 或标量 `RANGE`，返回的那一页会悄悄缺掉这个桶的行。7.6 回复 `ERR a cold bucket of this index cannot be read (…); rebuild the index`。
- **读不回来的冷值报错，不再让进程崩溃。** 7.0 下，下沉文件损坏或缺失会让读取 panic，把整个 shard 带下去。7.6 回复 `ERR the value could not be read back from the cold tier`，键保留不动（仍然可以删除），并在 `INFO` 的 `cold_read_errors_total` 里计数；value log 压缩失败计在 `compact_errors_total` 里。重写、快照或 reshard 遇到这种值时会失败，不会写出一个缺了它的文件。没法返回这个错误的 Rust 方法保持签名不变，在文档里写明会 panic；每个都有对应的 `try_` 版本。
- **压缩级别写出一种新的字面量块。** 字面量达到 256 个起，`kevy-compress` 的高压缩级别把字面量编码成四条交错的流，解码快约 40–70%。kevy 自身不受影响：value log 每次启动都会重建。如果你单独使用 `kevy-compress`，它从 7.6 起写出的帧，更早版本的这个 crate 读不了；7.6 能读之前所有版本的帧。

## 7. 表和索引

- **全文检索按搜索引擎的方式处理中文、日文和韩文。** 文本索引在启动时从数据重建，升级后不需要任何操作就会生效；这几种语言的查询会查到更多结果：
  - 查一个字能找到所有含这个字的文档。7.0 下 `MATCH 京` 只能找到 京 单独出现的文档，找不到 東京都。不加引号、两个字以上的查询，排序和匹配和以前一样；带引号的短语打分时还会算上每段的最后一个字。
  - 全角字母数字能匹配 ASCII，半角片假名能匹配全角，分解形式的假名、韩文和带重音的拉丁字母能匹配合成形式，兼容汉字和康熙部首能匹配统一汉字，异体字选择符被忽略。
  - 基本区和扩展 A 以外的汉字（𠮷、々）、假名扩展区、韩文字母（Jamo）和注音会切成二字词；7.0 下这样的一串字是一个词，只能整串查到。
  - `TYPO` 不再作用于这些词；以这些字结尾的 `*` 词干按原样匹配（`東京都*` 就是短语 東京都），以前什么都匹配不到。

  规则见 [text-search.md](text-search.md#分词无词典)。7.0 副本跟随 7.6 主节点（或者反过来）期间，两边各自建索引，所以在两边都升到 7.6 之前，这类查询的结果可能不一样。
- **行的写入时间。** 已声明的表里，每一行现在都记着最后一次写入是在哪一秒。`TABLE.VERIFY name SINCE <unix-ms>` 会多给一行新鲜度信息：有多少行在那一刻之后没写过，有多少行没有写入时间（在表声明之前写入，或者在 7.0 下写入），以及最早的一次写入；嵌入式存储有 `Store::table_freshness`。写入时间怎样进入 AOF，见 §5。
- **`IDX.VERIFY` 的 `coerce_failures` 现在数的是当下解析失败的行。** 7.0 下它是索引建好以来被排除的写入次数，只增不减。`IDX.LIST` 仍然报告那个累计数。
- **`f64` 索引把 `-0` 存成 `0`**，所以一行从 `-0` 改成 `0` 之后不会再留下过时的条目。
- **全局索引拒绝类型不对的切分点**，例如给 `i64` 索引 `SPLIT 1.5`。Rust API 把它报告为 `CatalogError::SplitNotOfType`。
- 索引引擎里修掉的缺陷见 §14。

- **`VIEW.QUERY … FILTER field RANGE min max | FILTER field EQ value`** 只保留在视图 `ORDER BY` 索引里的条目满足所有条件的成员。`field` 必须是那个索引的 `VALUES` 字段；不读任何行，视图定义仍然没有谓词。`VIEW.COUNT name [FILTER …]` 返回精确的数量。嵌入式的 `Store::view_count` 数到 100,000 不再停下。

## 8. Lua

- **luna-core 4.0.2。** trace JIT 可能把 upvalue 里的原生函数，或者带 `__call` 的表，当成 Lua 闭包来执行，导致进程崩溃。7.0 带的是有这个缺陷的 4.0.1。
- **指令预算按单个脚本算。** 从 1.27.0 起，预算在建 VM 时设一次，这个 VM 跑过的所有脚本合在一起计数：总共跑过约 2 亿条指令后，普通脚本会被报告为超时，再往后就没有任何脚本受限制了。现在每个脚本开始时都拿到完整的 `time_limit_ms` 预算。
- **`pcall` 和 `xpcall` 吞不掉已经用完的预算**：在它们里面用完预算的脚本仍然会被停下。
- **脚本在 Redis 8.10 的环境里运行。** 错误以 `script: <sha>, on @user_script:<line>.` 结尾；`redis.call` 会检查命令、参数个数和参数类型；`#!lua` 行和它的标志（`no-writes`、`allow-oom` 等）的行为和 Redis 一样；读取未定义的全局变量或者创建全局变量都会被拒绝，所以脚本没法给下一个脚本留下状态；`print`、`getfenv`、`setfenv` 和 `newproxy` 去掉了，`bit`、`struct`、`coroutine`、`os.clock` 和 `redis.setresp` 可以用。只读副本可以执行 `EVAL` 和 `EVALSHA`，只拒绝其中的写入。脚本缓存保留最近用过的 500 个 `EVAL` 脚本；`INFO` 报告 `number_of_cached_scripts` 和 `evicted_scripts`。
- **`cjson.encode` 保留字符串原来的字节**：它以前会把非 ASCII 字符串变成别的字节（`"é"` 变成 `"Ã©"`）。
- **已知的缺口：** 在 Lua 5.4 和 5.5 方言里，`__close` 或 `__gc` 处理函数在预算用完之后仍然可能运行，而且这时不受限制。luna-core 5.0.0 会修复这个问题，它发布后 kevy 会跟进升级。

## 9. 配置

- **`KEVY_AOF` 和 `KEVY_PACKED_ROWS` 只接受开或关的值**：`1`、`true`、`yes`、`on` 和 `0`、`false`、`no`、`off`。其他值会让服务器在启动时停下。7.0 下不认识的 `KEVY_AOF` 当作开，不认识的 `KEVY_PACKED_ROWS` 当作关。
- **`[lua] allow_dialects` 在启动时拒绝不认识的名字。** 7.0 下不认识的名字会被丢掉，所以一个只有不认识的名字的列表会放开所有方言。
- **`CONFIG REWRITE` 保留 `packed_rows = false`。** 从 5.4.0 起，重写后的文件里会漏掉这一项，下次启动时打包行又打开了。
- **`CONFIG REWRITE` 会转义它写出的字符串里的控制字符**（从 1.3.0 起，带换行的路径会让文件读不了）；配置读取也接受 TOML 的 `\b`、`\f`、`\uXXXX` 和 `\UXXXXXXXX` 转义，这些 7.0 会拒绝。

## 10. SQL 函数

SQL 层（`kevy-cli --kevy sql …`，以及 `kevy-sql` / `kevy-scalar` 两个 crate）对照 PostgreSQL 18.6 和 MySQL 9.7 核查过，现在的结果和它们一致（下面这些情况从 5.0.0 起都是错的）：

- `||` 的优先级比 `+` 和 `-` 低，和 PostgreSQL 一样：`SELECT 1 || 2 + 3` 的结果是 `'15'`。
- `regexp_replace` 和 `regexp_split_to_array` 保留空匹配两边的每个字符。
- 整数、日期、时间戳和时间间隔的运算溢出时报错；7.0 会回绕（debug 构建会 panic）。最小的 `bigint` 除以 `-1` 报错。时间间隔字面量里的数字超出所在字段的范围时报错。
- `NaN` 排在所有其他数字之后，只等于它自己；7.0 把它当成和任何值都相等。
- 日期后面跟带符号的时刻（`'2024-01-01 -5:00:00'`）会被拒绝。PostgreSQL 把它读成时区偏移，这个解析器不支持；7.0 把它读成负的小时数，结果是 `2023-12-31 19:00:00`。
- `repeat`、`lpad` 和 `rpad` 拒绝超过长度上限的结果。
- `from_unixtime` 对负数和 3001-01-18 之后的秒数返回 `NULL`；`unix_timestamp` 对 1970 年之前的时间返回 `0`。

## 11. kevy-cli

脚本可能会注意到的变化：

- `--cluster fix` 在关不掉某个打开的 slot 时退出码为 1（7.0 是 0）。
- `--cluster reshard` 的目标出现在 `--cluster-from` 里时，会停止 reshard，和 redis-cli 一样；7.0 跳过目标继续执行。交互模式下，不认识的源 id 会提示出来并重新询问。
- `--kevy import-csv` 的行数只算写入没有出错的行，并在 stderr 上说明有多少行只有键。`--kevy export-csv` 在 stderr 上说明前缀下有多少个键不是哈希（7.0 给每个这样的键写一个空行）。
- `--kevy run --atomic` 在事务中途停下时会发送 `DISCARD`；`EXEC` 回复里有错误时退出码为 3。
- `--kevy wait-ready --table t` 在表还没有索引时会一直等（7.0 立即回答 `ready`）。
- `--test_hint_file` 在失败的提示超过 255 条时退出码为 255（7.0 会回绕成数量对 256 取模）。
- `--ldb` 会话结束后，恢复它之前的输出模式，所以在管道上或带 `--raw` 时，`EVAL` 的回复按原始形式打印。redis-cli 会换成终端形式；在终端上两者一致。
- `--kevy delete-prefix` 和 `copy-prefix` 按字面匹配前缀，所以前缀里的 `*`、`?` 或 `[` 不会再波及其他键。
- 行编辑器按完整的 UTF-8 字符移动、删除和交换，按终端列宽定位光标。
- `--help` 列出了特殊模式、集群管理和 `--embed`。
- 库函数 `kevy_cli::format_reply` 的输出和 redis-cli 在终端上一样（序号对齐，集合用 `~`，map 用 `#`，不可打印的字节写成 `\xHH`，布尔值写成 `(true)` / `(false)`），这会改变 `--embed` 和 `--kevy sql` 的输出。

## 12. kevy-mcp

- 改变连接自身状态的命令（`QUIT`、`MULTI`、`SELECT`、`HELLO` 之类）在任何模式下都会被拒绝，因为所有请求共用一个连接。
- 管理命令（`CLIENT`、`DEBUG`、`SCRIPT FLUSH` 之类）算作写入，要加 `--allow-writes`；7.0 通过只读工具就能执行它们。
- 嵌套超过 128 层，或者含有非有限数字的请求，按无效 JSON 拒绝。

## 13. Rust API

7.0 之后所有公开改动都是新增，只有一处例外，已经在这个版本里得到批准：`kevy_verbs::Effect` 多了一个变体。对 `Effect` 做穷尽匹配的 crate 要给它加一个分支；其他代码都不用改。

- **kevy-verbs**：`Effect::Records(Vec<Vec<Vec<u8>>>)`，表示一条命令写出的多条日志记录（HSETEX、MSETEX、XACKDEL）。
- **kevy-rt**：`Commands` 多了几个方法，都有默认实现，所以已有的实现不改就能编译：`on_aof_fault`、`queue_refusal`、`plain_set`、`hello_reply_for`、`write_denied_for`。新增自由函数 `client_name_ok`。
- **kevy-store**：`StoreError::ColdUnreadable`；`TierStats` 的字段 `cold_read_errors_total` 和 `compact_errors_total`；`Store` 上的 `try_rename`、`try_rename_nx`、`try_take_with_deadline`、`try_clone_with_deadline`、`try_take_with_ttl`、`try_clone_with_ttl` 和 `try_materialize_cold`，以及 `SnapshotView` 上的 `try_materialize_cold`。不带 `try_` 的方法保持签名不变，冷值读不回来时 panic，文档里已经写明。`VlogFile` 和 `VlogRef` 从 crate 根重新导出。
- **kevy-persist**：`ReplayReport::txn_discarded`；`Aof::cut_queued_tail`、`Aof::close_fsync_window`、`Aof::unsynced`。`try_dump_store_to_buf` 遇到读不回来的值也会拒绝。
- **kevy-embedded**：`Snapshot::try_each_prefix`；`ReconcileReport` 的字段 `unreadable_count` 和 `unreadable`；`KevyTierInfo` 的字段 `cold_read_errors_total` 和 `compact_errors_total`；`view_query_filtered`、`view_count_filtered`、`zpopmax`、`bzpopmax`。行为变化：`zinterstore` 和 `zunionstore` 拒绝权重个数和键数不一致的 `WEIGHTS` 列表（`InvalidInput`）；`appendfsync always` 下，`Pipeline::commit` 在最后对每个写过的 shard 各 fsync 一次；`view_count` 数到 100,000 以上也不停。
- **kevy-client**：`bzpopmax`；`zinterstore_with` 和 `zunionstore_with` 在两种后端上都拒绝不匹配的 `WEIGHTS` 列表。**kevy-client-async**：`ping` 收到意外的回复时报 `io::ErrorKind::Other`，并写明回复的类型，和它的错误表一致；原来是 `InvalidData`。
- **kevy-index**：`CatalogError::SplitNotOfType`；`Scan::next_entry_where`、`Segment::passes`、`MaterializedSet::page_where` 和 `count_where`。
- **kevy-window**：`cold_page` 和 `cold_stats` 标为弃用，改用 `try_cold_page` 和 `try_cold_stats`。
- **kevy-store** 还新增了 array 类型（`ArrayData`、`ArrayValue`、`array_text` 和 array 的各个方法）、`RowFreshness` 和写入时间相关的方法、`StoreError::TooLarge` 和 `STRING_MAX_BYTES`，以及按绝对过期时刻处理的调用（`snapshot_each_at`、`SnapshotView::each_at`）。`deadline_unix_ms` 四舍五入到毫秒。
- **kevy-hash**：`hashtag`。**kevy-sys**：`os` 模块，以及默认开启的 `std` feature（`no_std` 用户写 `default-features = false`）。

## 14. 修掉的丢数据或改数据的缺陷

每一项都注明了最早出现这个缺陷的版本。

**阻塞的客户端**
- 没有满足任何等待方的写入，例如对不存在的键执行 `LPUSHX` 或 `ZADD XX`、被 `WRONGTYPE` 拒绝的 `LPUSH`，可能让阻塞在 `BLPOP`、`BZPOPMIN` 或 `XREAD` 上的客户端永远收不到回复；一次加入多个元素的写入只唤醒最早的那个等待方（从 1.4.0 起）。
- `LMOVE`、`RPOPLPUSH`、`BLMOVE`、集合和有序集合命令的 `*STORE` 形式、`SORT … STORE`、`GEORADIUS … STORE`、`RENAME` 和 `COPY` 的目标键，以及 `GEOADD`，都不会唤醒阻塞在这个键上的客户端；这些写入来自别的 shard 或脚本时也一样（从 2.1.0 起）。

**持久化**
- AOF 重写把非整数的有序集合分数写成小数点后 17 位，所以像 `1e-20` 这样的分数重放后变成 `0`（从 1.0.0 起）。
- 设了 `replay_resync = true` 时，越过损坏部分的重放不再保证事务要么全做、要么全不做（从 4.0.0 起）。
- `SAVE` 在快照落盘之前就回复；已有保存或重写在跑时，`SAVE` / `BGSAVE` / `BGREWRITEAOF` 什么都不做，却回复 `+OK`（从 1.16.0 起）。
- `CONFIG REWRITE` 丢掉了 `packed_rows = false`（从 5.4.0 起）。
- 磁盘拒绝写 AOF 时没有任何报告：写入照样回复 `+OK`，数据只在内存里，`appendfsync everysec` 悄悄变成了从不 fsync（从 1.0.0 起）；写到一半失败的写入会整个重试，前半部分写了两次，重放到那里就停下，`BGREWRITEAOF` 和关闭都会永远等它（从 5.1.0 起，epoll 和 kqueue reactor）。
- 在 io_uring 上，有多个 AOF 写入同时在途时，一次只写了一部分的写入，剩下的部分可能落在后面的写入之后（从 5.0.0 起）。
- 在 io_uring 上，值在 4 KiB 及以上的普通 `SET` 直接写进存储：`maxmemory`、只读副本、`MULTI`、索引、视图、表和分层存储都看不到它，它的 `+OK` 还可能抢在同一连接上更早的回复前面（从 1.29.0 起）。

**复制和选举**
- 有多个 shard 的单源副本把键放在了该键的客户端命令到不了的 shard 上，所以 `GET` 什么都找不到（从 3.8.0 起）。
- 不在 peer 列表里的节点可以用自己的心跳凑出 quorum，它的投票也会被计入（从 1.19.0 起）；全系统的选举退避每次重试都抽到同样的延迟，所以两个候选者可能一直同步重试（从 3.18.0 起）。

**命令**
- `SPOP` 和 `SRANDMEMBER` 的数量远大于集合大小时，shard 会按这个数量分配内存，然后 panic（从 4.0.0 起）。
- `HDEL` 没有清掉被删字段的 TTL，所以之后用 `HINCRBY` 或 `HINCRBYFLOAT` 重新创建的同名字段会带上旧的 TTL，到期时被删掉（从 3.0.0 起）。
- `PREFIX.DIGEST` 对切分位置不同的数据给出同样的摘要（从 3.0.0 起；见 §5）。
- 有多个 shard 的服务器上，pipeline 可能乱序执行：写入后面跟着 `RENAME`、`COPY`、`MSETNX`、`SMOVE` 或多键的弹出、读取时，后面这条命令看不到这次写入；排在它们后面、读 `RENAME` / `COPY` / `LMOVE` / `SMOVE` / `*STORE` 目标键的读取，读到的是旧值；`WATCH` 之后的事务什么都没检查（从 1.4.0 起；`WATCH` 从 1.3.0 起）。现在排在阻塞命令后面的命令会等它完成，和 Redis 一样。
- 在 `WATCH` 下，`EXEC` 回复错误或 nil，而不是执行 `PUBLISH`、`COPY`、`RENAME`、`LMOVE`、`SMOVE`、`MSETNX` 等命令（从 1.3.0 起）。
- `COPY`、跨 shard 的 `RENAME`、AOF 重写后的重放和快照，约有一半的情况会把键的过期时间挪动 1 ms；大约 2554 年以后的过期时间会被截短。

**Lua**
- 指令预算跨脚本累计，所以一个长期存在的 VM 最终会把普通脚本报告为超时，之后就不再限制任何脚本（从 1.27.0 起）。
- 脚本写了一个没有作为参数传给它的键时，这个键上的 `WATCH` 不会失效，所以受它保护的事务照样提交，覆盖了脚本的写入。

**索引和视图**
- 游标低于 `RANGE` 的下界时，会返回下界以下的行；`-0` 和 `0` 被当成两个值，重写后留下过时的条目；索引前缀之外的纯数字键会挡住前缀之内的键；复合索引上反向的 `RANGE` 仍然返回行；`agg` 的求和一旦加入过无穷大，即使后来移除了，也会一直是 `NaN`，`top_groups` 把大整数当 double 比较；成员丢了排序值的视图不会要求重建；视图的附属文件损坏会让服务器在启动时 panic（每一项都从对应功能出现时就存在：`IDX.VERIFY` 从 3.0.0 起，`agg` 从 3.8.0 起）。

**嵌入式客户端（`kevy-client`）**
- 在嵌入式后端上，`scan` 把 `count` 当成总数，会漏掉键；`randomkey` 不随机；`mget` 遇到存着其他类型的键会失败（从 1.1.0 起）。
- 集群客户端（`kevy-client`、`kevy-client-async`）收到的 `CLUSTER SLOTS` 回复里有超过 16383 的 slot 或反向的范围时会 panic（从 1.18.0 起）。

**服务器进程**
- `maxclients` 按 shard 分别限制，被拒的连接直接关闭，不返回错误（从 1.37.0 起）。
- 在 io_uring 上，停止后又重启运行时的进程，旧的监听 socket 仍然在接受连接（从 1.0.1 起）。
- 使用 kevy-alloc 时，新线程可能接过一个已退出线程的分配器身份，把那个线程的内存当成自己的来释放，于是 `INFO memory` 和分层存储的内存保护读到错乱的数值，debug 构建直接 abort；实际看到的现象是主节点在 `FAILOVER` 期间 abort（从 5.0.0 起；服务器从 7.0.0 起默认使用 kevy-alloc）。
- 下沉文件损坏或缺失的冷值，一读就会让 shard abort（从 4.0.0 起，行段从 5.0.0 起；见 §6）。

## 15. 混用版本和退回

7.6 写出的每条数据记录都采用 7.0 和 6.4 已经能读的形式：较新的 `SET` 选项、`GETEX`、`INCREX`、`MSETEX`、`HSETEX`、`HGETEX`、`HGETDEL`、`DELEX`、`XDELEX`、`XACKDEL` 和 `LMOVEM`，在 AOF 和复制流里记成 `SET`、`PEXPIREAT`、`PERSIST`、`DEL`、`MSET`、`HSET`、`HDEL`、`HPEXPIREAT`、`XDEL`、`XACK` 和列表移动。什么都没改的写入不再记录。实测方法：用 7.0.0 和 6.4.0 的发布版二进制打开 7.6 写过的目录：

| 7.6 留下的是 | 7.0.0 | 6.4.0 |
|---|---|---|
| 一份 AOF | 每个键和值都在，只有 array（跳过）和被 `XNACK` 释放的条目例外，后者仍然挂在原来持有它的消费者名下待处理 | 同左 |
| `BGREWRITEAOF` 之后的 AOF | 同上，而且被 `XNACK` 释放的条目从待处理列表里消失 | 同上，而且流条目已被删除的待处理条目也消失 |
| 不含 array 的快照 | 能加载 | 能加载 |
| 含 array 的快照 | 拒绝启动（`unknown opcode 12`）| 丢掉整份快照，只用 AOF 里的内容启动 |

7.6 新增的内部记录（`XINTERNAL.CLOCK`、`XINTERNAL.STAMPS`、快照里的写入时间尾部数据），两个版本都会跳过，表只丢掉每一行的写入时间。

**退回 7.0 或 6.4：** 删掉或挪走 array 键，执行 `BGREWRITEAOF`，等到 `aof_rewrite_in_progress:0`，停掉服务器；如果有 array 曾经存进 `dump-*.rdb` 文件，把这些文件删掉；然后用旧版本在这个目录上启动。用 `XNACK` 释放过的条目会回到最后一个消费者名下待处理，重新认领一次即可。

**复制：** 副本的版本要和主节点相同或更新，先升级副本。7.0 或 6.4 主节点的 7.6 副本没问题。7.6 主节点的 7.0 或 6.4 副本能接收实时流，但主节点一旦有了 array，副本首次连接时收到的快照就会加载失败，副本上只剩一部分数据。

7.6 自己在重放遇到无法应用的记录时，现在会说出来：不认识的命令（更新的版本写的日志）或者它拒绝执行的命令，7.6 会计数并在 stderr 上写出命令名，不再报告为一次干净的重放。

## 获取

```toml
kevy-embedded = "7.6.0"
```
