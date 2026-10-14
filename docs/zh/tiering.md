# 透明分层存储（`[tiering]` / `with_tier_budget*`）

分层存储给 kevy 一个 **RAM 预算**：当键空间涨过预算，最冷的那些值会下沉到磁盘上一份按启动周期存在的 value log，并在被访问时换回内存。键和元数据始终留在 RAM 里——所以 **RAM 决定你能放多少个键，磁盘决定你能放多少数据**——而每条命令在冷键上保持精确不变的语义。没有第二套 API，没有“冷命名空间”，也没有需要处理的 cache-miss 错误：冷键就是一个普通的键，只是第一次物化它的值时要付一次定位磁盘读。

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

分层存储**默认关闭**。没有 `[tiering]` 段（也没有调用 `with_tier_budget*`）时，引擎的每条路径与未分层的构建逐字节相同——这是一条有门禁把守的主张，不是一句愿望。

## 它是什么——以及它不是什么

- **它是一个 RAM 预算。**越过预算 demote 水位线的值会移入 value log（`<data>/tier/`），在条目原有的 value 槽位里留下一个 stub——不占额外的堆。值的 RAM 被完整回收；键、它的 TTL、类型和 LRU 历史都留在内存里。
- **它不是持久化。**AOF 仍然是唯一的持久事实，而分层存储**从构造上就不增加任何新的崩溃安全面**：value log 是一块**按启动周期存在的下沉区**——store 打开时删除、重放期间重建——所以它从来不属于崩溃可能丢失的东西。你的崩溃保证就是 [persistence.md](persistence.md) 的保证；分层持久化测试套件还额外钉死了分层与持久化交汇的两条路径（在大部分数据已冷的 store 上做 rewrite / 快照，以及数据超过预算时的启动）。
- **它不是淘汰（eviction）。**被 demote 的键仍然存在——`EXISTS` 回答 1，`SCAN` 返回它，`TTL` 继续倒数，`GET` 照常回答。八种 `maxmemory` 删除式淘汰策略保持精确不变的语义；如果你同时设了 `maxmemory`，它仍然是 tier 预算之上那道硬性的删除式淘汰兜底。demote **不发出任何** keyspace 事件（它不是写入也不是淘汰——客户端把 `evicted` 理解为键被删除）；它计入独立的 `demotions_total` 计量，从不混进 `evicted_keys`。
- **索引地板不可下沉——挑预算之前先知道它。**索引、视图和保存的 `VALUES` 列常驻内存（它们正是让冷行查得便宜的东西）。对索引很重的 store，可触达的 RAM 节省被那块地板**之外**的部分所限：预算低于地板会把 demote 目标压到 0——tier 把能下沉的都下沉一遍之后就再也无事可做——在 `INFO` 里表现为 `tier_effective_target:0`，且新的索引声明会被按名拒绝。预算要从下面预算模型里的地板公式来定，不要从原始数据量来定。

## 启用它

服务端——任何一个配置面都行，同一个键名：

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

`CONFIG SET tiering-budget` 在下一个 shard tick 重新解析（沿用 `maxmemory` 的先例）。打开或关闭分层存储、移动下沉目录需要重启——value log 的生命周期以启动为界。

嵌入式——在 `tier` cargo feature 之后（默认集合里有；依赖 `persist`，因为下沉区需要数据目录）：

```rust
Config::default().with_tier_budget(bytes)      // absolute
Config::default().with_tier_budget_auto()      // 0.70 x detected bound
Config::default().with_tier_budget_percent(50) // percent of the bound
```

纯内存 store（`mem://`，或没有数据目录的 `Config`）以及 wasm 构建会在 open 时用一个具名错误**拒绝**分层配置——没有磁盘可以下沉，而一个被静默忽略的预算，等于一个披着启动成功外衣的错误答案。

`auto` = 检测到的内存上界 × 0.70：Linux 上取 `min(cgroup v2 memory.max, /proc/meminfo MemAvailable)`；macOS 上取 `hw.memsize`（`kevy-sys` 里手写绑定的 `sysctl`，全 workspace 唯一被允许的 OS 边界）。上界会**在 shard tick 上重新探测**，所以容器的内存限额被调整后会实时跟上。检测不到任何上界的主机会在启动时按名拒绝 `auto` / 百分比——请改用绝对预算。

