# Changelog

All notable changes to **kevy-sparse** will be documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/);
this crate adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Initial release: `SparseArray<V>`, indexed by `0..u64::MAX`, with `get`,
  `insert`, `remove`, `remove_range`, double-ended `range`, `len` (highest
  index + 1) and `count`; chunks of 256 slots with occupancy bitmaps, a
  leaved chunk directory, and copy-on-write chunks behind `Arc`.
- `no_std` support behind the `alloc` feature; `#![forbid(unsafe_code)]`.
