# 在你的语言里使用 kevy

到达引擎有两条路，选哪条决定了这一页其余的一切。

**走网络。** kevy 的服务端说 RESP，所以你的语言里已有的 Redis 客户端不用改
就能连上 —— 我们这边没有东西需要你安装。那是[把你的 Redis 客户端指过来](../clients.md)，
对大多数服务来说就是正确答案。

**放进你的进程。** 同一个引擎编译成带 C ABI 的库，下面这些绑定包裹的就是它：
无服务端、无套接字，数据文件相同。这一页讲的是它。

## 已发布什么，在哪里

每次发版都会把下表里的每个包发布到各自的包管理器。

| 语言 | 安装 | 版本 |
|---|---|---|
| Rust | `cargo add kevy-embedded` | 7.6.0 |
| Python | `pip install kevy` | 7.6.0 |
| Go | `go get github.com/goliajp/kevy-go/v7` | 7.6.0 |
| Java | Maven Central 上的 `jp.golia:kevy` | 7.6.0 |
| Node / TypeScript | `npm i @goliapkg/kevy-ts` | 7.6.0 |
| 浏览器（wasm） | `npm i @goliapkg/kevy` | 7.6.0 |
| Flutter | `flutter pub add flutter_kevy` | 7.6.0 |
| C# / .NET | `dotnet add package kevy` | 7.6.0 |
| React Native（Expo） | `npx expo install expo-kevy` | 7.6.0 |
| React Native（Nitro） | `npm i react-native-kevy-nitro` | 7.6.0 |
| Electron | `npm i @goliapkg/kevy-electron` | 7.6.0 |

```xml
<!-- Java，写在 pom.xml 里 -->
<dependency>
  <groupId>jp.golia</groupId><artifactId>kevy</artifactId><version>7.6.0</version>
</dependency>
```

**Swift** 通过 SwiftPM 从仓库的发版 tag 引用，**Kotlin** 直接用 Java 包
（`jp.golia:kevy`）；这两种绑定都在
[`bindings/`](https://github.com/goliajp/kevy/tree/develop/bindings) 里。

## 发布出去的包里带什么

多数情况下**不带引擎** —— 这是有意的。

引擎是分平台的原生库。Python wheel、Go module、.NET 包所走的分发渠道发的是
源码或托管代码，要它们为每个平台、每个版本永久携带几十 MB 是不合适的。所以
发布的是"到处都能用"的那一半：

- **Python、Go 和 .NET** 发的是 RESP 客户端。它只依赖标准库，语言支持的平台
  它都支持。在 Python 和 Go 里，`mem://` 与 `file://` 会抛出一个指明去哪拿
  引擎的错误。
- **Java、Node、浏览器和 Flutter** 带引擎，因为它们的打包格式本来就是为此
  设计的（带 JNI 库的 jar、带 `.node` 插件的 npm 包、wasm 模块、带
  xcframework 与 jniLibs 的 pub 包）。React Native 的包带着 iOS 和 Android
  上预先构建好的引擎；Electron 包依赖 Node 包，引擎在 Node 包里。

引擎不在包里的地方，它离你只有一条命令：

```bash
git clone https://github.com/goliajp/kevy
cd kevy && cargo build --release -p kevy-ffi
```

然后要么放在绑定会去找的位置，要么用 `KEVY_FFI_LIB` 指过去。

## 同一个库，四种语言

```python
# Python —— pip install kevy
import kevy
db = kevy.connect("file:///var/lib/app")     # 或 kevy://host:6379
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

它们是同一个引擎、同一批文件。Python 绑定写出的库，Go 绑定能打开，服务端也能。

## 该选哪一个

**已经在跟 Redis 说话的服务**一个绑定都不需要 —— 把现有客户端指向 kevy
服务端，代码原样保留。

**自己拥有数据的应用** —— 桌面端、移动端、CLI、agent —— 要的是嵌入形态。
没有进程要跑，没有端口要占，数据就是一个你可以直接拷走的目录。

**介于两者之间的** —— 想要一个背后有真数据结构的本地缓存的服务，或者必须在
网络断开时继续工作的边缘进程 —— 可以嵌入引擎并从中心节点复制。见
[复制](replication.md)。