## 预算模型

整个进程一份预算，均分给各个 shard。每个 shard 把 `used_memory` 压在一条统一的水位线下：

```
demote target = budget·19/20 − index_reserved_bytes − overhead − growth reserve
```

- **索引和视图是优先保留的固定层**——它们从不下沉（它们正是让冷行可以被便宜地找到的访问路径），所以它们的字节从预算顶上先扣掉。如果光是索引的下限就超过预算，`IDX.CREATE` / `TABLE.DECLARE` 会用具名错误**拒绝**，而不是收下一个预算装不下的索引。
- **冷键只算一次，从插入那一刻起就算。**键在键空间表里的槽位和键本身的字节，不管值是热是冷都在 `used_memory` 里；demote 拿走的是值的字节，键的字节留着。目标不再把 stub 扣第二遍。当固定下限超过 19/20 线时，有效目标饱和到 0——在 `INFO` 里可见，不被隐藏。
- **额外开销是量出来的，不是估的。**接收环、连接缓冲、分配器开销、比自报更大的索引：RSS 超过预算一半时，服务端每秒向分配器读一次实际在用的内存（kevy-alloc 自己的统计；用系统分配器的构建读 glibc 的 `mallinfo2` 或 macOS 的 zone 统计），`used_memory` 和索引下限都没覆盖的部分从目标里扣掉（`tier_overhead_bytes`）。
- **每个分片有一份不会下沉的工作内存。**value log 每个分片最多留 256 KiB 原始值，作为下一个文件训练压缩字典的样本；AOF 有自己的写缓冲。这两部分都是活跃内存，通过 `tier_overhead_bytes` 从目标里扣掉。预算如果盖不过所有分片的这部分内存，所有值都下沉以后 `tier_effective_target` 仍然是 0，会增长内存的写入一直被拒（`tier_refusing_writes:1`）。两个分片、开着 AOF 的服务端，样本攒满后实测这部分约 1 MB；预算要比它大得多。
- **写入积压缓冲最多占预算的八分之一。**主节点（副本也有一份，供提升为主节点时使用）和开了 `[feed]` 的服务端，会在每个分片的环形缓冲里保留每个已执行写入的副本，这部分不能下沉。开了分层的服务端，所有分片的环形缓冲合计不超过预算的八分之一，不论 `replication_buffer_size` 和 `feed_buffer_size` 设成多少，每个分片至少 64 KiB；封顶生效时启动日志会写明。落后超过这个范围的副本会改用快照追上。
- **键空间表的下一次扩容，落地之前先留出来。**表按倍数扩容；离扩容只剩最后八分之一时，先把它要增加的字节留出来，让 demote 先腾地方。直接映射的大表在搬进新表的同时把已经搬空的页还给内核，所以一次扩容只多占它新增的那部分，不会两张表同时整张驻留。
- 19/20 这个系数是滞回带：demote 在线上方开始、线下方停止，store 不会在线附近来回震荡。
- 下沉是**限额的**：每次 demote 调用最多 32 条记录，剩余在 shard tick 上续跑——单条 `SET` 永远不会引发一场无界的同步下沉风暴。

### 预算约束的是整个进程

预算约束的是**常驻内存**：RSS ≤ 预算 × 1.05，而不只是 store 自己的记账。两者之间隔着两样东西，由服务端一个独立线程处理（从不占用 shard）：

- **分配器留着的已释放内存。**被 demote 的值在原处留下空洞。服务端的分配器 kevy-alloc 在 shard tick 上把不含活数据的 4 KiB 页都还给操作系统，整理过程再把值从稀疏的 span 里复制出去，让这些页也腾空（[alloc.md](alloc.md)）。用系统分配器的构建（`--no-default-features`）里，内存块释放回 glibc 的空闲链表，在分配器被要求归还整页之前一直常驻：RSS 超出实际在用的部分超过预算的 1% 时，服务端收缩堆（`malloc_trim`）；最多每秒一次；如果上一次几乎没还回整页，就等五秒再试。
- **越线的在用内存。**如果进程实际在用的内存连续两次读数（相隔一秒）都超过预算 × 1.05——也就是 demote 已经没有可下沉的东西——每个 shard 都拒绝会让内存增长的写入，返回 `-OOM command not allowed when the process holds more memory than the tiering budget allows`，直到回落到线下。读、删除以及其他缩小内存的命令照常工作。

