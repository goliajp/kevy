# 全文检索（`KIND text`）

text 是索引引擎的第三种 kind：像声明任何索引一样声明它，字段的原始字节就会被切成词元、进入逐 shard 的倒排段，并与每一次写入同步维护（零漂移，与 `range` / `unique` 同一套“构造即派生”的纪律）。没有单独的搜索服务器，没有摄取管线，也没有分析器配置——一个 verb 声明索引，此后的每一次写入都让它保持精确。

```
IDX.CREATE posts ON PREFIX post: FIELD body TYPE str KIND text
IDX.QUERY posts MATCH "rust 全文检索" LIMIT 10 [FIELDS title body]
```

## 快速上手（服务器）

行就是声明前缀下的 hash 键，被索引的值是一个声明过的字段——和 `range` 索引完全一样（[indexes.md](indexes.md)）：

```console
kevy-cli -p 6004 IDX.CREATE posts ON PREFIX post: FIELD body TYPE str KIND text
kevy-cli -p 6004 HSET post:1 title "intro" body "kevy is a pure-Rust key-value store"
kevy-cli -p 6004 HSET post:2 title "search" body "dictionary-free CJK full-text search"
kevy-cli -p 6004 IDX.QUERY posts MATCH "full-text rust" LIMIT 10
```

回复是一个扁平数组，内容是 `key, score` 对，最佳者在前。加上 `FIELDS`，可以在同一次调用里、在每个命中所属的 shard 上补上指定的 hash 字段（不需要第二次往返）：

```console
kevy-cli -p 6004 IDX.QUERY posts MATCH "search" LIMIT 10 FIELDS title
```

配套 verb 在 text 索引上的用法和其他 kind 一样：

- `IDX.EXPLAIN posts MATCH "full-text rust"`——只解析、不执行：kind、构建状态、估算行数，以及计划行。
- `IDX.VERIFY posts` / `IDX.LIST`——实时的 entries / bytes / postings / token 统计。
- `IDX.DROP posts`——删掉这条声明（目录变更，写入日志并随复制下发）。

`MATCH` 接受“匹配与排名”一节列出的子句；`LIMIT` 最大 1000，没有 `CURSOR` 形态（原因也在那一节）。

## 快速上手（embedded）

同一台引擎，在进程内。text kind 在 `text` 这个 cargo feature 后面（默认开启；编译掉之后，用 `IndexKind::Text` 调 `idx_create` 会回答 `KevyError::Unsupported`）：

```rust
use kevy_embedded::{Config, IndexKind, IndexValType, Store};

fn main() -> kevy_embedded::KevyResult<()> {
    let store = Store::open(Config::default())?;

    store.idx_create(b"posts", b"post:", b"body", IndexValType::Str,
                     IndexKind::Text)?;   // builds synchronously
    store.hset(b"post:1", &[
        (b"title".as_slice(), b"intro".as_slice()),
        (b"body".as_slice(),
         b"kevy is a pure-Rust key-value store".as_slice()),
    ])?;

    // BM25-ranked hits, best first: Vec<(key, score)>.
    let hits = store.idx_match(b"posts", b"rust store", 10)?;
    for (key, score) in &hits {
        println!("{} {score}", String::from_utf8_lossy(key));
    }
    Ok(())
}
```

`idx_match` 返回 `KevyResult<Vec<(Vec<u8>, f64)>>`；索引不存在时是 `KevyError::NotFound`。embedded 侧没有 `FIELDS` 补水——你人在进程内，字段用 `hget` 读。embedded 的构建是同步的：`idx_create` 返回即代表索引可服务（没有 `-INDEXBUILDING` 阶段要轮询）。

## 分词（无词典）

文本先做归一化，文档和查询用同一套规则：

- 全角字母和数字按 ASCII 读（`ＲＵＳＴ` 就是 `rust`），半角片假名按全角读（`ｶﾞｲﾄﾞ` 就是 `ガイド`）；
- 分解形式会合成：假名和单独的浊点、用字母（Jamo）写的韩文、拉丁字母加上后面的重音符号（macOS 文件名和一些输入法会产生这种形式）；
- 兼容汉字和康熙部首按对应的统一汉字读，异体字选择符（`葛󠄀`）忽略。

然后：

