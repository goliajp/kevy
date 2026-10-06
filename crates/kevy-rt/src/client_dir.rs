//! Who each client connection is, readable from every shard: the address
//! and name a slow command's log entry carries, whichever shard ran it.
//! Written on connect, close and rename; read only when a slow command is
//! logged. Split by connection id so shards accepting at once rarely
//! share a lock.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

const STRIPES: usize = 64;

/// Whether a client may take `name`: Redis allows only the printable
/// ASCII bytes `!` to `~`, so a `CLIENT LIST` row stays unambiguous; an
/// empty name clears the name.
///
/// ```
/// assert!(kevy_rt::client_name_ok(b"worker-1"));
/// assert!(kevy_rt::client_name_ok(b""));
/// assert!(!kevy_rt::client_name_ok(b"a b"));
/// assert!(!kevy_rt::client_name_ok("café".as_bytes()));
/// ```
pub fn client_name_ok(name: &[u8]) -> bool {
    name.iter().all(|b| (b'!'..=b'~').contains(b))
}

#[derive(Clone, Default)]
pub(crate) struct ClientTag {
    pub(crate) addr: Vec<u8>,
    pub(crate) name: Vec<u8>,
}

pub(crate) struct ClientDirectory {
    stripes: Box<[Mutex<HashMap<u64, ClientTag>>]>,
    /// Client connections admitted and not yet closed, every shard's.
    admitted: AtomicUsize,
}

impl ClientDirectory {
    pub(crate) fn new() -> Self {
        Self {
            stripes: (0..STRIPES).map(|_| Mutex::default()).collect(),
            admitted: AtomicUsize::new(0),
        }
    }

    /// Take a place for one more client connection, unless `max` (0 for
    /// no limit) are already open across the shards. A place taken is
    /// handed back by [`Self::close`], or by [`Self::give_back`] when the
    /// connection never opens.
    pub(crate) fn admit(&self, max: usize) -> bool {
        let before = self.admitted.fetch_add(1, Ordering::AcqRel);
        if max != 0 && before >= max {
            self.admitted.fetch_sub(1, Ordering::AcqRel);
            return false;
        }
        true
    }

    pub(crate) fn give_back(&self) {
        self.admitted.fetch_sub(1, Ordering::AcqRel);
    }

    fn stripe(&self, id: u64) -> std::sync::MutexGuard<'_, HashMap<u64, ClientTag>> {
        self.stripes[(id % STRIPES as u64) as usize]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A connection opened from `peer`.
    pub(crate) fn open(&self, id: u64, peer: (std::net::Ipv4Addr, u16)) {
        let addr = format!("{}:{}", peer.0, peer.1).into_bytes();
        self.stripe(id).insert(id, ClientTag { addr, name: Vec::new() });
    }

    /// The connection's name changed (CLIENT SETNAME, HELLO SETNAME, RESET).
    pub(crate) fn rename(&self, id: u64, name: &[u8]) {
        if let Some(tag) = self.stripe(id).get_mut(&id) {
            tag.name.clear();
            tag.name.extend_from_slice(name);
        }
    }

    /// The connection closed: its tag goes and its place is handed back.
    pub(crate) fn close(&self, id: u64) {
        if self.stripe(id).remove(&id).is_some() {
            self.give_back();
        }
    }

    /// The connection's address and name, empty when it is gone or is
    /// not a client.
    pub(crate) fn tag(&self, id: u64) -> ClientTag {
        self.stripe(id).get(&id).cloned().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::ClientDirectory;

    #[test]
    fn a_tag_lives_from_open_to_close_and_follows_renames() {
        let d = ClientDirectory::new();
        d.open(70, (std::net::Ipv4Addr::LOCALHOST, 5000));
        d.rename(70, b"worker");
        let t = d.tag(70);
        assert_eq!(
            (t.addr.as_slice(), t.name.as_slice()),
            (&b"127.0.0.1:5000"[..], &b"worker"[..])
        );
        d.close(70);
        assert!(d.tag(70).addr.is_empty());
        d.rename(6, b"never opened");
        assert!(d.tag(6).name.is_empty());
    }

    #[test]
    fn places_are_taken_up_to_the_limit_and_handed_back_on_close() {
        let d = ClientDirectory::new();
        assert!(d.admit(2) && d.admit(2));
        assert!(!d.admit(2), "a third client past maxclients 2");
        d.open(1, (std::net::Ipv4Addr::LOCALHOST, 1));
        d.close(1);
        assert!(d.admit(2), "the closed client's place");
        d.close(99);
        assert!(!d.admit(2), "closing a client never opened hands back nothing");
        assert!(d.admit(0), "0 is no limit");
    }
}
