//! Connection-URL parsing for kevy-resp-client and kevy-client-async.
//!
//! Accepts the TCP schemes `kevy://`, `redis://`, and `tcp://` (wire-
//! protocol identical — RESP over TCP), an optional `/N` db path on
//! the semantic schemes, and rejects TLS schemes (kevy has no TLS)
//! and userinfo (kevy has no AUTH). Tiny by design — a full URL crate
//! would be a crates.io dependency, against the 0-dep charter.

use std::io;

/// Parsed URL pieces — scheme validated, host/port resolved, optional
/// db index extracted.
///
/// ```
/// use kevy_resp_client::{ParsedUrl, RespClient};
///
/// let u = ParsedUrl::parse("redis://cache.internal:6380/0")?;
/// assert_eq!(u, ParsedUrl::parse("kevy://cache.internal:6380/0")?); // same shape
/// # let l = std::net::TcpListener::bind("127.0.0.1:0")?;
/// # let u = ParsedUrl::parse(&format!("tcp://127.0.0.1:{}", l.local_addr()?.port()))?;
/// let c = RespClient::connect(&u.host, u.port)?;
/// # Ok::<(), std::io::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct ParsedUrl {
    /// Hostname or IP literal.
    ///
    /// ```
    /// use kevy_resp_client::ParsedUrl;
    ///
    /// assert_eq!(ParsedUrl::parse("kevy://db.local:6004")?.host, "db.local");
    /// assert_eq!(ParsedUrl::parse("tcp://10.0.0.5")?.host, "10.0.0.5");
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub host: String,
    /// TCP port; defaults to 6379 (Redis convention) when the URL
    /// omits `:port`.
    ///
    /// ```
    /// use kevy_resp_client::ParsedUrl;
    ///
    /// assert_eq!(ParsedUrl::parse("kevy://db.local:6004")?.port, 6004);
    /// assert_eq!(ParsedUrl::parse("kevy://db.local")?.port, 6379);
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub port: u16,
    /// Optional db index from a `/N` path component. Only valid for
    /// `kevy://` and `redis://`; `tcp://` accepts but ignores a path.
    ///
    /// ```
    /// use kevy_resp_client::ParsedUrl;
    ///
    /// assert_eq!(ParsedUrl::parse("redis://db.local/3")?.db, Some(3));
    /// assert_eq!(ParsedUrl::parse("redis://db.local")?.db, None);
    /// assert_eq!(ParsedUrl::parse("tcp://db.local/3")?.db, None); // no SELECT on tcp://
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub db: Option<u32>,
}

impl ParsedUrl {
    /// Parse a TCP-style connection URL. See the module doc for the
    /// accepted shapes.
    ///
    /// ```
    /// let u = kevy_resp_client::ParsedUrl::parse("kevy://10.0.0.5:6004/2")?;
    /// assert_eq!((u.host.as_str(), u.port, u.db), ("10.0.0.5", 6004, Some(2)));
    /// # Ok::<(), std::io::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns `InvalidInput` when the URL has no `://`, an unknown scheme, an
    /// empty host, a port that is not a number up to 65535, or a `/db` path
    /// that is not a non-negative integer; `Unsupported` for `rediss://`, for
    /// `kevys://` (which [`SecureUrl::parse`](crate::SecureUrl::parse) reads)
    /// and for a `user:pass@` part.
    pub fn parse(url: &str) -> io::Result<ParsedUrl> {
        let (scheme, rest) = split_scheme(url)?;
        if rest.contains('@') {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "userinfo (user:pass@host) is unsupported — kevy has no AUTH",
            ));
        }
        let (authority, path) = match rest.split_once('/') {
            Some((auth, p)) => (auth, Some(p)),
            None => (rest, None),
        };
        let (host, port) = parse_authority(authority)?;
        let db = parse_db_path(scheme, path)?;
        Ok(ParsedUrl { host, port, db })
    }
}