用系统分配器时，读分配器和收缩堆都要在遍历时逐个锁住分配器的 arena（碎片多的堆上是毫秒级），所以它们在独立线程上跑，而且只在 RSS 需要时才跑；`heap_walk_us_total` 和 `heap_trim_us_total` 记录了它们的开销。嵌入式 store 不跑这个线程：嵌入进程的 RSS 属于宿主程序。

实测（16 核 x86_64 Linux，系统分配器 glibc 2.41），D1 的行（五个字段，其中一个 900 字节）一千万行、3 GiB 预算、建索引之前：装载结束时的 RSS 从预算的 1.30 倍降到 0.99 倍，装载过程中的峰值从 1.30 倍降到 1.10 倍。剩下的是键空间表的最后一次翻倍：八个 shard 的表在一秒之内相继翻倍，3 GiB 预算上一下子多出 0.6 GB，靠 demote 一批行来腾地方，而这些行的内存块要等邻居也释放了，分配器才在随后几秒里陆续还回去。一千万个键时这张表占预算里的 1.2 GB。哈希负载门禁（`bench/tierrssgate.sh`，256 MiB 上 60 万行）在装载、冷读和覆盖写全程把 RSS 保持在预算的 1.00–1.05 倍，上一个版本会到 1.33 倍。

### 每个键的 RAM：热与冷

```
hot  key ≈ today's cost (entry + key + value)
cold key ≈ 96 B (entry overhead) + key heap bytes     # value fully reclaimed
```

冷键公式以 ±20 % 的容差对照实测 RSS 由门禁把守（`bench/memgate.sh`）。有两条值得据此做规划的推论，都来自这套容量模型：

- **约 64 B 的值永远不可能有利可图地分层**——stub 差不多和值一样大。低于 64 字节下沉门槛的值从不下沉。`data:RAM` 比随值大小线性增长；每条容量门禁都写明自己的值大小，原因正在于此。
- **已实测（2026-08-05）。** 比例曲线不再只是模型。同一预算、同一键长，只变值大小：

  | 值大小 | 实测 data:RAM |
  |---:|---:|
  | 256 B | **2.65×** |
  | 1 KiB | **10.43×** |
  | 4 KiB | **39.2×**（全尺度：2 GB 预算扛 80 GB 数据） |

  地板是每条目约 96 B，在测过的每个尺度上都是平的（键长 9 B 时；键长 48 B 时约 143 B），于是上限可以预测：**上限 data:RAM ≈ 值大小 /（96 B + key heap）**，对上面三行分别预测 2.67× / 10.7× / 42.7×。这条公式的交互版在 <https://kevy.golia.jp/zh/capacity/>。

**那 96 B 究竟是什么，决定了杠杆在哪里。** 它是**键空间条目**（`ENTRY_OVERHEAD`：内联的键单元加上那个 `Entry`），是**每一个**键无论有没有被分层都要付的——冷 stub 本身 24 B 内联、不占堆。分层能把值还回来，却永远还不回那个给值命名的键，所以**没有任何分层旋钮能移动这个数字**；能移动它的只有 store 的条目布局，而改动它意味着改动每一种工况下每一个键的代价。

  **256 B 时预算不是紧，而是根本守不住**：20 万条就越过 16 MB 预算，80 万条时用到 77 MB——因为降级一个 256 B 值省下的还不够它留下的 stub。窄记录要手算着定预算。
