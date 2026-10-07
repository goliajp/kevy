# Arrays

An array is a value type indexed by a 64-bit unsigned number: any index
from 0 to 2^64−2 can hold a value, and the indices between the values
cost nothing. kevy answers the 18 `AR*` commands Redis 8.10 added, with
the same replies, errors and keyspace events, so a client library that
speaks Redis arrays speaks to kevy unchanged.

```console
kevy-cli -p 6004 ARSET readings 0 125 131 129
kevy-cli -p 6004 ARSET readings 1000000 142
kevy-cli -p 6004 ARCOUNT readings                  # 4 values
kevy-cli -p 6004 ARLEN readings                    # 1000001: highest index + 1
kevy-cli -p 6004 AROP readings 0 1000000 MAX       # "142"
```

## Commands

| Command | What it does |
|---|---|
| `ARSET key index value [value …]` | Write values at consecutive indices from `index` |
| `ARMSET key index value [index value …]` | Write values at the given indices |
| `ARGET key index` | The value at `index`, or nil |
| `ARMGET key index [index …]` | The values at the given indices |
| `ARGETRANGE key start end` | Every slot from `start` to `end`, nil where empty (at most 1,000,000 slots; `start` above `end` reads backwards) |
| `ARSCAN key start end [LIMIT n]` | The `[index, value]` pairs that hold a value, in index order |
| `ARDEL key index [index …]` | Clear indices; how many held a value |
| `ARDELRANGE key start end [start end …]` | Clear whole spans |
| `ARLEN key` | The highest index holding a value, plus one |
| `ARCOUNT key` | How many indices hold a value |
| `ARINSERT key value [value …]` | Append at the insert cursor and move it on; the last index written |
| `ARNEXT key` | Where the next `ARINSERT` writes |
| `ARSEEK key index` | Move the insert cursor |
| `ARRING key size value [value …]` | Append at the cursor, wrapping it at `size`: a ring of the last `size` values |
| `ARLASTITEMS key n [REV]` | The `n` values most recently appended through the cursor |
| `AROP key start end SUM\|MIN\|MAX\|AND\|OR\|XOR\|USED\|MATCH value` | One aggregate over a span |
| `ARGREP key start end EXACT\|MATCH\|GLOB\|RE pattern … [AND\|OR] [LIMIT n] [WITHVALUES] [NOCASE]` | The indices whose values pass the predicates |
| `ARINFO key [FULL]` | Counts and layout |

Indices are not negative: `-1` is an invalid index, as in Redis. In
`ARGREP`, `start` and `end` also take `-` (index 0) and `+` (the highest
index holding a value). A `start` above `end` walks the span backwards
in `ARGETRANGE`, `ARSCAN` and `AROP`. An index, length or cursor above
2^63−1 is a bulk string under RESP2 and a big number under RESP3, as in
Redis.

## Appending, rings and the cursor

Every array has an insert cursor, 0 when it is created. `ARINSERT`
writes at the cursor and moves it past what it wrote; `ARSEEK` moves it
anywhere. `ARRING` keeps the array a ring of `size` slots: it writes at
the cursor and wraps the cursor back to 0 at `size`, so the array holds
the last `size` values written. `ARLASTITEMS` reads them back, newest
last (or newest first with `REV`).

```console
kevy-cli -p 6004 ARRING recent 3 a b c d   # writes a b c, then d over a
kevy-cli -p 6004 ARLASTITEMS recent 3      # b c d
```

Shrinking the ring, or changing its size after the cursor has wrapped,
compacts it: the newest values are kept and moved to the start, oldest
first.

## Aggregates and searches

`AROP` reads numbers the way Redis does. `SUM`, `MIN` and `MAX` are
computed in 80-bit extended precision and printed with up to 17
significant digits; a value that is not a number is skipped, and a span
with no numbers answers nil. `AND`, `OR` and `XOR` truncate each number
toward zero to a 64-bit integer and skip the ones outside that range.
`USED` counts values, and `MATCH value` counts values equal to `value`.

`ARGREP` tests each value against one or more predicates: `EXACT` (the
whole value), `MATCH` (a substring), `GLOB` (a glob pattern) and `RE` (a
POSIX extended regular expression with the extensions Redis accepts:
`\w \s \d`, `\b \< \>`, `\xHH`, `(?:…)`, inline `(?i)` flags and lazy
counts). A regular expression is compiled once per command and matched
over the bytes of each value without backtracking, so the cost of a match
grows with the pattern size and the value length, never exponentially.
Back references are refused, as in Redis.

```console
kevy-cli -p 6004 ARGREP logs - + RE "^ERR [0-9]+" LIMIT 20 WITHVALUES
kevy-cli -p 6004 ARGREP logs - + MATCH timeout GLOB "*disk*" AND NOCASE
```

## Memory

Values are held in chunks of 256 consecutive indices. A chunk is
allocated only where an index holds a value, and goes away when its last
value is cleared, so an array costs the same whether its values sit at
0–999 or are spread up to 2^64−2. A value takes a 16-byte slot, which
holds a string of up to 15 bytes or a number in place; a longer string
adds an allocation of exactly its length. A chunk holding a single value
costs its 32-byte directory entry and nothing else, so an array whose
values sit far apart costs about 32 bytes a value; a chunk holding two or
more adds 72 bytes for its bitmap block. `used_memory` counts slots,
entries and blocks at these sizes.

A value that spells a canonical integer (`42`, `-7`) or a canonical
decimal whose double prints back as the same text (`1.5`, `1682.13`) is
held as that number, as Redis holds it, in the same 16 bytes. Replies
still show the text that was written, and `AROP` reads the number
without parsing it.

## Persistence and replication

Arrays are written to snapshots, to the AOF and to replicas like every
other type. An AOF rewrite stores an array as `ARMSET` commands, 64
values each, and an `ARSEEK` when the cursor is not at 0. A snapshot
that holds an array cannot be read by a kevy release from before
arrays: it stops at the first array with an "unknown opcode" error
rather than loading the keyspace without it. `kevy-cli --kevy export`
and `--kevy copy-prefix` write arrays as the same `ARMSET` and `ARSEEK`
commands.

## Where kevy differs

- `ARINFO` reports `count`, `len` and `next-insert-index` exactly as
  Redis does. `slices`, `directory-size`, `super-dir-entries` and
  `slice-size` describe kevy's own layout (chunks of 256 slots and no
  super directory), and `FULL` reports every chunk as sparse.
- Redis 8.10.2 aborts the whole server on a regular expression whose
  count has a comma and no upper bound followed by approximate-matching
  settings, such as `ARGREP k 0 9 RE "a{2,-}"`. kevy answers it and reads
  the count as `{2,}`. Approximate-matching settings (`{~1}`, `{+1}`)
  are parsed and have no effect, in both servers.
