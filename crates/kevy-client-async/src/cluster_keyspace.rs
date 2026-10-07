//! [`AsyncClusterClient`]'s keyspace and server-wide commands: TTLs, DEL,
//! EXISTS, DBSIZE and FLUSHALL.

use std::io;
use std::time::Duration;

use kevy_resp::Reply;

use crate::AsyncTransport;
use crate::cluster::AsyncClusterClient;
use crate::reply::{string, unexpected, vec2};

impl<T: AsyncTransport> AsyncClusterClient<T> {
    /// `PEXPIRE key ttl_ms`.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")] async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[ONE_SHARD, ("PEXPIRE session 1500", ":1\r\n")]).await?;
    /// # use kevy_client_async::cluster::AsyncClusterClient;
    /// let mut c = AsyncClusterClient::connect("127.0.0.1", addr.port()).await?;
    /// assert!(c.expire(b"session", std::time::Duration::from_millis(1500)).await?);
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// The connection errors listed on [`AsyncClusterClient`], and `Other` for an error reply or a
    /// reply other than 0 or 1.
    pub async fn expire(&mut self, key: &[u8], ttl: Duration) -> io::Result<bool> {
        let ms = ttl.as_millis().min(i64::MAX as u128) as i64;
        let args = vec![b"PEXPIRE".to_vec(), key.to_vec(), ms.to_string().into_bytes()];
        match self.request_keyed(key, &args).await? {
            Reply::Int(1) => Ok(true),
            Reply::Int(0) => Ok(false),
            Reply::Error(e) => Err(io::Error::other(string(e))),
            other => Err(unexpected(other)),
        }
    }

    /// `PERSIST key`.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")] async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[ONE_SHARD, ("PERSIST session", ":1\r\n")]).await?;
    /// # use kevy_client_async::cluster::AsyncClusterClient;
    /// let mut c = AsyncClusterClient::connect("127.0.0.1", addr.port()).await?;
    /// assert!(c.persist(b"session").await?); // the TTL is gone
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// The connection errors listed on [`AsyncClusterClient`], and `Other` for an error reply or a
    /// reply other than 0 or 1.
    pub async fn persist(&mut self, key: &[u8]) -> io::Result<bool> {
        match self.request_keyed(key, &vec2(b"PERSIST", key)).await? {
            Reply::Int(1) => Ok(true),
            Reply::Int(0) => Ok(false),
            Reply::Error(e) => Err(io::Error::other(string(e))),
            other => Err(unexpected(other)),
        }
    }

    /// `PTTL key`.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")] async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[ONE_SHARD, ("PTTL session", ":1200\r\n"), ("PTTL missing", ":-2\r\n")]).await?;
    /// # use kevy_client_async::cluster::AsyncClusterClient;
    /// let mut c = AsyncClusterClient::connect("127.0.0.1", addr.port()).await?;
    /// assert_eq!(c.ttl_ms(b"session").await?, 1200);
    /// assert_eq!(c.ttl_ms(b"missing").await?, -2); // no key
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// The connection errors listed on [`AsyncClusterClient`], and `Other` for an error reply or a
    /// reply other than an integer.
    pub async fn ttl_ms(&mut self, key: &[u8]) -> io::Result<i64> {
        match self.request_keyed(key, &vec2(b"PTTL", key)).await? {
            Reply::Int(n) => Ok(n),
            Reply::Error(e) => Err(io::Error::other(string(e))),
            other => Err(unexpected(other)),
        }
    }

    /// `DEL key [key ...]` — routed per key, summed.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")] async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[ONE_SHARD, ("DEL a", ":1\r\n"), ("DEL b", ":0\r\n")]).await?;
    /// # use kevy_client_async::cluster::AsyncClusterClient;
    /// let mut c = AsyncClusterClient::connect("127.0.0.1", addr.port()).await?;
    /// assert_eq!(c.del(&[b"a", b"b"]).await?, 1); // one DEL per key; only `a` existed
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// The connection errors listed on [`AsyncClusterClient`], and `Other` for the first key whose
    /// reply is an error or not a count; keys deleted before it stay deleted.
    pub async fn del(&mut self, keys: &[&[u8]]) -> io::Result<usize> {
        let mut removed = 0;
        for k in keys {
            match self.request_keyed(k, &vec2(b"DEL", k)).await? {
                Reply::Int(n) if n >= 0 => removed += n as usize,
                Reply::Error(e) => return Err(io::Error::other(string(e))),
                other => return Err(unexpected(other)),
            }
        }
        Ok(removed)
    }

    /// `EXISTS key [key ...]` — routed per key, summed.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")] async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[ONE_SHARD, ("EXISTS a", ":1\r\n"), ("EXISTS b", ":1\r\n")]).await?;
    /// # use kevy_client_async::cluster::AsyncClusterClient;
    /// let mut c = AsyncClusterClient::connect("127.0.0.1", addr.port()).await?;
    /// assert_eq!(c.exists(&[b"a", b"b"]).await?, 2);
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// The connection errors listed on [`AsyncClusterClient`], and `Other` for the first key whose
    /// reply is an error or not a count.
    pub async fn exists(&mut self, keys: &[&[u8]]) -> io::Result<usize> {
        let mut count = 0;
        for k in keys {
            match self.request_keyed(k, &vec2(b"EXISTS", k)).await? {
                Reply::Int(n) if n >= 0 => count += n as usize,
                Reply::Error(e) => return Err(io::Error::other(string(e))),
                other => return Err(unexpected(other)),
            }
        }
        Ok(count)
    }

    /// `DBSIZE` — cluster-wide total (server fans out internally).
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")] async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[ONE_SHARD, ("DBSIZE", ":42\r\n")]).await?;
    /// # use kevy_client_async::cluster::AsyncClusterClient;
    /// let mut c = AsyncClusterClient::connect("127.0.0.1", addr.port()).await?;
    /// assert_eq!(c.dbsize().await?, 42);
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// The connection errors listed on [`AsyncClusterClient`], and `Other` for an error reply or a
    /// reply other than a count.
    pub async fn dbsize(&mut self) -> io::Result<usize> {
        match self.request_unkeyed(&[b"DBSIZE".to_vec()]).await? {
            Reply::Int(n) if n >= 0 => Ok(n as usize),
            Reply::Error(e) => Err(io::Error::other(string(e))),
            other => Err(unexpected(other)),
        }
    }

    /// `FLUSHALL` — clears every shard.
    ///
    /// ```
    /// # include!("doc_serve.rs");
    /// # #[tokio::main(flavor = "current_thread")] async fn main() -> std::io::Result<()> {
    /// # let addr = serve(&[ONE_SHARD, ("FLUSHALL", "+OK\r\n"), ("DBSIZE", ":0\r\n")]).await?;
    /// # use kevy_client_async::cluster::AsyncClusterClient;
    /// let mut c = AsyncClusterClient::connect("127.0.0.1", addr.port()).await?;
    /// c.flushall().await?;
    /// assert_eq!(c.dbsize().await?, 0);
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// The connection errors listed on [`AsyncClusterClient`], and `Other` for an error reply or a
    /// reply other than `OK`.
    pub async fn flushall(&mut self) -> io::Result<()> {
        match self.request_unkeyed(&[b"FLUSHALL".to_vec()]).await? {
            Reply::Simple(s) if s == b"OK" => Ok(()),
            Reply::Error(e) => Err(io::Error::other(string(e))),
            other => Err(unexpected(other)),
        }
    }
}
