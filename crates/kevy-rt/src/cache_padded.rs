//! Cache-line-padded wrapper for cross-shard atomics, so a sender's
//! `fetch_or` and the owner's `swap` do not bounce a line shared with a
//! neighbouring allocation between cores.

/// 64-byte-aligned wrapper around an atomic to prevent false sharing.
///
/// 64 bytes matches the x86_64 L1d cache-line size; aarch64 N1 / N2 / V1
/// are also 64.
///
/// Use `Arc<CachePadded<T>>` for atomics that are touched cross-shard
/// (currently `inbound_dirty` and `parked`). The inner `T` is reachable
/// via `Deref`, so call sites like `arc.load(...)` / `arc.swap(...)`
/// auto-deref through the wrapper unchanged.
#[repr(align(64))]
pub(crate) struct CachePadded<T>(pub(crate) T);

impl<T> CachePadded<T> {
    pub(crate) fn new(inner: T) -> Self {
        Self(inner)
    }
}

impl<T> std::ops::Deref for CachePadded<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}