/// Validate the URL scheme and return `(scheme, rest)` where `rest` is
/// everything past `://`. Rejects TLS schemes (kevy has no TLS) and
/// unknown schemes.
fn split_scheme(url: &str) -> io::Result<(&str, &str)> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "URL missing '://'"))?;
    match scheme {
        "kevy" | "redis" | "tcp" => Ok((scheme, rest)),
        "rediss" => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "rediss:// is unsupported: kevy has no TLS; put a TLS proxy in front, or use kevys:// for kevy's own encrypted port",
        )),
        "kevys" => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "kevys:// carries keys: parse it with SecureUrl::parse, or connect with RespClient::connect_url",
        )),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unknown URL scheme '{other}://'"),
        )),
    }
}

/// Parse `host[:port]` — defaulting to port 6379 (Redis convention)
/// when the colon is absent. Empty hosts are rejected.
fn parse_authority(authority: &str) -> io::Result<(String, u16)> {
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => {
            let port: u16 = p.parse().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, format!("bad port: {p}"))
            })?;
            (h.to_string(), port)
        }
        None => (authority.to_string(), 6379),
    };
    if host.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty host"));
    }
    Ok((host, port))
}

/// Optional DB index from the path component. `tcp://` is a raw-socket
/// URL that **ignores** any `/db` (no `SELECT`), per the client contract
/// (docs/client-contract.md §1.1); `kevy://` and `redis://` honour `/N`.
fn parse_db_path(scheme: &str, path: Option<&str>) -> io::Result<Option<u32>> {
    match path {
        None | Some("") => Ok(None),
        Some(_) if scheme == "tcp" => Ok(None),
        Some(p) => {
            let n: u32 = p.parse().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("bad db index: '{p}' (expected a non-negative integer)"),
                )
            })?;
            Ok(Some(n))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(u: &str) -> ParsedUrl {
        ParsedUrl::parse(u).unwrap_or_else(|e| panic!("{u}: {e}"))
    }

    #[test]
    fn kevy_redis_tcp_schemes_all_resolve() {
        for url in ["kevy://localhost:6379", "redis://localhost:6379", "tcp://localhost:6379"] {
            let p = parse(url);
            assert_eq!(p.host, "localhost");
            assert_eq!(p.port, 6379);
            assert_eq!(p.db, None);
        }
    }

    #[test]
    fn default_port_is_6379_when_omitted() {
        let p = parse("kevy://example.com");
        assert_eq!(p.host, "example.com");
        assert_eq!(p.port, 6379);
    }

    #[test]
    fn db_path_segment_parsed() {
        assert_eq!(parse("kevy://h:1/0").db, Some(0));
        assert_eq!(parse("redis://h:1/3").db, Some(3));
        assert_eq!(parse("kevy://h").db, None);
        assert_eq!(parse("kevy://h/").db, None);
    }

    #[test]
    fn tls_schemes_rejected() {
        let err = ParsedUrl::parse("rediss://h:6379").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        let err = ParsedUrl::parse("kevys://h:6379").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }

    #[test]
    fn auth_userinfo_rejected() {
        let err = ParsedUrl::parse("kevy://user:pass@h:6379").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }

    #[test]
    fn unknown_scheme_rejected() {
        let err = ParsedUrl::parse("memcached://h:11211").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn missing_scheme_rejected() {
        assert!(ParsedUrl::parse("localhost:6379").is_err());
    }

    #[test]
    fn tcp_with_path_ignored() {
        // tcp:// is the raw form: it accepts but IGNORES a /db (no SELECT),
        // per the client contract (docs/client-contract.md §1.1). db is None.
        let parsed = parse("tcp://h:6379/0");
        assert_eq!(parsed.db, None);
    }

    #[test]
    fn bad_port_rejected() {
        assert!(ParsedUrl::parse("kevy://h:notaport").is_err());
        assert!(ParsedUrl::parse("kevy://h:99999").is_err()); // > u16::MAX
    }

    #[test]
    fn bad_db_rejected() {
        assert!(ParsedUrl::parse("kevy://h/abc").is_err());
        assert!(ParsedUrl::parse("kevy://h/-1").is_err());
    }

    #[test]
    fn empty_host_rejected() {
        assert!(ParsedUrl::parse("kevy://:6379").is_err());
    }
}