- **算例（按模型推算，不是实测）**：10 M 行 × 约 1 KiB（约 10 GB 数据）加 2 个二级索引和存储的 VALUES 列，装进 **4 GB** 预算：stub 下限 10 M × 约 108 B ≈ 1.1 GB，索引下限 10 M ×（键长约 12 字节时每个索引 94–105 字节 × 2 + 约 30 VALUES 字节）≈ 2.2–2.4 GB，合计 ≈ 3.3–3.5 GB ≤ 4 GB。值为 4 KiB 时，比例门禁是 ≥ 10× `data:RAM`（5 M × 4 KiB = 20 GB 对 2 GB 预算；stub 下限 ≈ 540 MB）。窄行由每键固定成本主导——在相信任何预算之前，先把 stub 下限和索引下限算一遍，这正是公式放在前面的原因。

## 冷键上的语义

每条命令都是透明的。stub 携带值的**类型标签**，所以整个元数据面**零磁盘读**作答：

- `SCAN` / `KEYS` / `RANDOMKEY` / `DBSIZE` 看得见冷键——键表只有一张，SCAN 的保证不变。`SCAN … TYPE t` 直接按标签过滤，不碰磁盘。
- `TYPE`、`EXISTS`、`TTL` / `EXPIRE` 族、`RENAME`、`DEL`、`PERSIST` 从不读值。对冷键的 `DEL` / 覆写会给 value log 记入 dead-bytes 并释放 stub——不发生读。
- **一次 `WRONGTYPE` 拒绝永远不用付磁盘读**：类型检查在任何 I/O 之前就从 stub 上解决（对冷 string 的 `LPUSH` 被拒绝的代价与热键相同）。
- `SET` 族的 `NX` / `XX` 从 stub 读存在性；`FLUSHALL` 清空键表并重置 value log。
- 冷 hash 的**字段级 TTL 留在 RAM 里**，并且能撑过一轮 demote / promote 往返；在冷期间过期的字段会在 promote 时被清除。
- `WATCH` 不会被 demote 或 promote 触发——层间移动不是写入。

这些不是叙事性的说法：**透明性测试套件**对一个分层 store 和一个未分层 store 重放同一操作序列，并断言语义命令的回复逐字节相同——按契约无序的回复（`HGETALL`、`KEYS`、`SCAN`、`RANDOMKEY`，它们的元素顺序就是 map 顺序）改为形状比较——（内存报告类命令做形状比较——它们理应不同），demote 时机由确定性强制注入，从不依赖时序。list、set、sorted set、stream、array 用同样的方法逐条命令检查：每条命令执行前把所有键压到磁盘，每条命令执行两次，所以第一次读（只读不装回）和第二次读（装回）都会比较，写命令记录下来的内容也一起比较。

### 换回（promotion）策略

- 冷值在**第二次物化访问时换回**。第一次冷读直接把字节从 log 里端出去、不装回内存（盖一个试用期标记）；第二次才装回。对一个归档键的一次偶然读取，不会搅动热层。
- **批量路径从不 promote**：hydration（`FIELDS`、`VIEW.HYDRATE`）、索引回填、`PREFIX.DIGEST`、scope 迁移、导出、快照 / AOF rewrite 序列化，都通过一条不 promote 的 peek 路径读冷值。在一张全冷的表上做 `IDX.CREATE` 回填，每行读一条记录、一条都不装回。
- 零拷贝共享通道（C ABI 上的 `kevy_get_shared`）每次调用读一次冷值、从不 promote——共享通道的读者要一直付这笔读，直到某条正常访问路径把键换回。
- 对冷键的 `MEMORY USAGE` 报告的是 **stub** 的 RAM 占用（这个键现在真实花掉你多少）；原始值的大小随 stub 一起保存，promote 时重新入账。

## 什么会下沉

所有类型都会下沉，每个值整个写成一条记录：

- **字符串**：高于 64 字节门槛的
- **hash**：一条记录携带全部字段，所以一行冷表数据只花一次读，而不是每个字段一次读
- **list、set、sorted set、stream、array**：内存中的重量（`MEMORY USAGE`）不超过 **256 KiB** 的。stream 的记录带着消费组、待确认条目和消费者；array 的记录里数值仍按数值保存。这类值的编码和写入、之后的读回和解码，都是在 shard 线程上整个值一起做，参考机上每 KiB 约 1.5–2 µs（sorted set 读回更慢），所以这个上限让任何一步都不超过每个 tick 用于下沉的半毫秒。更重的集合留在内存；分段形式（超过 16,384 个元素）总是超过上限

