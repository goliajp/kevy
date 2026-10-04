//! The embedded store's latency cells, as `bench/embedgate.sh` holds them
//! to their bars: warm and cold reads and writes at three value sizes, a
//! first read after reopening, batches, and opening and closing a store of
//! 10k keys. Each cell runs ROUNDS times on a persisted store with the
//! default config and prints its median, in nanoseconds per operation:
//!
//! ```text
//! cell get_warm 16 412
//! ```
//!
//! Usage: `cargo run --release -p kevy-embedded --example embedded_sla [dir]`

use std::path::{Path, PathBuf};
use std::time::Instant;

use kevy_embedded::{Config, Store};

const ROUNDS: usize = 15;
const OPS: usize = 2000;
const KEYS: usize = 200;
const SIZES: [usize; 3] = [16, 256, 4096];

fn open(dir: &Path) -> Store {
    Store::open(Config::default().with_persist(dir)).expect("open the store")
}

/// The median over the rounds of `f`'s nanoseconds, divided by `ops`.
fn cell(name: &str, size: usize, ops: usize, mut f: impl FnMut(usize) -> u128) {
    let mut t: Vec<u128> = (0..ROUNDS).map(&mut f).collect();
    t.sort_unstable();
    println!("cell {name} {size} {}", t[ROUNDS / 2] / ops as u128);
}

fn time(f: impl FnOnce()) -> u128 {
    let t0 = Instant::now();
    f();
    t0.elapsed().as_nanos()
}

fn keys(prefix: &str, n: usize, modulo: usize) -> Vec<Vec<u8>> {
    (0..n).map(|i| format!("{prefix}k{}", i % modulo).into_bytes()).collect()
}

fn warm(root: &Path) {
    for size in SIZES {
        let v = vec![b'v'; size];
        let s = open(&root.join(format!("warm-{size}")));
        let ks = keys("", OPS, KEYS);
        for k in &ks[..KEYS] {
            s.set(k, &v).expect("set");
        }
        cell("get_warm", size, OPS, |_| {
            time(|| {
                ks.iter()
                    .for_each(|k| assert_eq!(s.get(k).expect("get").map(|g| g.len()), Some(size)))
            })
        });
        cell("set_warm", size, OPS, |_| {
            time(|| ks.iter().for_each(|k| assert!(s.set(k, &v).expect("set"))))
        });
    }
}

fn cold(root: &Path) {
    for size in SIZES {
        let v = vec![b'v'; size];
        let s = open(&root.join(format!("cold-{size}")));
        cell("set_cold", size, OPS, |r| {
            let ks = keys(&format!("r{r}"), OPS, OPS);
            time(|| ks.iter().for_each(|k| assert!(s.set(k, &v).expect("set"))))
        });
    }
}

fn reopened(root: &Path) {
    let (size, dir) = (256, root.join("reopened"));
    let v = vec![b'v'; size];
    let ks = keys("", OPS, OPS);
    let mut s = Some(open(&dir));
    for k in &ks {
        s.as_ref().expect("the store is open").set(k, &v).expect("set");
    }
    cell("get_reopened", size, OPS, |_| {
        drop(s.take());
        let t = open(&dir);
        let ns = time(|| {
            ks.iter().for_each(|k| assert_eq!(t.get(k).expect("get").map(|g| g.len()), Some(size)))
        });
        s = Some(t);
        ns
    });
}

fn batch(root: &Path) {
    let (size, n) = (256, 1000);
    let v = vec![b'v'; size];
    let s = open(&root.join("batch"));
    cell("batch_set", size, n, |r| {
        let ks = keys(&format!("r{r}"), n, n);
        let pairs: Vec<(&[u8], &[u8])> = ks.iter().map(|k| (k.as_slice(), v.as_slice())).collect();
        time(|| s.mset(&pairs).expect("mset"))
    });
    let ks = keys("r0", n, n);
    let refs: Vec<&[u8]> = ks.iter().map(Vec::as_slice).collect();
    cell("batch_get", size, n, |_| {
        time(|| {
            assert!(
                s.mget(&refs).expect("mget").iter().all(|g| g.as_ref().map(Vec::len) == Some(size))
            )
        })
    });
}

fn startup(root: &Path) {
    let (size, n, dir) = (256, 10_000, root.join("startup"));
    let v = vec![b'v'; size];
    let mut s = Some(open(&dir));
    for k in keys("", n, n) {
        s.as_ref().expect("the store is open").set(&k, &v).expect("set");
    }
    let probe = format!("k{}", n - 1).into_bytes();
    cell("open_10k", size, 1, |_| {
        drop(s.take());
        time(|| {
            let t = open(&dir);
            assert_eq!(t.get(&probe).expect("get").map(|g| g.len()), Some(size));
            s = Some(t);
        })
    });
    cell("close_10k", size, 1, |_| {
        let t = time(|| drop(s.take()));
        s = Some(open(&dir));
        t
    });
}

fn main() {
    let root: PathBuf = std::env::args().nth(1).map_or_else(
        || std::env::temp_dir().join(format!("embedded-sla-{}", std::process::id())),
        PathBuf::from,
    );
    std::fs::create_dir_all(&root).expect("create the work dir");
    warm(&root);
    cold(&root);
    reopened(&root);
    batch(&root);
    startup(&root);
    std::fs::remove_dir_all(&root).expect("remove the work dir");
}
