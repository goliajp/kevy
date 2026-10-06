//! Connection-lifecycle helpers split out of [`crate::shard`] so that
//! file stays under the 500-LOC project ceiling. Still the same
//! `impl Shard` — same private state, called from `run()` and the
//! conn-close paths in [`crate::inbox`].

// Wakes and poller edits are advisory: a wake that does not land
// delays the work to the next natural wakeup, and deleting an fd
// the poller has already dropped reports what was wanted. Socket
// options shape latency, not correctness.
#![expect(clippy::let_underscore_must_use, reason = "a missed wake costs a tick, not a result")]

use std::io;

use crate::Commands;
use crate::conn::Conn;
use crate::shard::Shard;

/// Which listener an accept came from. Three listeners share one
/// connection-setup body, and a boolean cannot carry three.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Accepted {
    /// The shared compat listener every client reaches.
    Compat,
    /// The per-shard cluster listener (conns marked for `-MOVED`).
    Cluster,
    /// The unix-domain listener, which lives on shard 0 only.
    Unix,
}

impl<C: Commands> Shard<C> {
    /// The socket a given accept event came from, if this shard holds
    /// one — off-accept-set shards have no compat listener, cluster mode
    /// may be off, and only shard 0 ever holds the unix listener.
    fn listener_for(&self, from: Accepted) -> Option<&kevy_sys::Socket> {
        match from {
            Accepted::Compat => self.listener.as_ref(),
            Accepted::Cluster => self.cluster_listener.as_ref(),
            Accepted::Unix => self.unix_listener.as_ref(),
        }
    }

    /// Drain one listener's accept queue.
    ///
    /// The selector is an enum rather than the `cluster: bool` it used to
    /// be: there are three listeners now, and the unix one arrived after
    /// the boolean did — which is how it ended up bound but never
    /// accepted on this reactor for a whole release.
    pub(crate) fn accept_ready(&mut self, from: Accepted) -> io::Result<()> {
        let cluster = from == Accepted::Cluster;
        loop {
            let Some(listener) = self.listener_for(from) else { return Ok(()) };
            let accepted = listener.accept();
            match accepted {
                Ok(sock) => {
                    let unix = from == Accepted::Unix;
                    let sock = if cluster { Some(sock) } else { self.keep_or_pass(sock, unix) };
                    if let Some(sock) = sock {
                        self.install_polled(sock, cluster, unix)?;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {} // retry accept
                Err(_) => break,
            }
        }
        Ok(())
    }

    /// Refuse a client past `maxclients` as Redis does: one error line,
    /// then the connection closes.
    pub(crate) fn refuse_client(&mut self, sock: &kevy_sys::Socket) {
        self.rejected_connections = self.rejected_connections.saturating_add(1);
        self.balance.left(self.id);
        // the client may already be gone; the close follows either way
        if sock.write(b"-ERR max number of clients reached\r\n").is_err() {}
    }

    /// Register an accepted (or passed-in) connection with this shard's poller.
    pub(crate) fn install_polled(
        &mut self,
        sock: kevy_sys::Socket,
        cluster: bool,
        unix: bool,
    ) -> io::Result<()> {
        // cluster-bus links are infrastructure, not counted clients
        if !cluster && !self.clients.admit(self.max_clients) {
            self.refuse_client(&sock);
            return Ok(());
        }
        sock.set_nonblocking()?;
        // TCP_NODELAY doesn't apply to AF_UNIX; skip for UDS.
        if !unix {
            let _ = sock.set_nodelay();
        }
        let fd = sock.raw();
        let id = self.next_conn_id;
        self.next_conn_id += self.conn_id_step;
        if let Err(e) = self.poller.add(fd, kevy_sys::Interest::READ) {
            if !cluster {
                self.clients.give_back();
            }
            return Err(e);
        }
        self.fd_to_conn.insert(fd, id);
        let mut conn = Conn::new(sock);
        conn.cluster = cluster;
        if !cluster {
            self.clients.open(id, conn.peer);
        }
        self.conns.insert(id, conn);
        // Client connections only — cluster-bus links are internal.
        if !cluster {
            self.commands.on_connection();
        }
        Ok(())
    }

    /// Install the connections other shards passed here since the last drain.
    pub(crate) fn install_adopted_polled(&mut self) -> io::Result<()> {
        if self.balance.has_adopted() {
            for (sock, unix) in self.balance.take_adopted() {
                self.install_polled(sock, false, unix)?;
            }
        }
        Ok(())
    }

    /// Drop a (closing) connection's subscriptions from the shared registry, so
    /// PUBLISH counts and the fan-out bitset don't count a gone subscriber.
    pub(crate) fn unregister_subs(&self, subs: &std::collections::HashSet<Vec<u8>>) {
        if subs.is_empty() {
            return;
        }
        let mut reg = self.pubsub.write().expect("pubsub registry");
        for ch in subs {
            let drop = match reg.get_mut(ch) {
                Some(e) => {
                    e.0 = e.0.saturating_sub(1);
                    e.0 == 0
                }
                None => false,
            };
            if drop {
                reg.remove(ch);
            }
        }
    }
}
