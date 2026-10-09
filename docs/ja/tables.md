# テーブル（`TABLE.*` / `table_*`）

テーブルは、**名前のついた、検証可能な宣言**です。宣言の時点で、kevy がすでに持っているインデックスとビューのプリミティブへコンパイルされます。`TABLE.DECLARE` はプレフィックス、型付きカラム、セカンダリインデックス、複合ソートパスを受け取り、普通の名前つきインデックスを生成します。クエリ時に動く新しいものは何もありません。これはエンジンの常設ルール（Law 3）のユーザー向けの言い直しです。**kevy はクエリを決してプランしません——アクセスパスに名前をつけるのはあなたです**。テーブルは、アクセスパスの一族にまとめて名前をつけるための、人間工学的な書き方です。

```
TABLE.DECLARE user PREFIX u: PK id
    COLUMN id str COLUMN name str COLUMN age i64
    COLUMN dept str COLUMN email str
    INDEX age range VALUES dept name
    INDEX email unique
    ORDERPATH by_dept_age ON dept THEN age DESC

IDX.QUERY user.by_dept_age WHERE dept EQ eng LIMIT 20
```

行はこれまでどおり、プレフィックス配下のハッシュキーです——テーブルを宣言しても書き方は何ひとつ変わらず（`HSET u:1 name alice age 30 …`）、**スキーマも課されません**。宣言済みカラムを欠いた行は、そのカラムが NULL の行です（すべてのインデックスがもともと持つ、フィールド欠落の意味論）。宣言が買ってくれるのは、コンパイル済みのアクセスパスと、`VERIFY` の面と、その全体をひとつの動詞で扱うライフサイクルです。

> **手書きインデックスからの移行なら**、まず [table-migration.md](table-migration.md) を読んでください——本番で対価を払って得た 8 つの教訓と、テーブルが存在する理由そのものである実測ドリフト（89 % が書かれず、76 % が消されず）が載っています。

> **宣言はけっしてpanicしません。** `TABLE.DECLARE` / `Store::table_declare`は、不正なspec——未知のカラム、名前の衝突、PKの欠落、その他なんであれ——のすべてに名前つきのエラーで答え、拒否された宣言は何ひとつインストールしません。これは硬い保証であり、`TableSpec::compile`が自分自身で検証することによって強制され、継続的にfuzzされています（`table_spec`）：起動パス上の悪いspecは、再起動ループではなく1行のログです。

## 宣言モデル

`TABLE.DECLARE` は各句を名前つきインデックスへコンパイルします。

| 句 | コンパイル先 |
|---|---|
| `INDEX <col> range\|unique [VALUES <col>…]` | プレフィックス上の `<table>.<col>` という名のスカラーインデックス。`VALUES` のカラムは行ごとに保存されます（型はカラム宣言から） |
| `ORDERPATH <name> ON <col> [DESC] [THEN <col> [DESC]]…` | `<table>.<orderpath>` という名の複合 range インデックス——行ごとに順序を保つバイト列キーが 1 本 |

コンパイルされた名前はひとつの名前空間を共有します——`<table>.<col>` と `<table>.<orderpath>`——ので、インデックス済みカラムと同名の ORDERPATH は宣言時に、名前つきで拒否されます。コンパイルはサーバーと組み込みストアが共有する単一の実装で（dispatch oracle が CI で両面をバイト比較します）、しかも**原子的**です。どんなエラーでも何もインストールされません——半分だけ宣言されたテーブルは存在しません。

コンパイルされたインデックスがすることは、手書きの `IDX.CREATE` がすることと同じです。同じ埋め戻しの挙動、同じ `-INDEXBUILDING` の規律、同じカタログの記録、同じ予算による拒否（[indexes.md](indexes.md)）。`TABLE.DROP` はテーブルと、それがコンパイルしたすべてのインデックスを落とします。

## 文法

```
TABLE.DECLARE name PREFIX p PK col
    COLUMN name i64|f64|str [COLUMN ...]
    [INDEX col range|unique [VALUES col ...]] ...
    [ORDERPATH name ON col [DESC] [THEN col [DESC]] ...] ...
    [WINDOW col SPAN n BUCKET n]   # スライディング窓——下記参照
    [AUTODECLARE n]    # エンジンに最大 n 本の経路を足させる——下記参照
TABLE.ENSURE ...       # TABLE.DECLARE の起動時イディオム——下記参照
TABLE.REPLACE ...      # 明示の drop + declare + 再構築
TABLE.DROP name        # drops the table + its compiled indexes; 1|0
TABLE.LIST             # name/prefix/pk + column/index/orderpath counts
TABLE.VERIFY name [SINCE unix-ms]  # component fsck + a bounded column spot check (+ row freshness)
```