内联保存的小值（放在键自己的槽位里的短 list、短 set）不下沉。读一个冷值时，一次读记录就能回答，值不会被读回内存；第二次读才把它读回，写操作会先把它读回。类型不对的命令按桩里的类型标签直接拒绝，不读记录。

## `INFO`——`# Tiering` 段

仅在分层存储启用时出现（未分层的服务端 `INFO` 与完全没有分层能力的构建逐字节相同）；服务端与嵌入式 listener 上完全一致。

| 字段 | 含义 |
|---|---|
| `tiering_enabled` | `1`（关闭时整段不出现） |
| `tier_budget_bytes` | 解析后的预算（auto / 百分比 → 字节，实时） |
| `tier_effective_target` | `budget·19/20 − reserved − overhead − growth reserve`，饱和到 0——0 表示光固定下限就超过了水位线 |
| `cold_keys` | 当前处于 demote 状态的键数 |
| `cold_bytes` | 这些值 demote 前的原始字节数 |
| `stub_bytes` | 冷键 stub 占用的 RAM——估算值，已经包含在 `used_memory` 里 |
| `index_reserved_bytes` | 从水位线里扣掉的索引 / 视图下限 |
| `vlog_size_bytes` | value log 在磁盘上的大小 |
| `vlog_live_bytes` | 仍被引用的字节（其余可压实） |
| `vlog_files` | value log 段文件数 |
| `vlog_epoch` | 压实纪元（退役文件计数） |
| `demotions_total` | 启动以来下沉的值数 |
| `promotions_total` | 启动以来换回的值数 |
| `peek_preads_total` | 不 promote 的冷读次数（每个冷**行**一次） |
| `batch_submissions_total` | 批量冷读提交次数（hydration 页） |
| `cold_read_errors_total` | 冷值无法从溢出文件读回的次数（该命令收到错误回复；不为零说明溢出文件损坏或丢失） |
| `compact_errors_total` | 值日志压实失败的次数（下一轮重试） |
| `staged_reads_total` | 在命令执行前读好的冷读次数：服务端在 io_uring 上不占用 shard 线程读，嵌入式在不持有 shard 锁时读 |
| `vlog_raw_bytes` | 磁盘上各 vlog 文件里的值在压缩前的字节数 |
| `vlog_payload_bytes` | 磁盘上压缩后的负载字节数 |
| `vlog_frame_header_bytes` | 磁盘上每条记录的帧头（标记字节 + 原始长度） |
| `vlog_dict_bytes` | 内存里的压缩字典，每个 vlog 文件一份 |
| `tier_rss_line_bytes` | 预算 × 1.05，服务端把 RSS 压在它下面 |
| `tier_refusing_writes` | 在用内存越线、正在拒绝增长型写入时为 `1` |
| `tier_live_bytes` | 上一次读数时分配器实际在用的字节，加上在分配器之外映射的键空间表 |
| `tier_overhead_bytes` | 其中 `used_memory` 和索引下限都没覆盖的部分，从目标里扣掉 |
| `heap_walks_total` / `heap_walk_us_total` | 读分配器的次数和耗时 |
| `heap_trims_total` / `heap_trimmed_bytes` / `heap_trim_us_total` | 收缩堆的次数、还回去的 RSS 和耗时 |

`vlog_size_bytes / cold_bytes` 是空间放大比，验收门禁把它压在 ≤ 2.0×；`peek_preads_total` 是你验证一页 hydration 每行只付一次读、而不是每字段一次的办法。

`(vlog_payload_bytes + vlog_frame_header_bytes) / vlog_raw_bytes` 是 vlog 当前所存内容（含已死记录）的压缩比。压缩之后剩下的就是这两项加上字典；负载里既有数据本身的熵，也有编码器没找到的重复，这两部分在日志内部分不开。`vlog_size_bytes` 的其余部分是记录封装：每条记录 12 字节加上键。

## 性能预期

照实说，并标明每个数字有没有实测：