- 字母数字连续段 → 小写的词（长度 ≥ 2）。组合符号留在词里。
- 中日韩文字（Unicode 所有扩展区的汉字、假名、韩文、注音）→ **相邻二字词（bigram）**：「全文检索」索引成 全文 / 文检 / 检索，所以两个字以上的任意子串都能查到，不需要词典。`・` 这样的标点会切开连续段。
- 这些字也能单独查：查一个字（`京`）能找到所有含这个字的文档，不论字在什么位置，按这个字出现的次数排序。索引只存二字词和每段的最后一个字，查单字时用这个字开头的二字词来回答，所以中日韩文索引的倒排条目只多一成左右，而不是翻倍。不加引号、两个字以上的查询只查二字词，不会被其中的单字冲淡，排序只由二字词决定。每个字有自己的位置，所以带引号的短语只在各部分真正相邻的地方匹配。
- 词绝不跨越文字系统的边界（`"Rust 入门"` 两半各按自己的规则索引）。

在查询语法里，`TYPO` 只作用于拉丁等文字的词：中日韩文的词精确匹配，因为二字词改一个字就是另一个词。以中日韩字符结尾的 `*` 词干按原样匹配（`東京都*` 就是短语 東京都），因为二字词本身已经完整。

不需要随包发布词典，也没有词典会过期，不用先判断文档是哪种语言。繁体和简体不互相折叠：同一对字在日文里可能是两个不同的词。

## 匹配与排名

`MATCH` 是**查询词元之间的 OR 语义，按 BM25 排名**（k1=1.2、b=0.75、非负 idf 变体）。命中更多（且更罕见）查询词的文档排得更高；词频饱和；长文档被归一化压低。

**分数是全局的，不是每个 shard 各算各的。** `df`、`n_docs`、`avgdl` 取的是整个语料，在查询时收集：第一趟向每个 shard 询问这次查询自己那些词的计数，原点把它们加起来，第二趟拿这个总量给所有 shard 打分。所以一个查询在 1 个 shard 上和在 8 个 shard 上返回**相同的排名和相同的分数**——有一个测试原样断言这件事，并且它在 CI 里跑。

是查询时，不是周期性快照：什么都不缓存，所以没有陈旧窗口需要写进文档，写入路径上也不协调任何东西。第二趟在 100 万篇文档上只占 28 ms p95 里的 0.06 ms（实测），因为第一趟只搬运真正被查询的那些词的 `(term, df)` 对。

还剩一处声明在明处的近似：

- **没有游标。** BM25 的深分页是反模式（第 N 页要求把它上面的一切重新打分）；`LIMIT` 封顶在 1000。

下面每个子句都会执行：

| 子句 | 它做什么 |
|---|---|
| `IN <field…>` | 只在这些字段内打分——一次字段范围内的 BM25（自己的词频、自己的长度），而不是对整篇文档得分做过滤 |
| `FILTER <field> RANGE\|EQ …` | 对已保存值的非打分谓词；在 top-K 之前施加，所以排在第 40 位的合格文档仍能进入 `LIMIT 10` 的那一页 |
| `SORT <field> ASC\|DESC` | 按已保存的值而不是按得分选取；没有该值的文档在两个方向上都排在最后 |
| `DISTINCT <field>` | 每个值至多一条命中，取其组内最好的那条；折叠发生在选取过程中，所以这一页仍然装满 `LIMIT` 行 |
| `FACET <field…>` | 对**整个匹配集**而不是这一页做值计数；`FILTER` 会收窄它们，`DISTINCT` 不会 |
| `HIGHLIGHT [field…]` | 按字段返回匹配词的字节区间 |
| `TYPO 0\|1\|2` | 对裸词的编辑距离容忍度（短语、前缀和中日韩文的词仍然精确匹配） |
| `LIMIT n` / `OFFSET m` / `FIELDS f…` | 页大小、页偏移、水合 |

`"带引号的短语"` 和 `word*` 前缀写在 `MATCH` 文本本身里。`FILTER`、`SORT`、`DISTINCT`、`FACET` 读取索引在 `VALUES` 声明时保存下来的字段；指名一个它没保存的字段是错误，而那个错误会把它保存了哪些字段告诉你。

一个受理却被忽略的子句会比报错更糟——被丢掉的 `FILTER` 返回未经过滤的行，那是一个穿着成功回复外衣的错误答案。所以 kevy 执行不了的子句一律报错，不会被跳过。

## 混合检索（BM25 + KNN）

同一语料上的一个 text 索引和一个 ANN 索引，可以在服务端用倒数排名融合（reciprocal-rank fusion）合起来：

```
IDX.QUERY HYBRID posts MATCH "rust storage" embs KNN <f32-le-blob>
    [LIMIT n] [RRFK k] [EF ef] [FIELDS f…]
```