## スライディング窓

`WINDOW <col> SPAN <n> BUCKET <n>` は、`i64` の列の上にスライディングなホット窓を宣言します。`SPAN` と `BUCKET` は**その列自身の単位での**ただの整数です——エンジンは時間の基準を一切仮定しないので、その列は epoch 秒でも epoch ミリ秒でも連番でも、データの古さに対して単調なものなら何でも構いません。境界は**バケット単位**で進み、追い出されたバケットが一つの冷たいセグメントになります。

宣言時の拒否が二つ、どちらも名指しです：

- 窓の列は宣言済みの `i64` 列でなければならない；
- その列には、木の末尾が `max(col)` をただで答えられるアクセス経路が要る——その列の単一列 `INDEX <col>` か、**先頭の列**がそれで昇順の `ORDERPATH` か。無ければ宣言は拒まれます（`WINDOW needs an access path on '<col>'`）——これは同時に、どの窓付きテーブルも同じ経路で窓をまたぐ範囲クエリを供せることを保証します。

**今スライドしているのは、窓の列の単一列 INDEX です。** 境界が（バケット単位で）進むにつれ、索引木の窓外の接頭部は `segs-<shard>/` の下の不変な冷セグメントファイルへ移ります——索引のメモリは縮み、しかし素の `RANGE` / `COUNT` はホットと冷の上で、**窓を張っていない索引とバイト単位で同一に**答え続けます（冷たい行の書き換え・削除・復活を含みます。意味的同値の e2e がこれを固定しています）。冷たい索引セグメントは**派生した溢れであって、真実ではありません**：行はホットなキースペースの普通のハッシュのままで、再起動時にはただ再構築されて再びスライドします。

縁が二つ、どちらも明示です：句を伴うクエリ（`FILTER` / `SORT` / `DISTINCT` / `FACET`）は、冷セグメントを持つ索引の上では、句付きの冷経路が入るまで**名指しで拒みます**——黙って不完全な答えを返すことは決してありません。そして**窓の列が先頭の `ORDERPATH` は宣言を満たしますが、まだスライドしません**。メモリだけの配備（データディレクトリなし）は宣言を受け入れ、ただ全部ホットのままになります。

## 起動パターン：`ensure`

起動時の宣言こそが定常状態です——スキーマはコードに住み、プロセスが立ち上がるたびにそれを表明します。`TABLE.ENSURE`（組み込みでは `Store::table_ensure`、返り値は `TableEnsure::{Created, Unchanged}`）は `TABLE.DECLARE` と同じ文法を取る冪等形です。

- **テーブルがない** → 宣言して構築：`Created`。
- **同一の spec** → 何もしない成功：`Unchanged`（ワイヤ上は `+UNCHANGED`）。2 回目以降の起動はすべてこの経路です。
- **異なる spec** → **どこが変わったかを名指しする拒否**（`COLUMNS` / `INDEXES` / `ORDERPATHS` / `PREFIX` / `PK`）——黙った再構築は決して起きません。再構築はプレフィックス領域全体の埋め戻しであり、それほど高価なものは名前で要求されるべきです。その要求が `TABLE.REPLACE`（組み込みでは `table_replace`）です——明示の drop + declare + 再構築で、旧テーブルを落とす**前に**新しい spec を検証するので、壊れた置き換えは旧テーブルを生かしたままにします。

素の `TABLE.DECLARE` は厳格形のままです。既存名の再宣言はエラーです。起動時は `ensure`、マイグレーションでは `replace`、名前の重複がバグを意味する場面では `declare` を使ってください。

