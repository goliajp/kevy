# 各言語から kevy を使う

エンジンへの到達経路は二つあり、どちらを選ぶかでこのページの残りが決まります。

**ネットワーク越しに。** kevy のサーバーは RESP を話すので、その言語に既にある
Redis クライアントがそのまま接続できます——こちら側にインストールするものは
ありません。それが[お使いの Redis クライアントを向ける](../clients.md)であり、
たいていのサービスにとってはそれが正解です。

**プロセスの中に。** 同じエンジンが C ABI を持つライブラリになり、以下の
バインディングはそれを包んでいます。サーバーもソケットも不要で、データ
ファイルは同一。このページはその話です。

## 何がどこに公開されているか

リリースのたびに、以下のパッケージはすべてそれぞれのレジストリに公開されます。

| 言語 | インストール | バージョン |
|---|---|---|
| Rust | `cargo add kevy-embedded` | 7.0.0 |
| Python | `pip install kevy` | 7.0.0 |
| Go | `go get github.com/goliajp/kevy-go/v7` | 7.0.0 |
| Java | Maven Central の `jp.golia:kevy` | 7.0.0 |
| Node / TypeScript | `npm i @goliapkg/kevy-ts` | 7.0.0 |
| ブラウザ（wasm） | `npm i @goliapkg/kevy` | 7.0.0 |
| Flutter | `flutter pub add flutter_kevy` | 7.0.0 |
| C# / .NET | `dotnet add package kevy` | 7.0.0 |
| React Native（Expo） | `npx expo install expo-kevy` | 7.0.0 |
| React Native（Nitro） | `npm i react-native-kevy-nitro` | 7.0.0 |
| Electron | `npm i @goliapkg/kevy-electron` | 7.0.0 |

```xml
<!-- Java、pom.xml に -->
<dependency>
  <groupId>jp.golia</groupId><artifactId>kevy</artifactId><version>7.0.0</version>
</dependency>
```

**Swift** はリポジトリのリリースタグから SwiftPM で取り込み、**Kotlin** は
Java パッケージ（`jp.golia:kevy`）をそのまま使います。どちらのバインディングも
[`bindings/`](https://github.com/goliajp/kevy/tree/develop/bindings) にあります。

## 公開パッケージが持っているもの

多くの場合、**エンジンは入っていません**——これは意図的です。

エンジンはプラットフォームごとのネイティブライブラリです。Python の wheel、
Go の module、.NET のパッケージが通る配布経路はソースやマネージドコードを
運ぶもので、プラットフォームごと・バージョンごとに数十 MB を永久に抱えさせる
のは筋が通りません。そこで公開するのは「どこでも動く側」です。

- **Python と Go と .NET** は RESP クライアントを公開します。標準ライブラリ以外に
  依存がなく、その言語が動く場所すべてで動きます。Python と Go では、
  `mem://` と `file://` はエンジンの入手先を示すエラーを返します。
- **Java・Node・ブラウザ・Flutter** はエンジンを同梱します。これらの
  パッケージ形式はもともとそのために作られているからです（JNI ライブラリを
  含む jar、`.node` アドオンを含む npm パッケージ、wasm モジュール、
  xcframework と jniLibs を含む pub パッケージ）。React Native のパッケージは
  iOS と Android 向けのビルド済みエンジンを同梱し、Electron のパッケージは
  エンジンを同梱する Node パッケージに依存します。

エンジンが同梱されていない場合でも、コマンド一つの距離です。

```bash
git clone https://github.com/goliajp/kevy
cd kevy && cargo build --release -p kevy-ffi
```

あとはバインディングが探す場所に置くか、`KEVY_FFI_LIB` で指すだけです。

## 同じストアを、四つの言語から

```python
# Python —— pip install kevy
import kevy
db = kevy.connect("file:///var/lib/app")     # または kevy://host:6379
db.set(b"user:1", b"alice")
db.get(b"user:1")                            # b"alice"
```

```go
// Go —— go get github.com/goliajp/kevy-go/v7
import kevy "github.com/goliajp/kevy-go/v7"

c, _ := kevy.Connect("kevy://127.0.0.1:6379")
c.Set(ctx, []byte("user:1"), []byte("alice"))
```

```java
// Java —— jp.golia:kevy
try (KevyClient c = KevyClient.connect("file:///var/lib/app")) {
    c.set("user:1", "alice");
    c.get("user:1");
}
```

```dart
// Flutter —— flutter pub add flutter_kevy
final db = KevyDb.open('/data/app');
db.set('user:1', utf8.encode('alice') as Uint8List);
db.getText('user:1');                        // alice
```

いずれも同じエンジン、同じファイルです。Python バインディングが書いたストアは
Go バインディングで開けますし、サーバーでも開けます。

## どれを選ぶか

**すでに Redis と話しているサービス**にはバインディングは不要です。既存の
クライアントを kevy サーバーに向けるだけで、コードはそのままです。

**自分のデータを自分で持つアプリケーション**——デスクトップ、モバイル、CLI、
エージェント——には組み込み形態が向きます。動かすプロセスも占有するポートも
なく、データはそのままコピーできるディレクトリです。

**その中間**——背後に本物のデータ構造を持つローカルキャッシュが欲しい
サービスや、ネットワークが切れても動き続ける必要があるエッジプロセス——は、
エンジンを組み込んで中央から複製できます。[レプリケーション](replication.md)
を参照してください。
