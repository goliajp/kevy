//! URL parsing + process-local embed-Store registry.
//!
//! Two opens with the same `mem://<name>` or `file:///path` URL share
//! the same backing [`kevy_embedded::Store`] — that's what makes embedded
//! pub/sub work end-to-end: the publisher's `Connection` and the
//! consumer's `Subscriber`, opened with the same URL, find the same bus.
//! Anonymous `mem://` (no name) skips the registry and stays per-call
//! isolated.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use kevy_embedded::{Config, KevyError, Store, WeakStore};

/// What [`parse_url`] resolves an input to.
#[derive(Debug, Clone)]
pub(crate) enum Target {
    /// `mem://` — anonymous, fresh `Store` each open, never shared.
    EmbedMemoryAnonymous,
    /// `mem://<name>` — shared by `<name>` across this process.
    EmbedMemoryNamed(String),
    /// `file:///abs/path` / `file://./rel/path` — shared by canonical path
    /// across this process; also persists to disk (snapshot + AOF).
    EmbedPersist(PathBuf),
    /// `kevy://…` / `redis://…` / `tcp://…` — delegate to RespClient.
    Remote(String),
}

pub(crate) fn parse_url(url: &str) -> Result<Target, KevyError> {
    let (scheme, rest) =
        url.split_once("://").ok_or_else(|| KevyError::InvalidInput("URL missing '://'".into()))?;
    match scheme {
        "mem" => Ok(if rest.is_empty() {
            Target::EmbedMemoryAnonymous
        } else {
            Target::EmbedMemoryNamed(rest.to_string())
        }),
        "file" => {
            if rest.is_empty() {
                return Err(KevyError::InvalidInput(
                    "file:// URL must include a path (e.g. `file:///var/lib/myapp`)".into(),
                ));
            }
            Ok(Target::EmbedPersist(PathBuf::from(rest)))
        }
        "kevy" | "redis" | "tcp" | "kevys" => Ok(Target::Remote(url.to_string())),
        "rediss" => Err(KevyError::Unsupported(
            "rediss:// is unsupported: kevy has no TLS; put a TLS proxy in front, or use kevys:// for kevy's own encrypted port".into(),
        )),
        other => Err(KevyError::InvalidInput(format!("unknown URL scheme '{other}://'"))),
    }
}

/// One registry entry: the weak handle of the store opened for a URL. Its
/// own lock serializes the opens of that URL, so two first opens racing on
/// one name build one store, while opens of other names (a `file://` open
/// replays its AOF) are not held up.
type Slot = Arc<Mutex<Option<WeakStore>>>;

/// Process-local URL → [`Slot`] map. Entries auto-evict when their last
/// strong handle drops (the next `open` for that URL gets a fresh Store).
fn embed_registry() -> &'static Mutex<HashMap<String, Slot>> {
    static REG: OnceLock<Mutex<HashMap<String, Slot>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

// both maps only ever hold weak handles written after a successful open, so
// a panic while one was locked leaves nothing half-written
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// a data dir is keyed by its canonical path, so `./d`, `d/` and a symlink
// to it find the store that already holds the dir's lock; the open creates
// the dir anyway, and canonicalizing needs it to exist
fn registry_key(target: &Target) -> Result<Option<String>, KevyError> {
    Ok(match target {
        Target::EmbedMemoryAnonymous | Target::Remote(_) => None,
        Target::EmbedMemoryNamed(name) => Some(format!("mem://{name}")),
        Target::EmbedPersist(path) => {
            std::fs::create_dir_all(path)?;
            Some(format!("file://{}", std::fs::canonicalize(path)?.display()))
        }
    })
}

/// Resolve `target` to a `Store`. Anonymous `mem://` always gets a fresh
/// Store; named / persist targets return the live one when present.
pub(crate) fn resolve_store(target: &Target) -> Result<Store, KevyError> {
    let Some(key) = registry_key(target)? else {
        return open_store(target);
    };
    let slot = {
        let mut r = lock(embed_registry());
        // a slot cloned out by another open is in use even while still empty;
        // clones are only taken under this lock, so a count of one is final
        r.retain(|_, s| {
            Arc::strong_count(s) > 1 || lock(s).as_ref().is_some_and(|w| w.upgrade().is_some())
        });
        Arc::clone(r.entry(key).or_default())
    };
    let mut held = lock(&slot);
    if let Some(store) = held.as_ref().and_then(WeakStore::upgrade) {
        return Ok(store);
    }
    let store = open_store(target)?;
    *held = Some(store.downgrade());
    Ok(store)
}

fn open_store(target: &Target) -> Result<Store, KevyError> {
    match target {
        Target::EmbedMemoryAnonymous | Target::EmbedMemoryNamed(_) => {
            Store::open(Config::default())
        }
        Target::EmbedPersist(path) => Store::open(Config::default().with_persist(path)),
        Target::Remote(_) => {
            Err(KevyError::InvalidInput("resolve_store called on a Remote target".into()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_mem_url() {
        assert!(matches!(parse_url("mem://").unwrap(), Target::EmbedMemoryAnonymous));
        match parse_url("mem://my-bus").unwrap() {
            Target::EmbedMemoryNamed(n) => assert_eq!(n, "my-bus"),
            other => panic!("expected EmbedMemoryNamed, got {other:?}"),
        }
    }

    #[test]
    fn parse_file_url() {
        match parse_url("file:///var/lib/myapp").unwrap() {
            Target::EmbedPersist(p) => assert_eq!(p, PathBuf::from("/var/lib/myapp")),
            _ => panic!("wrong variant"),
        }
        match parse_url("file://./data").unwrap() {
            Target::EmbedPersist(p) => assert_eq!(p, PathBuf::from("./data")),
            _ => panic!("wrong variant"),
        }
        assert!(parse_url("file://").is_err());
    }

    #[test]
    fn parse_remote_urls_delegate() {
        for url in
            ["kevy://h:6379", "redis://h:6379/0", "tcp://h:6379", "kevys://h:6404?server_key=ab"]
        {
            match parse_url(url).unwrap() {
                Target::Remote(u) => assert_eq!(u, url),
                _ => panic!("wrong variant"),
            }
        }
    }

    #[test]
    fn parse_tls_rejected() {
        assert!(matches!(parse_url("rediss://h:6379").unwrap_err(), KevyError::Unsupported(_)));
    }

    #[test]
    fn parse_unknown_scheme_rejected() {
        assert!(matches!(
            parse_url("memcached://h:11211").unwrap_err(),
            KevyError::InvalidInput(_)
        ));
    }
}
