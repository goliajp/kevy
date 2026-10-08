//! Async cluster-aware client: one connection per shard, CRC16
//! routing per key. The string and key subset of `kevy_client::ClusterClient`;
//! no hash, list, set or sorted-set methods.
//!
//! Topology discovered once at connect via `CLUSTER SLOTS`; subsequent
//! key-routed commands go straight to the owner shard — `-MOVED` never
//! fires for correct routing.
//!
//! ```
//! # include!("doc_serve.rs");
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> std::io::Result<()> {
//! # let addr = serve(&[ONE_SHARD, ("SET user:1 ada", "+OK\r\n"), ("GET user:1", "$3\r\nada\r\n")]).await?;
//! use kevy_client_async::cluster::AsyncClusterClient;
//!
//! let mut c = AsyncClusterClient::connect("127.0.0.1", addr.port()).await?;
//! // every key goes straight to the shard that owns its slot
//! c.set(b"user:1", b"ada").await?;
//! assert_eq!(c.get(b"user:1").await?.as_deref(), Some(&b"ada"[..]));
//! # Ok(()) }
//! ```

use std::io;
use std::time::Duration;

use kevy_hash::key_hash_slot;
use kevy_resp::Reply;

use crate::cluster_topology::{build_topology, parse_cluster_slots};
use crate::codec::AsyncRespCodec;
use crate::reply::{string, unexpected, vec2, vec3};

use crate::conn::{DefaultTransport, connect_default};
use crate::{AsyncSecure, AsyncTransport};

/// One open connection per distinct shard node + a slot→shard table.
///
/// The transport defaults to the runtime's `TcpStream`;
/// [`Self::connect_secure_url`] gives one over [`AsyncSecure`] instead.
///
/// Every request method returns the I/O error of the shard connection that
/// carried the command (`UnexpectedEof` when it closes, `InvalidData` for a
/// malformed frame), and `Other` when the server answers with an error reply
/// or a reply of a shape the method does not expect; the message carries the
/// server's text or the shape. The crate-level error table lists the kinds.
///
/// ```
/// # include!("doc_serve.rs");
/// # #[tokio::main(flavor = "current_thread")] async fn main() -> std::io::Result<()> {
/// # let addr = serve(&[ONE_SHARD, ("INCR hits", ":1\r\n")]).await?;
/// use kevy_client_async::cluster::AsyncClusterClient;
///
/// let mut c = AsyncClusterClient::connect("127.0.0.1", addr.port()).await?;
/// assert_eq!(c.shard_count(), 1);
/// assert_eq!(c.incr(b"hits").await?, 1);
/// # Ok(()) }
/// ```
#[derive(Debug)]
pub struct AsyncClusterClient<T = DefaultTransport> {
    shards: Vec<AsyncRespCodec<T>>,
    slot_to_shard: Vec<u16>,
}

/// `CLUSTER SLOTS` from the seed: each shard's address and the slot table.
async fn topology<T: AsyncTransport>(
    seed: &mut AsyncRespCodec<T>,
) -> io::Result<(Vec<(String, u16)>, Vec<u16>)> {
    let reply = seed.request(&[b"CLUSTER".to_vec(), b"SLOTS".to_vec()]).await?;
    build_topology(&parse_cluster_slots(reply)?)
}

impl AsyncClusterClient {
    /// Connect via a seed node, discover topology, open one connection
    /// per shard.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")] async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[ONE_SHARD, ("PING", "+PONG\r\n")]).await?;
    /// # use kevy_client_async::cluster::AsyncClusterClient;
    /// let mut c = AsyncClusterClient::connect("127.0.0.1", addr.port()).await?;
    /// c.ping().await?; // any node of the cluster works as the seed
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the connect error for the seed or any shard, `InvalidData` for
    /// a `CLUSTER SLOTS` reply that is malformed or has no ranges, and the
    /// error of the request that fetches it.
    pub async fn connect(host: &str, port: u16) -> io::Result<Self> {
        let mut seed = AsyncRespCodec::new(connect_default(host, port).await?);
        let (nodes, slot_to_shard) = topology(&mut seed).await?;
        let mut shards = Vec::with_capacity(nodes.len());
        for (h, p) in &nodes {
            shards.push(AsyncRespCodec::new(connect_default(h, *p).await?));
        }
        Ok(Self { shards, slot_to_shard })
    }
}

impl AsyncClusterClient<AsyncSecure<DefaultTransport>> {
    /// [`AsyncClusterClient::connect`] through encrypted cluster ports:
    /// `kevys://host:port?server_key=<hex>[&client_key_file=<path>]` names
    /// one of them, and every shard is reached through the encrypted port
    /// the server advertises, with the same keys.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")] async fn main() -> std::io::Result<()> {
    /// # let (addr, key) = serve_secure(&[ONE_SHARD, ("PING", "+PONG\r\n")]).await?;
    /// use kevy_client_async::cluster::AsyncClusterClient;
    /// # let key = hex(&key);
    /// let url = format!("kevys://{addr}?server_key={key}");
    /// let mut c = AsyncClusterClient::connect_secure_url(&url).await?; // seed and shard sealed
    /// c.ping().await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// The errors of [`Self::connect`], plus those of
    /// [`SecureUrl::parse`](kevy_resp_client::SecureUrl::parse), reading the
    /// client key file, and each node's handshake.
    pub async fn connect_secure_url(url: &str) -> io::Result<Self> {
        let u = kevy_resp_client::SecureUrl::parse(url)?;
        let me = u.client_key_file.as_deref().map(kevy_resp_client::load_client_key).transpose()?;
        let dial = |h: String, p: u16| {
            let me = me.clone();
            async move {
                let tcp = connect_default(&h, p).await?;
                AsyncSecure::handshake(tcp, u.server_key, me.as_ref()).await
            }
        };
        let mut seed = AsyncRespCodec::new(dial(u.host.clone(), u.port).await?);
        let (nodes, slot_to_shard) = topology(&mut seed).await?;
        let mut shards = Vec::with_capacity(nodes.len());
        for (h, p) in nodes {
            shards.push(AsyncRespCodec::new(dial(h, p).await?));
        }
        Ok(Self { shards, slot_to_shard })
    }
}

impl<T: AsyncTransport> AsyncClusterClient<T> {
    /// Number of distinct shard nodes.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")] async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[ONE_SHARD]).await?;
    /// # use kevy_client_async::cluster::AsyncClusterClient;
    /// let mut c = AsyncClusterClient::connect("127.0.0.1", addr.port()).await?;
    /// assert_eq!(c.shard_count(), 1); // one node owns all 16384 slots
    /// # Ok(()) }
    /// ```
    pub fn shard_count(&self) -> usize {
        self.shards.len()
    }

    /// Route a single-key command to its owner shard.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")] async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[ONE_SHARD, ("OBJECT ENCODING k", "$6\r\nembstr\r\n")]).await?;
    /// # use kevy_client_async::cluster::AsyncClusterClient;
    /// let mut c = AsyncClusterClient::connect("127.0.0.1", addr.port()).await?;
    /// use kevy_resp::Reply;
    ///
    /// let argv = [b"OBJECT".to_vec(), b"ENCODING".to_vec(), b"k".to_vec()];
    /// let reply = c.request_keyed(b"k", &argv).await?; // sent to the owner of `k`
    /// assert_eq!(reply, Reply::Bulk(b"embstr".to_vec()));
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the I/O error of the owning shard's connection.
    pub async fn request_keyed(&mut self, key: &[u8], args: &[Vec<u8>]) -> io::Result<Reply> {
        let i = self.shard_for(key);
        self.shards[i].request(args).await
    }

    /// Keyless command — answered identically by any shard.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")] async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[ONE_SHARD, ("TIME", "*2\r\n$10\r\n1700000000\r\n$1\r\n0\r\n")]).await?;
    /// # use kevy_client_async::cluster::AsyncClusterClient;
    /// let mut c = AsyncClusterClient::connect("127.0.0.1", addr.port()).await?;
    /// use kevy_resp::Reply;
    ///
    /// let Reply::Array(parts) = c.request_unkeyed(&[b"TIME".to_vec()]).await? else { panic!() };
    /// assert_eq!(parts.len(), 2);
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the I/O error of the first shard's connection.
    pub async fn request_unkeyed(&mut self, args: &[Vec<u8>]) -> io::Result<Reply> {
        self.shards[0].request(args).await
    }

    fn shard_for(&self, key: &[u8]) -> usize {
        self.slot_to_shard[key_hash_slot(key) as usize] as usize
    }

    /// `PING`. Answered by any shard.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")] async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[ONE_SHARD, ("PING", "+PONG\r\n")]).await?;
    /// # use kevy_client_async::cluster::AsyncClusterClient;
    /// let mut c = AsyncClusterClient::connect("127.0.0.1", addr.port()).await?;
    /// c.ping().await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// The connection errors listed on [`AsyncClusterClient`], and `Other` for an error reply or a
    /// reply other than `PONG` or `OK`.
    pub async fn ping(&mut self) -> io::Result<()> {
        match self.request_unkeyed(&[b"PING".to_vec()]).await? {
            Reply::Simple(s) if s == b"PONG" || s == b"OK" => Ok(()),
            Reply::Error(e) => Err(io::Error::other(string(e))),
            other => Err(unexpected(other)),
        }
    }

    /// `PUBLISH channel message`. Returns subscriber count.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")] async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[ONE_SHARD, ("PUBLISH news hi", ":3\r\n")]).await?;
    /// # use kevy_client_async::cluster::AsyncClusterClient;
    /// let mut c = AsyncClusterClient::connect("127.0.0.1", addr.port()).await?;
    /// assert_eq!(c.publish(b"news", b"hi").await?, 3); // three subscribers
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// The connection errors listed on [`AsyncClusterClient`], and `Other` for an error reply or a
    /// reply other than a count.
    pub async fn publish(&mut self, channel: &[u8], message: &[u8]) -> io::Result<usize> {
        match self.request_unkeyed(&vec3(b"PUBLISH", channel, message)).await? {
            Reply::Int(n) if n >= 0 => Ok(n as usize),
            Reply::Error(e) => Err(io::Error::other(string(e))),
            other => Err(unexpected(other)),
        }
    }

    /// `SET key value`.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")] async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[ONE_SHARD, ("SET k v", "+OK\r\n")]).await?;
    /// # use kevy_client_async::cluster::AsyncClusterClient;
    /// let mut c = AsyncClusterClient::connect("127.0.0.1", addr.port()).await?;
    /// c.set(b"k", b"v").await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// The connection errors listed on [`AsyncClusterClient`], and `Other` for an error reply or a
    /// reply other than `OK`.
    pub async fn set(&mut self, key: &[u8], value: &[u8]) -> io::Result<()> {
        match self.request_keyed(key, &vec3(b"SET", key, value)).await? {
            Reply::Simple(s) if s == b"OK" => Ok(()),
            Reply::Error(e) => Err(io::Error::other(string(e))),
            other => Err(unexpected(other)),
        }
    }

    /// `SET key value PX ttl_ms`.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")] async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[ONE_SHARD, ("SET token abc PX 30000", "+OK\r\n")]).await?;
    /// # use kevy_client_async::cluster::AsyncClusterClient;
    /// let mut c = AsyncClusterClient::connect("127.0.0.1", addr.port()).await?;
    /// c.set_with_ttl(b"token", b"abc", std::time::Duration::from_secs(30)).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// The connection errors listed on [`AsyncClusterClient`], and `Other` for an error reply or a
    /// reply other than `OK`.
    pub async fn set_with_ttl(
        &mut self,
        key: &[u8],
        value: &[u8],
        ttl: Duration,
    ) -> io::Result<()> {
        let ms = ttl.as_millis().min(i64::MAX as u128) as i64;
        let args = vec![
            b"SET".to_vec(),
            key.to_vec(),
            value.to_vec(),
            b"PX".to_vec(),
            ms.to_string().into_bytes(),
        ];
        match self.request_keyed(key, &args).await? {
            Reply::Simple(s) if s == b"OK" => Ok(()),
            Reply::Error(e) => Err(io::Error::other(string(e))),
            other => Err(unexpected(other)),
        }
    }

    /// `GET key`.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")] async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[ONE_SHARD, ("GET k", "$1\r\nv\r\n"), ("GET missing", "$-1\r\n")]).await?;
    /// # use kevy_client_async::cluster::AsyncClusterClient;
    /// let mut c = AsyncClusterClient::connect("127.0.0.1", addr.port()).await?;
    /// assert_eq!(c.get(b"k").await?.as_deref(), Some(&b"v"[..]));
    /// assert_eq!(c.get(b"missing").await?, None);
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// The connection errors listed on [`AsyncClusterClient`], and `Other` for an error reply such
    /// as `WRONGTYPE`.
    pub async fn get(&mut self, key: &[u8]) -> io::Result<Option<Vec<u8>>> {
        match self.request_keyed(key, &vec2(b"GET", key)).await? {
            Reply::Bulk(v) => Ok(Some(v)),
            Reply::Nil => Ok(None),
            Reply::Error(e) => Err(io::Error::other(string(e))),
            other => Err(unexpected(other)),
        }
    }

    /// `INCR key`.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")] async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[ONE_SHARD, ("INCR hits", ":1\r\n"), ("INCR hits", ":2\r\n")]).await?;
    /// # use kevy_client_async::cluster::AsyncClusterClient;
    /// let mut c = AsyncClusterClient::connect("127.0.0.1", addr.port()).await?;
    /// assert_eq!(c.incr(b"hits").await?, 1);
    /// assert_eq!(c.incr(b"hits").await?, 2);
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// The connection errors listed on [`AsyncClusterClient`], and `Other` for an error reply, such
    /// as a value that is not an integer.
    pub async fn incr(&mut self, key: &[u8]) -> io::Result<i64> {
        match self.request_keyed(key, &vec2(b"INCR", key)).await? {
            Reply::Int(n) => Ok(n),
            Reply::Error(e) => Err(io::Error::other(string(e))),
            other => Err(unexpected(other)),
        }
    }

    /// `INCRBY key delta`.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")] async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[ONE_SHARD, ("INCRBY stock -3", ":7\r\n")]).await?;
    /// # use kevy_client_async::cluster::AsyncClusterClient;
    /// let mut c = AsyncClusterClient::connect("127.0.0.1", addr.port()).await?;
    /// assert_eq!(c.incr_by(b"stock", -3).await?, 7);
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// The connection errors listed on [`AsyncClusterClient`], and `Other` for an error reply, such
    /// as a value that is not an integer.
    pub async fn incr_by(&mut self, key: &[u8], delta: i64) -> io::Result<i64> {
        let args = vec![b"INCRBY".to_vec(), key.to_vec(), delta.to_string().into_bytes()];
        match self.request_keyed(key, &args).await? {
            Reply::Int(n) => Ok(n),
            Reply::Error(e) => Err(io::Error::other(string(e))),
            other => Err(unexpected(other)),
        }
    }
}