- **热路径：结构不变。**热值读写路径只多出一个永远不会命中的 match 分支。这是对代码的描述，不是测量结果：**目前没有任何门禁测量开了分层的服务端的热路径**，分层打开或关闭都没有——perfgate 的测量场景里没有分层配置。
- **冷点读 = 一次定位读**加一次 CRC 校验和一次解码。`kevy-vlog` 微基准测得 `read_at` 在各记录大小下为 0.64–14 µs（开发机 NVMe）。门禁要压的端到端 SLA——标量 p99 嵌入式 ≤ 100 µs / 服务端 ≤ 300 µs，整行 hash 物化 ≤ 200 µs / ≤ 500 µs——**服务端已实测**：envelope 运行下标量 p99 落在 79–171 µs、整行 hash 145 µs，数据集从 20 GB 涨到 120 GB（6 倍）延迟基本持平。嵌入式那两个仍是目标——envelope 驱动的是服务端。
- **嵌入式读单个键的冷记录时不持有 shard 锁。**针对一个键的命令先拿 shard 锁，发现这个键是冷的，记下记录的位置（并钉住文件，防止被整理掉），然后放锁读盘，再重新加锁；如果这期间键被改过，就改由锁内的读取来回答。读盘期间同一 shard 上的其他键照常服务。涉及多个键的命令和批量水合仍在锁内读盘，期间该 shard 的读者会被停住——NVMe 上是 µs 级，云块存储上可能到 ms 级。为此嵌入式配置默认把可下沉的最大值封在 **256 KiB**（`max_spill_value`；`with_max_spill_value(bytes)`，0 = 不限），超限的值就留在热层。服务端对字符串和 hash 不设这个上限（thread-per-core 的 shard 不共享锁）；list、set、sorted set、stream、array 在两边都有自己的 256 KiB 上限，原因见[什么会下沉](#什么会下沉)。
- **服务端读单个键的冷记录时不占用 shard 线程。**针对一个键的命令发现这个键是冷的，就把读记录的请求交给 ring，shard 在读盘期间照常处理其他连接和其他 shard 转发来的请求；读完后这条命令带着读到的记录执行。键属于连接所在的 shard，还是请求由别的 shard 转发而来，都是这样。一个连接的回复顺序、每个 shard 转发来的请求的执行顺序都不变：排在等待中的命令后面的命令跟着一起等。如果读盘期间键被改过，这条命令照旧在 shard 线程上读。io_uring reactor 把读交给自己的 ring。epoll reactor（在用不了 io_uring 的环境里使用，比如 Docker 默认的 seccomp 配置下）把读交给每个 shard 的几个读盘线程，但只在进程可用的核数多于 shard 数时才这样做：每个核都被忙轮询的 shard 占着时，读盘线程要等调度器给它时间片，而 shard 又在等它，实测比在 shard 线程上直接读还慢。所以默认的 `--threads`（每个核一个 shard）下，epoll 仍在 shard 线程上读；想让这些读离开 shard 线程，就把 shard 数设得比核数少。`staged_reads_total` 统计不在 shard 线程上完成的读。
- **批量 hydration：每行一次读。**一页 `FIELDS` hydration 或对冷行的 `VIEW.HYDRATE` 会按 log 位置合并读请求、作为一批提交（io_uring：副环上的链式读；poller / 嵌入式：有序定位读循环）。一次读解码一行**全部**被请求的字段——计数器断言 `preads == cold rows`，从不是 `rows × fields`。
- **index-only 查询零行触达**——FILTER / SORT / COUNT 从常驻 RAM 的索引列作答，所以在一张全冷的表上它们做零次磁盘读（计数器断言）。这正是在分层表上声明 `VALUES` 列的理由：见 [tables.md](tables.md)。
- **下沉从不无界地停住 reactor**：demote 每次调用限额、tick 上续跑。停顿目标（下沉引发的 p99 ≤ 1 ms）只是目标：目前没有任何门禁测量它。
- **空闲成本收敛到近乎为零。** 两个机制，缺一不可——一个每次都重做同样工作的幂等 tick，并不会收敛：
  - 每 tick 的索引 / 视图地板馈送由**世代缓存**供给：空闲的 store 什么都不重算；写压之下，每个 segment 统计也都是 O(1) 的运行计数器，而不再走查索引结构。
  - **demote 采样器指数退避**——当一个超目标却搬不动任何东西的 tick 出现时（包括此前保证每 tick 全量采样走查的 `effective_target = 0` 状态）。任何一次 demote 都重置退避；写路径自身永远立即采样，所以新出现的可下沉值不会等完窗口（上限 ~6 秒）。

## 运维须知

- value log 位于 `<data>/tier/`（或 `[tiering] spill_dir`），**每次 open 时删除**，随重放越过水位线而重建。不要备份它；不要让两个 store 指向同一个下沉目录。
- 段文件按 256 MiB 轮转；已封口的段在存活比低于 50 % 时压实（空间放大 ≤ 存活冷字节的 2.0×，有门禁）。压实尊重 pin——进行中的快照或 AOF rewrite 会让它的段文件保持可读，直到它结束。
- 每条记录携带 CRC32C；下沉区里的位腐坏在读取时被拒绝，而不是被端出去。
- **数据集 > 预算的启动能工作**：重放一边走一边检查水位线、就地下沉，而不是在分层还没运转之前就 OOM。同样的就地 demote 也作用于 reshard 与副本快照装载。2026-08-05 实测——2.3 GB 的 AOF 对 64 MB 预算（36 倍）干净重放，30 万行全在，`used_memory` 稳定在 35 MB，离上限很远。

  启动期的 RSS 于 2026-10-09 在 kevy 7.6.0 上实测，用的是服务端的默认分配器 kevy-alloc（`tiergate` L11：64 MiB 预算，重放 189,597 个键，2 个线程）：`used_memory` 峰值 61,390,976 字节，上限 70,464,307 字节；RSS 峰值 **111,394,816 字节，预算的 1.66 倍**。重放发生在服务端接受写入之前，上文进程级上限的拒写在启动期间不起作用：启动全程成立的是**逻辑**边界。`tiergate` 的 L11 行在专用机器上以 `TIERGATE_RUN_L11=1` 运行时测量启动期的 RSS。
- 在大部分数据已冷的 store 上做快照 / `BGREWRITEAOF` / 复制全量同步，会从被 pin 住的 log 流式读出冷值而**不 promote 任何东西**——额外 RAM 峰值是一个值，且 rewrite 不丢任何冷值。**2026-08-05 实测，不是门禁**：60 000 个键其中 54 912 已冷，`BGREWRITEAOF` 后重启，60 000 个全部回来，跨区间抽检的每个键长度都对，AOF 重放干净。`tiergate` 对应的 L10 行仍是 `PENDING`，所以这条靠的是那次实测，不是 CI。
- **持续保持 `used_memory` ≤ 预算 × 1.05** 是一条独立门禁行（`tiergate` L8），包括 auto 探测在 cgroup 容器内和裸机上都回答正确。它压的是**逻辑**边界——门禁把 RSS 报在旁边，而不是钳住它。2026-10-09 在 kevy 7.6.0 上实测（256 MiB 预算，约 1 GB 数据，`--threads 1`）：`used_memory` 251,433,024 字节，上限 281,857,228 字节；RSS 299,806,720 字节，是预算的 1.12 倍（门禁把它报成碎片率 1.19 倍，即 RSS 除以 `used_memory`）。

## 这些数字怎么测的

本页的机制都有本仓库里运行的测试覆盖。envelope 数字（冷读 p99、写入翻涌下值日志的空间放大、容量比）由 `bench/capacity-envelope.sh` 在专用机器上测量。

## 参见

- [tables.md](tables.md)——与分层一起设计的 TABLE.* 层：索引热、行冷、index-only 查询零行触达。
- [persistence.md](persistence.md)——被刻意保持不动的持久化契约。
- [tuning.md](tuning.md)——与 tier 预算共存的内存旋钮（`maxmemory` 及其同伴）。
- [`bench/tiergate.sh`](../../bench/tiergate.sh) / [`bench/capacity-envelope.sh`](../../bench/capacity-envelope.sh)——本页引用或悬置的每个数字背后的验收门禁与 envelope 运行器。