每个命中的融合分数是两份结果列表上的 `Σ 1/(k + rank_i)`（`RRFK` 默认 60——标准的融合常数；用的是排名位次而非原始分数，所以 BM25 和距离之间不需要相互校准）。KNN 那一半见 [vector-search.md](vector-search.md)。embedded 调用方可以通过 `Store::dispatch_argv` 发同样的 `IDX.QUERY HYBRID`，也可以自己跑 `idx_match` + `idx_knn`，在进程内融合。

## 生命周期与一致性

与每一种索引 kind 同一个信封（[indexes.md](indexes.md)）：

- 一次写入和它引发的段更新，在所属 shard 内是**原子的**（单 reactor 线程 / shard 锁）。一次更新精确地移除旧文档的词元、插入新的——为此文档会保留自己的原文，所以不存在墓碑漂移。
- 声明字段缺失的行，只是不贡献词元；`TYPE str` 的 text 字段没有强制转换失败一说。
- 跨 shard 查询归并逐 shard 的 top-K，没有全局快照（SCAN 类，和 `DBSIZE` 同级）。
- **服务器上的 backfill 是异步的**：在活跃键空间上 `IDX.CREATE` 之后，或者重启之后，查询在重建完成前一律回答 `-INDEXBUILDING`（数据可用性从不等索引构建；轮询或重试即可——见 [indexes.md](indexes.md)）。embedded 的构建是同步的。
- 倒排段是**派生状态**——从不进快照、从不写 AOF，重启后从数据重建。
- `IDX.CREATE` 上的 `MAXMEM` 给段的内存封顶；越过预算的构建会声明式地失败（查询回答 `-INDEXOVERBUDGET`），而不是无边界地涨下去。

## 性能

Top-K 求值用 MaxScore 剪枝（最罕见的词优先；常见词的列表一旦无法再把新文档抬进 top K，就只在候选上逐个探测）。倒排表是 doc-id 列表，做了两重 impact 排序：tf 桶降序，桶内按稀疏的 log2 dl 带升序——单词查询（没有第二个列表可供剪枝）会精确地停在第一个下界打不过第 K 名下限的带上，于是即便最常见的词，在 20 万文档上也约 0.1ms 应答（做全倒排扫描时约为 6ms）。只有一条 posting 的词元（Zipf 长尾）内联存放，不占堆。

实测信封（凭据在 bench 目录）：

- [`bench/textgate.sh`](https://github.com/goliajp/kevy/blob/develop/bench/textgate.sh) 对着一台真服务器，钳住 100 万篇混合书写系统文档（每篇约 100 字节）上的 `MATCH` p95 < 20ms，外加内存公式与真实 RSS 增长的对钳。它跑在与 CI 相邻的 release 检查里——这些数字是钳制，不是愿望。
- [`PERFORMANCE.md`](https://github.com/goliajp/kevy/blob/develop/PERFORMANCE.md) 记录了对打结果：在同一语料上，BM25 top-10 的 qps 比 redis-stack 7.4.7 里 RediSearch 的 `FT.SEARCH` 高 21%，p95 打平。

写入侧就是标准的索引税：每次写入、每命中一个索引，付一次 hash 字段读加一次段更新；空目录的代价是每次写入一个不被走到的分支。

## 定容

`bytes ≈ Σ_token (2 × token_len + 60) + postings × 64 + Σ_doc (key_len + text_len + 72)`（文档保留原文，好让更新能精确移除自己的词元；每个不同的词元存两份：一份是倒排表的键，一份在前缀查询和容错查询读取的有序词典里；两个以上字段的索引为 `IN <field…>` 再给每个字段存一张倒排表：`Σ_token (token_len + 48) + Σ_(词元, 字段) 24 + field_postings × 30`，只含一篇文档的表把它存在表内，`field_postings` 是含两篇以上文档的表里（词元，文档，字段）倒排项的个数），由 `IDX.VERIFY` / `IDX.LIST` 实时报告（text kind 报 entries / bytes / postings / tokens）。`bench/textgate.sh` 拿这条公式跟真实 RSS 增长对钳。

重建走标准的 backfill 骨架（服务器上按 tick 增量推进，embedded 侧同步完成）。

## 另见

- [indexes.md](indexes.md)——这种 kind 插进去的那台索引引擎（声明语法、游标契约、一致性信封）。
- [vector-search.md](vector-search.md)——ANN kind，以及 `HYBRID` 的另一半。
- [verb-reference.md](../verb-reference.md)——每一种 `IDX.*` 形态的生成式语法参考。
- [cookbook.md](cookbook.md)——放在上下文里的全文检索菜谱。
