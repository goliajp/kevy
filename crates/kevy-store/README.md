# kevy-store

The keyspace for [kevy](https://crates.io/crates/kevy) — a pure-Rust,
single-threaded multi-type store with lazy expiration and no third-party
dependencies.

Each type picks its representation by size, so small values stay inline
in the 24-byte value slot and large collections are split into
copy-on-write segments that a snapshot can share:

| Type | Representation |
|------|----------------|
| String | `SmallBytes` (up to 23 bytes inline); an `i64` for a canonical integer; a shared `Arc` buffer for a value over 64 bytes |
| Hash | a few short fields inline; a `kevy-map` Swiss table; past 16,384 fields a segmented map (`SegMap`); a hash under a declared table prefix can be stored as a packed row |
| Set | a few short members inline; a `kevy-map` set; past 16,384 members a `SegMap` |
| List | a tiny list inline; a `VecDeque`; past 16,384 elements a deque of 16,384-element segments |
| Sorted set | a tiny set inline; a member map plus a `kevy-ranktree` order-statistic B-tree keyed by `(score, member)`, O(log N) rank/select; past 16,384 members a segmented member map with one B+ tree |
| Stream | entries, consumer groups and their pending lists |
| Array | a sparse `u64`-indexed array in 256-slot chunks (`kevy-sparse`) |

With tiering on, a value moved to disk is kept as a small stub that
still answers `TYPE`.

- Lazy TTL expiry; `WRONGTYPE` errors via [`StoreError`].
- `&mut self`, lock-free API — designed to be sharded one-per-core.
- Snapshot hooks (`snapshot_each` / `load_*`) for persistence.
- `#![forbid(unsafe_code)]`.

```rust
use kevy_store::{SetCondition, Store};

let mut s = Store::new();
s.set(b"k", b"v".to_vec(), None, SetCondition::Always);
assert_eq!(s.get(b"k").unwrap().as_deref(), Some(&b"v"[..]));
```

## License

Licensed under either of [MIT](../../LICENSE-MIT) or
[Apache-2.0](../../LICENSE-APACHE) at your option.
