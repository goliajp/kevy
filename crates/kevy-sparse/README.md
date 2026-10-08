# kevy-sparse

A **sparse array indexed by `u64`**: setting index 47 and index 10¹⁸ costs
two values, not a directory sized by the index space, and an unset index
inside a live region costs one bit.

```rust
use kevy_sparse::SparseArray;

let mut a = SparseArray::new();
a.insert(5, "five");
a.insert(1_000_000, "a million");
assert_eq!(a.get(5), Some(&"five"));
assert_eq!((a.count(), a.len()), (2, 1_000_001));
for (i, v) in a.range(0, 2_000_000).rev() {
    println!("{i} = {v}");
}
```

| operation | cost |
|---|---|
| `get` | O(1) for an array filled in index order, else O(log chunks) |
| `insert` / `remove` | the same, plus moving at most 255 values in a chunk and 255 chunks in a leaf |
| `range(lo, hi)` (both directions) | the same seek, then O(1) per item |
| `runs(lo, hi)` (values only, a slice per chunk) | the same seek, then O(1) per chunk |
| `remove_range(lo, hi)` | O(chunks touched + values removed) |
| `len` (highest index + 1) / `count` (values) | O(1) |

## Design

The index space is cut into chunks of 256 slots. A chunk holding one
value keeps it, with its offset, in the chunk's directory entry. A chunk
holding two or more is a block: a 256-bit occupancy bitmap and its values
packed in index order, where a value's position is a popcount over at most
four words; it goes back to one value in place when it is down to one.
Only chunks holding a value exist, kept sorted in leaves of at most 256
chunks, so adding or dropping a chunk moves at most one leaf's entries
however scattered the indices are, and an array whose values sit one to a
chunk costs a directory entry per value.

Blocks sit behind `Arc`. Cloning an array copies the directory (and the
values held in place) and bumps the blocks' refcounts; the first write to
a shared block copies that block alone. This is what a snapshot of a live
array needs: take a clone, keep writing, and pay for each block touched
once.

Born as the storage of kevy's array type (`ARSET`, `ARGETRANGE`,
`ARSCAN`, …); the array itself is generic over any `V: Clone`.

## Charter

`#![forbid(unsafe_code)]`, zero dependencies, `no_std` with the `alloc`
feature. Indices run from 0 to `u64::MAX - 1`, so that `len` fits a `u64`.

## License

Dual-licensed under Apache-2.0 OR MIT.
