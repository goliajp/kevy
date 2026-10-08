# 配列

配列は 64 ビット符号なし整数で番号を付ける値の型です。0 から 2^64−2 までのどの添字にも値を置け、値と値のあいだの空いた添字はメモリを使いません。kevy は Redis 8.10 で追加された 18 個の `AR*` コマンドを実装しており、応答、エラー、キースペースイベントは Redis と同じです。Redis の配列に対応したクライアントライブラリは、そのまま kevy に接続できます。

```console
kevy-cli -p 6004 ARSET readings 0 125 131 129
kevy-cli -p 6004 ARSET readings 1000000 142
kevy-cli -p 6004 ARCOUNT readings                  # 値は 4 個
kevy-cli -p 6004 ARLEN readings                    # 1000001：最大の添字に 1 を足した値
kevy-cli -p 6004 AROP readings 0 1000000 MAX       # "142"
```

## コマンド

| コマンド | 内容 |
|---|---|
| `ARSET key index value [value …]` | `index` から連続する添字に値を書く |
| `ARMSET key index value [index value …]` | 指定した添字に値を書く |
| `ARGET key index` | `index` の値。なければ nil |
| `ARMGET key index [index …]` | 複数の添字の値 |
| `ARGETRANGE key start end` | `start` から `end` までの各位置。空きは nil（最大 1,000,000 位置。`start` が `end` より大きいと逆順） |
| `ARSCAN key start end [LIMIT n]` | 値のある `[添字, 値]` の組を添字の順に |
| `ARDEL key index [index …]` | 添字を消し、そのうち値があった数を返す |
| `ARDELRANGE key start end [start end …]` | 区間をまとめて消す |
| `ARLEN key` | 値のある最大の添字に 1 を足した値 |
| `ARCOUNT key` | 値のある添字の数 |
| `ARINSERT key value [value …]` | 挿入カーソルの位置に追加してカーソルを進め、最後に書いた添字を返す |
| `ARNEXT key` | 次の `ARINSERT` が書く添字 |
| `ARSEEK key index` | 挿入カーソルを動かす |
| `ARRING key size value [value …]` | カーソルの位置に追加し、`size` でカーソルを折り返す。直近の `size` 個だけを残すリング |
| `ARLASTITEMS key n [REV]` | カーソルを通して直近に追加した `n` 個の値 |
| `AROP key start end SUM\|MIN\|MAX\|AND\|OR\|XOR\|USED\|MATCH value` | 区間に対する集計を 1 つ |
| `ARGREP key start end EXACT\|MATCH\|GLOB\|RE pattern … [AND\|OR] [LIMIT n] [WITHVALUES] [NOCASE]` | 値が条件を満たす添字 |
| `ARINFO key [FULL]` | 件数と格納構造 |

添字は負になりません。`-1` は不正な添字で、Redis と同じです。`ARGREP` の `start` と `end` には `-`（添字 0）と `+`（値のある最大の添字）も書けます。`ARGETRANGE`、`ARSCAN`、`AROP` は `start` が `end` より大きいと区間を逆順にたどります。添字、長さ、カーソルが 2^63−1 を超えると、RESP2 では bulk 文字列、RESP3 では大きな数として返し、これも Redis と同じです。

## 追加、リング、カーソル

配列はそれぞれ挿入カーソルを持ち、作成時は 0 です。`ARINSERT` はカーソルの位置に書き、書いた位置の後ろへカーソルを進めます。`ARSEEK` はカーソルを任意の位置へ動かします。`ARRING` は配列を `size` 個のリングに保ちます。カーソルの位置に書き、カーソルが `size` に達すると 0 に戻るので、配列には直近に書いた `size` 個の値が残ります。`ARLASTITEMS` はそれを読み出し、既定では最新が最後、`REV` を付けると最新が先頭です。

```console
kevy-cli -p 6004 ARRING recent 3 a b c d   # a b c を書き、d で a を上書き
kevy-cli -p 6004 ARLASTITEMS recent 3      # b c d
```

リングを小さくするか、カーソルが折り返したあとでサイズを変えると、配列は整理し直されます。新しい値を残し、古い順に先頭へ詰めます。

