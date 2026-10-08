//! The read-side view of an elector, returned by
//! [`Transport::state_snapshot`](crate::Transport::state_snapshot).

/// Read-side snapshot returned by [`Transport::state_snapshot`](crate::Transport::state_snapshot).
///
/// ```
/// # use std::net::{IpAddr, Ipv4Addr}; use std::time::{Duration, Instant};
/// # use kevy_elect::{ElectConfig, Elector, PeerAddr, Role, Transport};
/// # const LOCAL: (IpAddr, u16) = (IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
/// # fn node(id: &str, peers: &[&str], role: Role) -> Elector { let cfg = ElectConfig::default().with_hb_interval(Duration::from_millis(20)).with_down_after(Duration::from_millis(200)); Elector::new(id, peers.iter().map(|p| p.to_string()).collect(), "x:6004", role).with_config(cfg) }
/// # use kevy_elect::ElectorSnapshot; fn wait(t: &Transport, done: impl Fn(&ElectorSnapshot) -> bool) -> ElectorSnapshot { let end = Instant::now() + Duration::from_secs(20); loop { let s = t.state_snapshot(); if done(&s) || Instant::now() > end { return s; } std::thread::sleep(Duration::from_millis(10)); } }
/// let t = Transport::spawn(node("a", &["a"], Role::Replica), LOCAL, vec![])?;
/// let ElectorSnapshot { role, epoch, current_primary, down_peers, .. } = wait(&t, |s| s.role == Role::Primary);
/// assert_eq!((role, epoch, current_primary.as_deref()), (Role::Primary, 2, Some("a")));
/// assert!(down_peers.is_empty());
/// t.shutdown();
/// # Ok::<(), std::io::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct ElectorSnapshot {
    /// Self-perceived role at snapshot time.
    ///
    /// ```
    /// # use std::net::{IpAddr, Ipv4Addr}; use std::time::{Duration, Instant};
    /// # use kevy_elect::{ElectConfig, Elector, PeerAddr, Role, Transport};
    /// # const LOCAL: (IpAddr, u16) = (IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    /// # fn node(id: &str, peers: &[&str], role: Role) -> Elector { let cfg = ElectConfig::default().with_hb_interval(Duration::from_millis(20)).with_down_after(Duration::from_millis(200)); Elector::new(id, peers.iter().map(|p| p.to_string()).collect(), "x:6004", role).with_config(cfg) }
    /// let t = Transport::spawn(node("a", &["a", "b"], Role::Replica), LOCAL, vec![])?;
    /// assert_eq!(t.state_snapshot().role, Role::Replica); // until an election says otherwise
    /// t.shutdown();
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub role: crate::message::Role,
    /// Election epoch at snapshot time.
    ///
    /// ```
    /// # use std::net::{IpAddr, Ipv4Addr}; use std::time::{Duration, Instant};
    /// # use kevy_elect::{ElectConfig, Elector, PeerAddr, Role, Transport};
    /// # const LOCAL: (IpAddr, u16) = (IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    /// # fn node(id: &str, peers: &[&str], role: Role) -> Elector { let cfg = ElectConfig::default().with_hb_interval(Duration::from_millis(20)).with_down_after(Duration::from_millis(200)); Elector::new(id, peers.iter().map(|p| p.to_string()).collect(), "x:6004", role).with_config(cfg) }
    /// # use kevy_elect::ElectorSnapshot; fn wait(t: &Transport, done: impl Fn(&ElectorSnapshot) -> bool) -> ElectorSnapshot { let end = Instant::now() + Duration::from_secs(20); loop { let s = t.state_snapshot(); if done(&s) || Instant::now() > end { return s; } std::thread::sleep(Duration::from_millis(10)); } }
    /// let t = Transport::spawn(node("a", &["a"], Role::Replica), LOCAL, vec![])?;
    /// assert_eq!(t.state_snapshot().epoch, 1);
    /// assert_eq!(wait(&t, |s| s.role == Role::Primary).epoch, 2); // winning took a new epoch
    /// t.shutdown();
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub epoch: u64,
    /// Currently-known primary id (`None` until first ANNOUNCE).
    ///
    /// ```
    /// # use std::net::{IpAddr, Ipv4Addr}; use std::time::{Duration, Instant};
    /// # use kevy_elect::{ElectConfig, Elector, PeerAddr, Role, Transport};
    /// # const LOCAL: (IpAddr, u16) = (IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    /// # fn node(id: &str, peers: &[&str], role: Role) -> Elector { let cfg = ElectConfig::default().with_hb_interval(Duration::from_millis(20)).with_down_after(Duration::from_millis(200)); Elector::new(id, peers.iter().map(|p| p.to_string()).collect(), "x:6004", role).with_config(cfg) }
    /// # use kevy_elect::ElectorSnapshot; fn wait(t: &Transport, done: impl Fn(&ElectorSnapshot) -> bool) -> ElectorSnapshot { let end = Instant::now() + Duration::from_secs(20); loop { let s = t.state_snapshot(); if done(&s) || Instant::now() > end { return s; } std::thread::sleep(Duration::from_millis(10)); } }
    /// let t = Transport::spawn(node("a", &["a"], Role::Replica), LOCAL, vec![])?;
    /// assert_eq!(t.state_snapshot().current_primary, None);
    /// let snap = wait(&t, |s| s.current_primary.is_some());
    /// assert_eq!(snap.current_primary.as_deref(), Some("a"));
    /// t.shutdown();
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub current_primary: Option<String>,
    /// Peers (excluding self) whose last `HB` is older than
    /// `ElectConfig::down_after` — i.e. the down-set this node would
    /// vote on at quorum time. kevy-scope's fallback reads this
    /// to decide whether the declared scope writer is reachable;
    /// when the writer's id is present, the fallback takes over the
    /// scope's writes.
    ///
    /// ```
    /// # use std::net::{IpAddr, Ipv4Addr}; use std::time::{Duration, Instant};
    /// # use kevy_elect::{ElectConfig, Elector, PeerAddr, Role, Transport};
    /// # const LOCAL: (IpAddr, u16) = (IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    /// # fn node(id: &str, peers: &[&str], role: Role) -> Elector { let cfg = ElectConfig::default().with_hb_interval(Duration::from_millis(20)).with_down_after(Duration::from_millis(200)); Elector::new(id, peers.iter().map(|p| p.to_string()).collect(), "x:6004", role).with_config(cfg) }
    /// // b and c are declared but no link to either is configured
    /// let t = Transport::spawn(node("a", &["a", "b", "c"], Role::Primary), LOCAL, vec![])?;
    /// let snap = t.state_snapshot();
    /// let scope_writer = "c";
    /// assert!(snap.down_peers.iter().any(|p| p == scope_writer)); // a fallback would take over
    /// assert_eq!(snap.down_peers, ["b", "c"]);
    /// t.shutdown();
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub down_peers: Vec<String>,
}
