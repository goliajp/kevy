# 在 kevy 上设计应用

kevy 是一台**服务引擎**（serving engine）：给那些原本会把业务模型放进关系数据库、再在前面挡一层缓存的应用，做主数据存储。这一页是地图——引擎给你什么、有哪些规则约束它、每项能力落在哪里。

从 RDS 迁过来的话，先读这一页，再照着 [cookbook](cookbook.md) 一条一条走。

## 引擎给你什么

| 方面 | 包含什么 | 在哪 |
|---|---|---|
| **操作** | 每个接口面上的每个操作：服务器（RESP）、embedded（进程内）、Lua、原子块、pipeline。共用一张命令表，所以各接口面的回答一致。 | docs/verb-reference.md |
| **原子性与耐久性** | 单 shard 原子块、确定序的全 shard 块、appendfsync × 原子提交矩阵、逐块 fsync 屏障。 | docs/persistence.md |
| **表与索引** | 带类型列（`i64` / `f64` / `str`）的 `TABLE.DECLARE`，以及五种声明式二级索引：`range`、`unique`、`text`（CJK bigram + BM25）、`ann`（HNSW）和 `agg`（写入时做 GROUP BY）；索引还可以按值分区到各个 shard 上（`PARTITION global`）。索引在写路径上维护，不会和数据产生偏差；一跳补水（`FIELDS`）；backfill 从行数据重建。 | docs/tables.md、docs/indexes.md、docs/text-search.md、docs/vector-search.md |
| **视图与代数** | 索引之上的具名组合（virtual / materialized top-K）、带完整 Redis 语义的 zset/set 代数。 | docs/views.md |
| **流** | 带 `(generation, offset)` 游标的 CDC feed（内建的 outbox）、阻塞 pop、hash 字段级 TTL、快照读视图、embedded 只读 RESP listener。 | docs/cdc.md、docs/embedded-listener.md |
| **测试** | 文档里给出的每个数字都实测过；崩溃一致性测试在写到一半时杀掉服务器；3000 万键的混合栈长时间运行测试。 | [PERFORMANCE.md](https://github.com/goliajp/kevy/blob/develop/PERFORMANCE.md) |
| **可用性** | 带已确认 offset 和心跳的复制、计划内交接（`FAILOVER`）与崩溃切主（多数派选举、写权限只来自选举、丢弃分叉），以及可选的一致性阶梯：`WAIT`、读己之写 token（`REPL.TOKEN` / `REPL.WAIT`）、有界陈旧（`-STALE`）、多数派租约写围栏。 | docs/availability.md、docs/replication.md |

## kevy 守的规则

三条规则让 kevy 不会变成一个更差的 RDS：

**Redis 契约不变。** kevy 实现的每个 Redis 操作，行为与 Redis 完全一致。Redis 没有的能力从不改变既有 verb 的语义，从不把内部键空间泄漏进 `SCAN` / `KEYS` / `DBSIZE`，并且只放在自己的命令命名空间里（`IDX.*`、`VIEW.*`、`FEED.*`、`PREFIX.*`、`TABLE.*`）。

**新增的只能是引擎能管住的派生数据。** 一项能力要进来，前提是它是派生数据，且生命周期能被引擎完整管理：声明 → 维护 → 校验 → 重建。索引、视图、feed、摘要都满足。存进服务器的应用逻辑不满足。

**服务器只执行声明过的访问路径，不做规划。** 没有查询语言、没有 planner、没有 join、没有服务端校验、没有 trigger。引擎一旦开始**决定**怎么回答一个问题，而不是**执行一条声明过的访问路径**，它就是个 RDS——而且是个更差的。SQL 的 schema 和查询在客户端（`kevy-sql`、`kevy-cli --kevy sql`）编译成声明和索引查询。

## 想过，然后拒绝

下面每一条的需求都是真的，只是这个特性的形状不对。每一条都有对应的答案：

| 你可能会要 | 改用 |
|---|---|
| SQL / 查询 DSL | 显式索引 API + [cookbook](cookbook.md) |
| 查询 planner / 自动选索引 | `IDX.EXPLAIN`（仅供诊断） |
| Join | 一跳补水（`FIELDS`、`VIA`）+ 应用侧组装 |
| 外键 / 级联 | 原子块、前缀批量操作、CDC 消费者 |
| CHECK 约束 | 原子块内部的读（应用求值，引擎原子提交） |
| JSON-path 查询 | hash 字段**就是**列模型 |
| Trigger / 写路径 UDF | CDC 消费者——提交之后、解耦、可重放 |
| 查询时做 GROUP BY / 聚合管线 | `KIND agg` 索引，每次写入时更新分组结果 |
| 时间旅行 | 快照 + CDC 保留窗口（恢复点契约） |
| 事务性 outbox | 不需要——feed 就是 outbox |
| 没有索引的 WHERE | 刻意缺席：要么把访问路径建模出来，要么别上线 |

## 性能与正确性目标

这些线只会越来越严（实测值在 [PERFORMANCE.md](https://github.com/goliajp/kevy/blob/develop/PERFORMANCE.md)）：

- 吞吐：每个构建都在同一台机器上和上一个构建并排测量，吞吐下降不得超过 8%，每条命令的指令数增加不得超过 3%，周期数增加不得超过 5%。
- 补水后的行列表分页 p99 < 1ms；视图分页 < 1ms；穿过 index + view 钩子的写扇出 p99 < 200µs——全部是在一台扛着完整栈的服务器上。
- IDX.QUERY p99 < 2ms @ 100 万行；MATCH p95 < 20ms @ 100 万文档；KNN p95 < 30ms 且 recall@10 ≥ 0.90 @ 100 万 × 128 维。
- 崩溃诚实：写到一半 kill -9 → 重放 → 派生状态与一次全新重建完全一致。恢复点 = 快照 + `(gen, offset)`。
- 不用的功能不花钱：没有声明索引、视图或 feed 时，写路径不为它们做任何事。

## 从哪开始

1. 把前缀和访问路径建模出来（[cookbook §1-2](cookbook.md)）。
2. 先批量导入，再声明索引（[迁移指南](migration.md)）。
3. 为热点列表组合视图（[views](views.md)）。
4. 把事件消费者接到 feed 上（[CDC](cdc.md)）。
5. 用 digest 校验（`PREFIX.DIGEST`、`kevy-cli --kevy diff`）。
6. 一个节点不够用时，加副本，并在一致性阶梯上选一级站定（[availability](availability.md)）。