## 集計と検索

`AROP` は Redis と同じ方法で数値を読みます。`SUM`、`MIN`、`MAX` は 80 ビット拡張精度で計算し、有効数字最大 17 桁で出力します。数値でない値は飛ばし、区間に数値が 1 つもなければ nil を返します。`AND`、`OR`、`XOR` は各数値を 0 方向に切り捨てて 64 ビット整数にし、その範囲を超えるものは飛ばします。`USED` は値の数、`MATCH value` は `value` と等しい値の数です。

`ARGREP` は各値を 1 つ以上の条件で調べます。`EXACT`（値全体が一致）、`MATCH`（部分文字列を含む）、`GLOB`（glob パターン）、`RE`（POSIX 拡張正規表現。Redis が受け付ける拡張 `\w \s \d`、`\b \< \>`、`\xHH`、`(?:…)`、インラインの `(?i)` フラグ、最短一致の回数指定を含む）です。正規表現はコマンドごとに 1 回だけコンパイルし、各値をバイト単位でバックトラックなしに照合します。そのため照合のコストはパターンの大きさと値の長さに応じて増えるだけで、指数的には増えません。後方参照は Redis と同じく拒否します。

```console
kevy-cli -p 6004 ARGREP logs - + RE "^ERR [0-9]+" LIMIT 20 WITHVALUES
kevy-cli -p 6004 ARGREP logs - + MATCH timeout GLOB "*disk*" AND NOCASE
```

## メモリ

値は連続する 256 個の添字ごとのチャンクに格納します。チャンクは添字に値があるときだけ確保し、最後の値を消すと解放するので、値が 0–999 に集まっていても 2^64−2 までに散らばっていても使うメモリは同じです。値は 1 つにつき 16 バイトの枠を使い、15 バイト以内の文字列と数値は枠の中にそのまま収めます。それより長い文字列は長さちょうどの領域を別に確保します。値を 1 つしか持たないチャンクはディレクトリの 32 バイトの項目だけを使い、ほかに何も確保しないので、値どうしが離れている配列は値 1 つあたり約 32 バイトです。値を 2 つ以上持つチャンクにはビットマップのブロックとして 72 バイトが加わります。`used_memory` は枠、ディレクトリの項目、ブロックをこの大きさで計上します。

正規の整数（`42`、`-7`）と、double に直して書き戻すと同じ文字列になる正規の小数（`1.5`、`1682.13`）は、Redis と同じく数値として、同じ 16 バイトに保持します。応答には書き込まれたときの文字列がそのまま返り、`AROP` はこれらの値を文字列から読み直さずに使います。

## 永続化とレプリケーション

配列はほかの型と同じくスナップショット、AOF、レプリカに書かれます。AOF の書き直しでは配列を `ARMSET` コマンド（1 つにつき値 64 個）として保存し、カーソルが 0 でなければ `ARSEEK` を 1 つ加えます。配列を含むスナップショットは、配列に対応する前の kevy では読めません。最初の配列で「unknown opcode」エラーを出して止まり、配列を落として残りのキーを読み込むことはしません。`kevy-cli --kevy export` と `--kevy copy-prefix` も配列を同じ `ARMSET` と `ARSEEK` コマンドとして書き出します。

## Redis との違い

- `ARINFO` の `count`、`len`、`next-insert-index` は Redis と完全に同じです。`slices`、`directory-size`、`super-dir-entries`、`slice-size` は kevy 自身の格納構造（256 個ずつのチャンクで上位ディレクトリなし）を表し、`FULL` はすべてのチャンクを疎なチャンクとして報告します。
- Redis 8.10.2 は、回数指定にカンマがあって上限がなく、その後ろに近似一致の設定が続く正規表現でサーバー全体が異常終了します。たとえば `ARGREP k 0 9 RE "a{2,-}"` です。kevy は通常どおり応答し、この回数指定を `{2,}` として扱います。近似一致の設定（`{~1}`、`{+1}`）はどちらのサーバーでも構文として読むだけで効果はありません。
