# 数组

数组是一种按 64 位无符号整数编号的值类型：0 到 2^64−2 的任何下标都可以存一个值，值与值之间空着的下标不占内存。kevy 实现了 Redis 8.10 新增的 18 条 `AR*` 命令，回复、报错和键空间事件都和 Redis 一样，所以支持 Redis 数组的客户端库不用改就能连 kevy。

```console
kevy-cli -p 6004 ARSET readings 0 125 131 129
kevy-cli -p 6004 ARSET readings 1000000 142
kevy-cli -p 6004 ARCOUNT readings                  # 4 个值
kevy-cli -p 6004 ARLEN readings                    # 1000001：最高下标加一
kevy-cli -p 6004 AROP readings 0 1000000 MAX       # "142"
```

## 命令

| 命令 | 作用 |
|---|---|
| `ARSET key index value [value …]` | 从 `index` 起，把值写到连续的下标上 |
| `ARMSET key index value [index value …]` | 把值写到指定的下标上 |
| `ARGET key index` | `index` 上的值，没有就是 nil |
| `ARMGET key index [index …]` | 多个下标上的值 |
| `ARGETRANGE key start end` | 从 `start` 到 `end` 的每个位置，空位是 nil（最多 1,000,000 个位置；`start` 大于 `end` 时倒着读） |
| `ARSCAN key start end [LIMIT n]` | 有值的 `[下标, 值]` 对，按下标顺序 |
| `ARDEL key index [index …]` | 清掉这些下标，返回其中原来有值的个数 |
| `ARDELRANGE key start end [start end …]` | 清掉整段区间 |
| `ARLEN key` | 有值的最高下标加一 |
| `ARCOUNT key` | 有值的下标个数 |
| `ARINSERT key value [value …]` | 在插入游标处追加，游标随之后移；返回最后写入的下标 |
| `ARNEXT key` | 下一次 `ARINSERT` 写到哪个下标 |
| `ARSEEK key index` | 移动插入游标 |
| `ARRING key size value [value …]` | 在游标处追加，游标到 `size` 就绕回：一个只留最近 `size` 个值的环 |
| `ARLASTITEMS key n [REV]` | 通过游标最近追加的 `n` 个值 |
| `AROP key start end SUM\|MIN\|MAX\|AND\|OR\|XOR\|USED\|MATCH value` | 对一段区间做一次聚合 |
| `ARGREP key start end EXACT\|MATCH\|GLOB\|RE pattern … [AND\|OR] [LIMIT n] [WITHVALUES] [NOCASE]` | 值满足条件的下标 |
| `ARINFO key [FULL]` | 计数和存储结构 |

下标不能是负数：`-1` 是不合法的下标，和 Redis 一样。`ARGREP` 的 `start` 和 `end` 还可以写 `-`（下标 0）和 `+`（有值的最高下标）。`ARGETRANGE`、`ARSCAN` 和 `AROP` 在 `start` 大于 `end` 时倒着遍历区间。下标、长度或游标超过 2^63−1 时，RESP2 下回复成 bulk 字符串，RESP3 下回复成大数，和 Redis 一样。

## 追加、环和游标

每个数组有一个插入游标，新建时是 0。`ARINSERT` 在游标处写入，并把游标移到写过的位置之后；`ARSEEK` 可以把游标移到任何位置。`ARRING` 让数组保持成一个 `size` 格的环：在游标处写入，游标到 `size` 时绕回 0，所以数组里留下的是最近写入的 `size` 个值。`ARLASTITEMS` 把它们读出来，默认最新的在最后，加 `REV` 时最新的在最前。

```console
kevy-cli -p 6004 ARRING recent 3 a b c d   # 先写 a b c，再用 d 覆盖 a
kevy-cli -p 6004 ARLASTITEMS recent 3      # b c d
```

缩小环，或者在游标绕回之后改变环的大小，会重新整理数组：保留最新的值，从旧到新移到开头。

## 聚合和搜索

`AROP` 按 Redis 的方式读数字。`SUM`、`MIN` 和 `MAX` 用 80 位扩展精度计算，最多输出 17 位有效数字；不是数字的值跳过，区间里一个数字都没有时回复 nil。`AND`、`OR` 和 `XOR` 把每个数字向零截断成 64 位整数，超出这个范围的跳过。`USED` 数有多少个值，`MATCH value` 数有多少个值等于 `value`。

`ARGREP` 用一个或多个条件检查每个值：`EXACT`（整个值相等）、`MATCH`（包含子串）、`GLOB`（glob 模式）和 `RE`（POSIX 扩展正则表达式，带 Redis 接受的扩展：`\w \s \d`、`\b \< \>`、`\xHH`、`(?:…)`、行内 `(?i)` 标志和非贪婪计数）。正则表达式每条命令只编译一次，按字节匹配每个值，不做回溯，所以一次匹配的开销随模式大小和值的长度增长，不会指数增长。反向引用会被拒绝，和 Redis 一样。

```console
kevy-cli -p 6004 ARGREP logs - + RE "^ERR [0-9]+" LIMIT 20 WITHVALUES
kevy-cli -p 6004 ARGREP logs - + MATCH timeout GLOB "*disk*" AND NOCASE
```

## 内存

值按每 256 个连续下标一块来存。只有某个下标有值时才分配它所在的块，块里最后一个值清掉后块也随之释放，所以不管值集中在 0–999，还是分散在 2^64−2 以内，占的内存都一样。每个值占一个 16 字节的槽，15 字节以内的字符串和数值直接放在槽里，更长的字符串另外按实际长度分配。只有一个值的块只占目录里 32 字节的一项，不另外分配，所以值彼此离得很远的数组每个值约 32 字节；有两个及以上值的块再加 72 字节的位图块。`used_memory` 按这些大小计算槽、目录项和位图块。

写成规范整数（`42`、`-7`）的值，以及写成规范小数、对应的 double 打印回来和原文本相同的值（`1.5`、`1682.13`），和 Redis 一样按数值存储，仍占同样的 16 字节。回复里显示的还是写入时的文本，`AROP` 读这些值时不用再解析文本。

## 持久化和复制

数组和其他类型一样写进快照、AOF 和副本。AOF 重写把一个数组存成若干条 `ARMSET` 命令，每条 64 个值；游标不在 0 时再加一条 `ARSEEK`。含数组的快照，不支持数组的旧版 kevy 读不了：读到第一个数组时报「unknown opcode」并停下，而不是丢掉它加载其余的键。`kevy-cli --kevy export` 和 `--kevy copy-prefix` 也把数组写成同样的 `ARMSET` 和 `ARSEEK` 命令。

## 和 Redis 的差别

- `ARINFO` 的 `count`、`len` 和 `next-insert-index` 和 Redis 完全一样。`slices`、`directory-size`、`super-dir-entries` 和 `slice-size` 描述的是 kevy 自己的存储结构（每块 256 格，没有上层目录），`FULL` 把每一块都报成稀疏块。
- Redis 8.10.2 遇到一种正则表达式会让整个服务端异常退出：计数写了逗号却没有上限，后面又跟着近似匹配参数，例如 `ARGREP k 0 9 RE "a{2,-}"`。kevy 正常回复，把这个计数当作 `{2,}`。近似匹配参数（`{~1}`、`{+1}`）两边都只解析、不起作用。