- カラム型は `i64 | f64 | str`——スカラーインデックスの型そのものです。それ以外（タイムスタンプ、ブール、列挙）はアプリ側でこの 3 つのどれかにエンコードし、粗い対応づけは隠さずに明言されます（kevy-sql は型変換されたカラムごとに注記を出力します）。
- `PK` は宣言済みカラムを指します。これはドキュメントであり、`VERIFY` の面です——行はこれまでどおりキーで指されます。`serial` 式の id 割り当てはレシピ（[シーケンスのレシピ](cookbook.md#3-シーケンス)）であって、エンジンの機能ではありません。
- テーブルは最大 64 個。構造上の拒否はすべて名前つきです（重複カラム、未知の `VALUES` カラム、名前衝突、……）。黙って通ることはありません。

`TABLE.VERIFY` は**すべてのカウンタを、呼び出しの瞬間に、双方向で**再計算します。

- **index→row**：`entries` / `bytes` / `duplicates` / `drift` / `checked`——保持している全エントリを行から再導出。
- **row→index**：プレフィックス配下の全行を原因つきで分類——歩いた `rows`、`coerce_failures`（存在するのに型変換に失敗）、`excluded`（複合の `str` 成分が 255 バイト超）、`absent`（成分カラムの欠落：設計上の NULL であってエラーではない）、そして **`missing`**（値を導出できるのにエントリがない行——このテーブルの存在を忘れた writer。ドリフト走査には構造的に見えない唯一のクラス）。

何も壊れていなければ `entries = rows − excluded − absent − coerce_failures` が成り立ち、除外の各原因は「説明のつかない entries の差」ではなく、それぞれの名前を持ちます。加えて有界の抜き取り検査（shard ごとに最大 64 行）が、*存在する*宣言済みカラムの型変換可能性を表明します。構成インデックスのどれかがまだ埋め戻し中なら、`-INDEXBUILDING` を答えます。

**行の鮮度。** `TABLE.VERIFY name SINCE <unix-ms>` は 1 行を追加します：`rows`、`not_written_since`（その秒より前に最後に書かれた行）、`unstamped`（書き込み時刻を持たない行：テーブル宣言の前、またはこのバージョンより前に書かれたもの）、`oldest_write_ms`。宣言されたテーブルのすべての行は、最後に書かれた秒を持ちます。AOF、書き直した AOF、スナップショット、レプリケーションストリームのどれもがそれを保つので、再起動後もレプリカでも同じ数字になります。これは上のカウンタには答えられない問いに答えます：*別の場所から導出された*行が、いまも書かれ続けているか。読み取りをテーブルへ切り替えた時刻を渡してください。書かれていない行の数は writer が触れるにつれて減るはずで、減らない部分があれば、それはこのテーブルを書かない writer です（[table-migration.md](table-migration.md) を参照）。時刻は行ごと・秒単位で、その時刻と同じ秒の書き込みは「以後に書かれた」と数えます。組み込み版：`Store::table_freshness(name, since_ms)`。

## 複合 ORDERPATH の意味論

ORDERPATH は[複合順序のレシピ](cookbook.md#8-複合順序付けorder-by-a-b)——`ORDER BY a, b DESC` の歩き方——を、本物の複合インデックスに機械化します。行ごとに順序を保つバイト列が 1 本あり、リレーショナルの複合インデックスと同じやり方で、1 本の B-tree がクエリに答えます。ルールは次のとおりです。

- **`WHERE` は先頭プレフィックスを取ります。**`WHERE a EQ x [b EQ y …] [RANGE c min max]` は、複合インデックスのカラムを宣言順に先頭から指名しなければなりません。等値のプレフィックス、次に*その次の*カラムへの range を最大 1 つ。それ以降は無制約です（古典的な複合 B-tree の意味論）。プレフィックスでないカラムの指名は名前つきエラーです——スキャンには決してなりません。
- `RANGE` は `WHERE` の中で終端です——その後には何も続けられません。range の後ろの条件は、1 回の連続した歩きでは表現できないからです。
- **成分ごとの `DESC`** は保存順に反映されるので、`ON dept THEN age DESC` は各部門の行を、再ソートなしで最も古く大きい端からページングします。
- **成分カラムをひとつでも欠く行は、複合インデックスから除外されます**（型変換の失敗も同様）——他のすべてのアクセスパスからは完全に見えたままです。**255 バイト**を超える `str` 成分も行を除外します。リレーショナルの B-tree がインデックス行サイズに課すのと同種の上限で、range の境界を厳密に保つものです。成分は最大 8 つです。
- `WHERE` は `IDX.COUNT` にも効き、複合カラムを宣言していないインデックスの上では名前つきで拒否されます。
- **`TABLE.VERIFY` の `duplicates` が非ゼロなら、その ORDERPATH は全順序ではありません**——全成分でタイになった行は 1 エントリに畳まれ、カーソルのページングはタイの境界で行を飛ばすか重複させます。複合の最後に**有界の**タイブレークカラムを置いてください（数値 id、または自然キーの固定幅ハッシュ）——生の Message-ID のような非有界文字列は、タイを解く代わりに 255 バイトの除外上限を踏みます。

```
IDX.QUERY user.by_dept_age WHERE dept EQ eng                  # all eng, age DESC
IDX.QUERY user.by_dept_age WHERE dept EQ eng RANGE age 31 46  # eng, 31<=age<=46
```

## テーブルをクエリする

クエリはコンパイルされた名前への `IDX.QUERY` のままです——テーブルはクエリの動詞を増やしません。エンジンはクエリ時に何も評価しないからです。

```
IDX.QUERY user.age RANGE 25 45                          # driving range
IDX.QUERY user.email EQ d@x                             # unique point lookup
IDX.QUERY user.age RANGE 0 100
    FILTER dept EQ eng SORT name ASC LIMIT 20 OFFSET 20 # clauses on VALUES
IDX.QUERY user.age RANGE 0 100 FACET dept
IDX.QUERY user.by_dept_age WHERE dept EQ eng LIMIT 20 FIELDS name email
```

`FILTER` / `SORT` / `DISTINCT` / `FACET` / `OFFSET` が読むのは、インデックスが **`VALUES` 宣言の時点で保存した**カラムです——全文検索の原型と同じ句の文法、同じ「shard をまたいで厳密」の意味論です（[text-search.md](text-search.md)）。`FILTER` はページより前に適用されるので、深い順位の適格行も `LIMIT` に届きます。`FACET` はマッチ集合全体を数え、欠けた値はどちらの向きでも最後に並びます。インデックスが保存していないフィールドの指名はエラーで、保存しているフィールドの名前を挙げて答えます。駆動する述語は常に、インデックスされた range / EQ / WHERE です——インデックスなしの `WHERE` は存在しません。

`OFFSET`はここで唯一、大きくなるほどコストが増えるクローズであり、**このエンジンでシャードを増やすほど遅くなる唯一の面**です：どのシャードも自分のヒットのどれが全体マージを生き残るか知り得ないため、各シャードが`limit + offset`件を取得し、原点は`limit`件を返すために`(limit + offset) × シャード数`件を実体化します。範囲内30,000行に対して`LIMIT 20`を返す実測では、`OFFSET 1000`は1シャードで1.53 ms、8シャードで6.90 msでした。返されたカーソルでページングしてください——ページあたり一定で、位置も安定します（[rds-workloads.md](rds-workloads.md#order-by--limit--offset)）。

**index-only クエリは行にゼロ回しか触れません。**FILTER / SORT / COUNT のクエリは RAM 常駐のインデックスだけで答えます——行読み取りカウンタはゲートスイートで `== 0` と表明されています（`bench/tablegate.sh`）。これが、この 2 つの機能を一緒に設計した狙いのティアリング相乗効果です。[透過的ティアリング](tiering.md)をオンにすれば、全行コールドなテーブルが index-only クエリを**ディスク読み取りゼロ**で捌き、最後の hydration ページ（`FIELDS …`）だけがコールド読み取りを払います——1 行 1 回、バッチで。`VALUES` カラムのないインデックスは、メモリとクエリパスにおいて、それを一度も宣言しないストアのインデックスとバイト単位で同一です（宣言しなければゼロコストのゲート）。

## `AUTODECLARE`：あなたが書かなかった経路

インデックスを張っていない列へのクエリは、名前つきで拒否されます。その拒否はあなたのワークロードについての事実でもあり、`IDX.ADVISE` は繰り返し当たっている形を見せてくれます。`AUTODECLARE n` はこう言うことです——**同じ形が十分な回数拒否され、しかもそれが宣言済みの列の上に着地するなら、その経路は私の代わりに宣言してよい。最大 n 本まで。**

すべてが意図的に有界です：

* **頼まなければ動きません。** 句がなければループもありません。既定値ではありません。
* **上限はあなたが書いた数です。** 予算を使い切れば、そのクエリは拒否され続け、形は `IDX.ADVISE` に残ってあなたが読むのを待ちます——エンジンが自分の上限を黙って上げることはありません。
* **宣言済みの列の上だけ。** テーブルが宣言していない列を指す形は決して着地しません。`IDX.ADVISE` はそれでも報告するので、答えはあなたのものです。
* **追加のみ。** インデックスを落とすのは人の仕事です。読み違いの最悪でも有界のメモリ浪費であって、経路の消失ではありません。
* **見えます。** こうして作られたインデックスは `IDX.LIST` で `auto` 印を持ち、テーブルの spec にも台帳が残ります——どれを自分が書き、どれをエンジンが足したのか、いつでも読み返せます。
* **クエリの答えの中では起きません。** 閾値を越えたそのクエリはエラーを受け取り、次のクエリが経路の構築中を見つけます。

**「十分な回数」は同じ形が 16 回拒否されることです。** この数は定数であって、つまみではありません：テーブルごとの閾値は、まさにこのエンジンが不要だと主張しているワークロードごとのチューニングそのものですし、形がゆっくり現れるワークロードはどのみち 16 回の拒否を先に払います。ここに書いてあるのは、`IDX.ADVISE` を眺めて「なぜまだ何も起きないのか」と思っている運用者がこの数を知る資格があるからで、設定できるからではありません。

これはクエリプランナではありません。そしてその違いこそが要点です：エンジンは**どの経路を走るか**を選びません——あなたのクエリが自分で名指しします。`AUTODECLARE` は、あなたの招きで、あなたの予算の中で、あなたに見える場所で、宣言を広げるだけです。クエリ時は法則のままです：宣言された経路を走り、それ以外は名前つきで拒否する。

## NULL、一意性、そして何が強制されるか

- **NULL = 欠けたフィールド。**必須のカラムはありません。インデックス対象カラムを欠く行は、単にそのインデックスにいないだけです。エンジンの `CHECK` も、既定値も、NOT NULL もありません——制約はレシピです（[制約のレシピ](cookbook.md#5-check制約と複数キー不変条件)、アトミックブロック）。
- テーブル層の**一意性は、強制ではなく検証です**。`unique` インデックスは `IDX.CREATE KIND unique` が築くのと同じフェンスで（[indexes.md](indexes.md#一意性はフェンスであってロックではない)——予約パターンで競合なしにできます）、`TABLE.VERIFY` は `duplicates` を報告します。エンジンが後から書き込みを拒否するのではありません。

## それが「ではない」もの

拒否として述べます。エンジンは近似する代わりに、名前つきで拒否するからです。**ランタイム SQL はありません**（サーバーへ送るのは `TABLE.DECLARE` であって `CREATE TABLE` ではありません）。**クエリ時の join はありません**（ビューの `VIA` 参照解決は別です——[views.md](views.md)）。**HAVING / サブクエリ / 式はありません**。**エンジンによる制約の強制はありません**。それぞれの SQL から kevy への対応は [rds-workloads.md](rds-workloads.md) に、動くレシピは [cookbook.md](cookbook.md) に、スキーマのコンパイル経路はすぐ下にあります。

## kevy-sql——スキーマは送るのではなく、コンパイルする

`kevy-sql`（とその `kevy-cli --kevy sql` の顔）は**宣言時コンパイラ**です——マイグレーションツールのように、PG/MySQL 方言のスキーマファイルを一度だけ読み、明示的な宣言を出力します。

```console
kevy-cli --kevy sql compile schema.sql                          # print the declarations
kevy-cli -p 6004 --kevy sql compile schema.sql --apply
kevy-cli --kevy sql plan schema.sql                             # 各クエリがどうなるか
```

`compile` と `plan` は同じファイルを読み、別の問いに答えます。`compile` はビルド時——実行するコマンドを生み出すので、供給できないビューが一つあればそれはエラーで、そこで止まります。`plan` は移行の当日です。**すべての**クエリの行き先を報告します。*「40 本のうち 34 本は動く、残り 6 本には何が要る」*こそ、スキーマを携えて来た人が実際に訊いていることだからです：

```console
$ kevy-cli --kevy sql plan shop.sql
2 table(s) to declare:
  users
  orders

5 quer(ies) — 3 served, 2 not

  served:
    paid_orders              orders.status
    recent_by_user           orders.user_id_created_at
    by_email                 users.email

  not served:
    line 25    by_total
      view 'by_total': WHERE (total EQ) matches no declared access path — add: CREATE INDEX ON orders (total)
    line 28    everything
      view 'everything': a view with no WHERE would scan the table — kevy has no scans; add a driving predicate, or page an index directly (IDX.QUERY orders.<col> RANGE …)

plan: 2 of 5 quer(ies) need a declaration change before this schema moves
```

供給できないクエリが一つでもあれば非ゼロで終了します。これは警告ではありません。宣言された経路を持たないクエリはそもそも動かないので、スキーマが変わるまで移行を塞ぎます。*DDL* 自体が解析できない場合は従来どおり普通のエラーです——成立していないスキーマに対して渡せる計画はありません。

- `CREATE TABLE` → `TABLE.DECLARE`（型は `i64|f64|str` へ粗く対応づけ、対応づけごとに正直に注記されます）。
- `CREATE [UNIQUE] INDEX` → `INDEX` 句。PG の `INCLUDE` カバリングカラム → 保存された `VALUES`。複数カラムのインデックス → `ORDERPATH`。
- 定数の単一テーブル `CREATE VIEW … AS SELECT` → エンジンのビュー。パラメータつきなら → **クエリカード**——`$N` のスロットをアプリが埋める、出来合いの `IDX.QUERY` テンプレートです。
- コンパイラもプランしません。ビューを、あなたが宣言したアクセスパスに突き合わせ、合うものがなければ、どの宣言を足すべきか（`add: CREATE INDEX ON t (dept, age)`）を告げます。スキャンを発明することはありません。アドホック SQL、join、サブクエリ、`OR`、`GROUP BY` の類は `line:col` つきで拒否され、置き換えるレシピを指し示します。

端到端のウォークスルー——実物の users/orders/order_items スキーマをコンパイルし、適用し、クエリするまで——は[スキーマ移植のレシピ](../cookbook.md#22-porting-a-pgmysql-schema)です。

## 組み込み

型付き API、同じコンパイル。プロセス内ではテキスト文法は不要です。宣言型——`TableSpec`、`TableIndex`、`OrderPath`——はファサードが再エクスポートしています（4.1）。すべて `kevy_embedded` から import してください——内部 crate からは決して。

```rust
use kevy_embedded::{TableEnsure, TableSpec};

match store.table_ensure(spec)? {    // 起動の動詞：検証・コンパイル・同期構築
    TableEnsure::Created => {}
    TableEnsure::Unchanged => {}     // 同一 spec の再起動では何もしない
}
let tables = store.table_list();
let report = store.table_verify_report(b"user")?;  // 名前つきの新鮮なカウンタ
assert_eq!(report.per_index[0].missing, 0);        //   + 抜き取り検査
store.table_drop(b"user")?;
```

ワイヤ形式（`db.cmd("TABLE.DECLARE", …)`）も使え、同一の共有文法でパースされます——サーバーと組み込みのバイト一致は、CI の dispatch oracle が固定しています。

## 性能

ゲートの締めつけと、その測定状態を率直に述べます。適合 / 一致 / 拒否 / index-only の表明は、このツリーで緑で走っています（`bench/tablegate.sh`）。**レイテンシとメモリの締めつけ**は `bench/capacity-envelope.sh` がフルスケールで測ります（1,000 万行、1 行約 1 KiB、3 GiB 予算、インデックス 2 本、8 shard）。2026-10-09 に kevy 7.6.0、Linux で実測：

- インデックス点参照 p99 **145 µs**（ターゲット ≤ 1 ms）
- FILTER+SORT+LIMIT-20 ページ p95 **188 µs**（ターゲット ≤ 5 ms）
- hydration ページ p95 **344 µs**（ターゲット ≤ 10 ms）、1 行につき位置指定読み取り 1 回（80,000 行で 80,000 回）、まとめて提出（500 ページ × 8 shard で 4,000 回の提出）
- コールドなハッシュ行全体の読み取り p99 **149 µs**（ターゲット ≤ 500 µs）
- ホットキーの p99 は単独で 75 µs、コールドの走査とインデックスのバックフィルを同時に走らせて 219 µs
- RSS のピークは 3,347,111,936 バイトで、全期間を通じて予算 × 1.05 = 3,382,286,745 バイト以内

素の `HSET` に対するインデックスの書き込みコストを測るゲートは現在ないので、このページはその数字を示しません。

書き込みコストは標準的なインデックス税です。コンパイルされたインデックス 1 本につき、合致する書き込みごとにフィールド読み取り 1 回とセグメント更新 1 回。空のカタログのコストは、取られない分岐 1 つです。

## 参照

- [indexes.md](indexes.md)——テーブルのコンパイル先であるインデックスエンジン。
- [relational-cli.md](relational-cli.md)——テーブルを扱う kevy-cli のツール。describe、クエリ、ダンプと復元、CSV、`sql run`。
- [tiering.md](tiering.md)——一緒に設計されたもう半分。インデックスはホット、行はコールド。
- [rds-workloads.md](rds-workloads.md)——SQL 語彙の完全な対応表(何がコンパイルでき、何がレシピで、何が拒否されるか)。
- [cookbook.md](cookbook.md)——複合順序とスキーマ移植のレシピ。
- [views.md](views.md)——同じインデックスの上の、名前つきの合成。
- [table-migration.md](table-migration.md)——手書きインデックスからの移行、8 つの教訓。
