# kevy-client-async

The async mirror of [`kevy-client`](https://crates.io/crates/kevy-client).
The command methods mirror the blocking client 1:1, each one awaited.
It talks to a server only: the in-process `mem://` and `file://`
backends of the blocking client are not available here.

```rust
use kevy_client_async::AsyncConnection;

# include!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/doc_serve.rs"));
# #[tokio::main(flavor = "current_thread")]
# async fn main() -> std::io::Result<()> {
# let addr = serve(&[("SET k v", "+OK\r\n"), ("GET k", "$1\r\nv\r\n")]).await?;
let mut conn = AsyncConnection::connect(&format!("tcp://{addr}")).await?;
conn.set(b"k", b"v").await?;
let v = conn.get(b"k").await?;
assert_eq!(v.as_deref(), Some(&b"v"[..]));
# Ok(())
# }
```

## Install

`tokio` is the default runtime feature:

```toml
[dependencies]
kevy-client-async = "7"
```

For `smol` or `async-std`, turn the default off and name that runtime:

```toml
[dependencies]
kevy-client-async = { version = "7", default-features = false, features = ["smol"] }
```

Exactly one runtime feature must be on. With none (default features
off and no runtime named) or with two, the crate stops the build with a
`compile_error!`.

## Pipeline

Collapse N commands into one TCP round-trip:

```rust
use kevy_client_async::AsyncConnection;
use kevy_resp::Reply;

# include!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/doc_serve.rs"));
# #[tokio::main(flavor = "current_thread")]
# async fn main() -> std::io::Result<()> {
# let addr = serve(&[
#     ("SET a 1", "+OK\r\n"),
#     ("GET a", "$1\r\n1\r\n"),
#     ("INCR hits", ":1\r\n"),
# ]).await?;
let mut conn = AsyncConnection::connect(&format!("tcp://{addr}")).await?;
let replies = conn.pipeline()
    .set(b"a", b"1")
    .get(b"a")
    .incr(b"hits")
    .run(&mut conn).await?;
assert_eq!(replies, [Reply::Simple(b"OK".to_vec()), Reply::Bulk(b"1".to_vec()), Reply::Int(1)]);
# Ok(())
# }
```

## URL backends

`AsyncConnection::connect` accepts `kevy://host:port[/db]`,
`redis://host:port[/db]` and `tcp://host:port`; a `/db` suffix runs
`SELECT` before the connection is returned. `connect_secure_url` takes
`kevys://host[:port][/db]?server_key=<hex>[&client_key_file=<path>]` for
the server's encrypted client port. `mem://` and `file://` return an
`Unsupported` error. See the [`kevy-client`
README](https://crates.io/crates/kevy-client) for the per-URL
semantics table.

## Why this is a separate crate

The kevy server, the blocking client and the embedded library are pure
Rust with no third-party dependencies. An async client needs an async
runtime, and there is no `std`-only one, so this crate is the one that
pulls in `tokio`, `smol` or `async-std`, each behind its own feature.
You get it only by adding `kevy-client-async` to your `Cargo.toml`; no
other kevy crate depends on it.

## License

MIT OR Apache-2.0, at your option.
