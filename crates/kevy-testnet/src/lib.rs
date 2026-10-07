//! Ports for tests, and the wait that proves a server took one.
//!
//! Asking the kernel for a free ephemeral port (bind `127.0.0.1:0`, read
//! the port, close the listener) leaves the port unowned until the server
//! binds it. Under a parallel `cargo test`, where many processes draw from
//! the same range, another test's server can take it first — and then the
//! test talks to a different engine and gets well-formed replies about the
//! wrong data, or its own server fails to bind.
//!
//! [`free_port`] hands out ports from a block this process holds alone
//! (claimed by binding its base port for the life of the process), with a
//! counter that does not repeat, and confirms each has no listener when it
//! is returned. Two processes never draw from the same block.
//!
//! The window cannot be closed entirely from here — the server does the
//! binding, and a port cannot be held for it — so [`wait_listening`] and
//! [`assert_listening`] make a server that did not come up say so, rather
//! than letting a test go on and assert against someone else's data.
//!
//! ```
//! let port = kevy_testnet::free_port();
//! let server = std::net::TcpListener::bind(("127.0.0.1", port))?;
//! kevy_testnet::assert_listening(port, "the example server");
//! assert_eq!(server.local_addr()?.port(), port);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

// Panicking is this crate's product. It hands tests a port and the proof a
// server took it; a `Result` here would move the failure to a `?` in every
// test file, where it would surface later as a connection refused
// somewhere else.
#![expect(clippy::panic, reason = "a test harness reports by failing the test")]
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

mod mock;
pub use mock::read_request;

/// Ports per process block. The counter wraps inside the block, and a
/// wrapped offset can name a port handed out moments ago that its server
/// has not bound yet — both probes read that port as free. The block is
/// sized so no test binary comes near wrapping it.
const BLOCK: u16 = 512;
/// First port of the first block. Above the registered range and below
/// the ephemeral range Linux hands out by default (32768+), so this
/// scheme and the kernel's own allocator never draw from the same pool.
const FLOOR: u16 = 20_000;
/// How many blocks the space is divided into. `FLOOR + BLOCKS * BLOCK`
/// must stay under 32768.
const BLOCKS: u16 = 24;

/// The listener that proves this block is ours, held for the life of the
/// process, and the block's base.
///
/// Binding the base port and never letting go turns the block into a
/// claim (a block chosen from the pid alone would be shared by two
/// processes often, and they would collide systematically): a second process trying the same block fails to bind and moves
/// to the next one. The anchor is never handed out.
static ANCHOR: std::sync::OnceLock<(TcpListener, u16)> = std::sync::OnceLock::new();

fn block_base() -> u16 {
    ANCHOR
        .get_or_init(|| {
            // Start where the pid points so processes spread out, then
            // walk — the walk is what makes it correct, the pid only
            // makes the first guess usually right.
            let start = std::process::id() as u16 % BLOCKS;
            for i in 0..BLOCKS {
                let base = FLOOR + ((start + i) % BLOCKS) * BLOCK;
                if let Ok(l) = TcpListener::bind(("127.0.0.1", base)) {
                    return (l, base);
                }
            }
            panic!(
                "kevy-testnet: every one of the {BLOCKS} port blocks in \
                 {FLOOR}..{} is claimed. Something is leaking test processes.",
                FLOOR + BLOCKS * BLOCK
            )
        })
        .1
}

/// Next offset within this process's block. Shared by [`free_port`] and
/// [`free_port_block`] so a run reserved by one is never handed out a
/// port at a time by the other — they draw from the same block.
static NEXT: AtomicU16 = AtomicU16::new(1); // 0 is the anchor

/// A port for this process to give to a server it is about to start.
///
/// Comes from a block this process holds exclusively, so no other test
/// binary will hand out the same number. It is still not *reserved* — the
/// server does the binding, and the moment between this returning and
/// that happening belongs to nobody — so pair it with [`assert_listening`]
/// and a lost race becomes a clear failure instead of a strange one.
///
/// ```
/// let a = kevy_testnet::free_port();
/// let b = kevy_testnet::free_port();
/// assert_ne!(a, b, "the counter never repeats a port");
/// let server = std::net::TcpListener::bind(("127.0.0.1", a))?;
/// kevy_testnet::assert_listening(a, "server on a");
/// # drop(server);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// # Panics
///
/// Panics when every port block in the range is claimed by other
/// processes, or when none of the ports in this process's block is free
/// after four passes over it.
pub fn free_port() -> u16 {
    let base = block_base();
    for _ in 0..BLOCK * 4 {
        let off = NEXT.fetch_add(1, Ordering::Relaxed) % BLOCK;
        if off == 0 {
            continue; // never the anchor
        }
        let p = base + off;
        if nobody_listens(p) {
            return p;
        }
    }
    panic!("kevy-testnet: no free port in this process's block {base}..{}", base + BLOCK)
}

/// Whether a connection to `port` is refused, i.e. nothing listens there.
///
/// Probing by binding a listener could hold the port it probes. On macOS
/// a socket is created first and marked close-on-exec a moment later; a test thread that starts a program in that moment hands the
/// program the probe, which then keeps the port for the program's lifetime.
/// The server given the port fails to bind, and `assert_listening` connects to
/// the leaked probe instead and passes. A refused connect leaks nothing that
/// holds `port`.
fn nobody_listens(port: u16) -> bool {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    matches!(
        TcpStream::connect_timeout(&addr, Duration::from_millis(200)),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused
    )
}

/// Wait until something accepts on `port`. `true` if it did.
///
/// ```
/// use std::time::Duration;
/// let port = kevy_testnet::free_port();
/// assert!(!kevy_testnet::wait_listening(port, Duration::from_millis(50)));
/// let server = std::net::TcpListener::bind(("127.0.0.1", port))?;
/// assert!(kevy_testnet::wait_listening(port, Duration::from_secs(5)));
/// # drop(server);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn wait_listening(port: u16, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// Wait until something accepts on `port`, or panic naming `what`.
///
/// "The server started" and "the server never bound" must not leave by
/// the same door: a fall-through would surface later, somewhere else, as
/// a connection refused or as an assertion about another server's data.
///
/// ```
/// let port = kevy_testnet::free_port();
/// let server = std::net::TcpListener::bind(("127.0.0.1", port))?;
/// // returns quietly because the listener above accepts
/// kevy_testnet::assert_listening(port, "the listener above");
/// # drop(server);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn assert_listening(port: u16, what: &str) {
    assert_listening_within(port, what, Duration::from_secs(10));
}

/// `base` scaled by `KEVY_TEST_PATIENCE` (1 when unset), for waits on
/// background work: an instrumented or heavily loaded run is slower by a
/// factor, and a fixed budget that holds on a quiet box fails there.
///
/// ```
/// let d = kevy_testnet::patience(std::time::Duration::from_secs(4));
/// assert!(d >= std::time::Duration::from_secs(4) || std::env::var("KEVY_TEST_PATIENCE").is_ok());
/// ```
pub fn patience(base: Duration) -> Duration {
    let factor: f64 =
        std::env::var("KEVY_TEST_PATIENCE").ok().and_then(|v| v.parse().ok()).unwrap_or(1.0);
    base.mul_f64(factor)
}

/// [`assert_listening`] with a caller-chosen budget.
///
/// ```should_panic
/// // nothing listens on a port this process just drew and never bound
/// let port = kevy_testnet::free_port();
/// kevy_testnet::assert_listening_within(port, "nobody", std::time::Duration::from_millis(50));
/// ```
///
/// # Panics
///
/// Panics when nothing accepts a connection on `port` within `budget`;
/// that is the assertion.
pub fn assert_listening_within(port: u16, what: &str, budget: Duration) {
    if !wait_listening(port, budget) {
        panic!(
            "kevy-testnet: {what} never accepted on 127.0.0.1:{port} within {budget:?}. \
             Either it failed to start, or another process took the port between \
             free_port() handing it out and {what} binding it."
        );
    }
}

/// `n` ports, all from this process's block, all distinct.
///
/// Each comes from [`free_port`], so the block's guarantees hold for all
/// `n`.
///
/// ```
/// let ports = kevy_testnet::free_ports(3);
/// assert_eq!(ports.len(), 3);
/// let mut unique = ports.clone();
/// unique.sort_unstable();
/// unique.dedup();
/// assert_eq!(unique.len(), 3, "all distinct");
/// ```
pub fn free_ports(n: usize) -> Vec<u16> {
    (0..n).map(|_| free_port()).collect()
}

/// The base of `width` consecutive free ports, all from this process's
/// block. Callers that need `base + i` for a small `i` — a server and its
/// replica, a cluster of shards — need them adjacent, not merely distinct.
///
/// Panics if `width` exceeds the block, which is a caller asking for more
/// than this scheme can promise rather than a transient failure.
///
/// ```
/// let base = kevy_testnet::free_port_block(2);
/// // base, base + 1 and base + 2 are all bindable right now
/// let held: Vec<_> = (0..=2)
///     .map(|i| std::net::TcpListener::bind(("127.0.0.1", base + i)))
///     .collect::<Result<_, _>>()?;
/// assert_eq!(held.len(), 3);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// # Panics
///
/// Panics when `width` is not smaller than the block size, when every
/// port block in the range is claimed by other processes, or when no run
/// of `width + 1` free ports is found in this process's block.
pub fn free_port_block(width: usize) -> u16 {
    assert!(
        width < BLOCK as usize,
        "kevy-testnet: asked for a base plus {width} ports; a process block is {BLOCK}"
    );
    let base = block_base();
    // the port returned is free, and so are the `width` ports after it:
    // callers use `base + 1 ..= base + width` for the nodes and `base` for
    // something else, so the run is `width + 1` long
    let run = width as u16 + 1;
    for _ in 0..BLOCK {
        let start = NEXT.fetch_add(run, Ordering::Relaxed) % BLOCK;
        if start == 0 || start + run > BLOCK {
            continue; // never the anchor, never past the block
        }
        let candidate = base + start;
        // Held together: a run is usable only if every port in it is free
        // at the same moment, which checking them one at a time does not
        // establish.
        let held: Vec<_> =
            (0..run).map_while(|i| TcpListener::bind(("127.0.0.1", candidate + i)).ok()).collect();
        if held.len() == run as usize {
            return candidate;
        }
    }
    panic!("kevy-testnet: no run of {run} free ports in this process's block")
}
