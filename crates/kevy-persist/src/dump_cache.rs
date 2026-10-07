//! Page-cache hygiene for the streamed rewrite image. See the
//! drop-behind note in [`crate::dump_aof`].

// The fdatasync here only lets the kernel drop the pages it just wrote;
// the image's durability comes from the rewrite's own fsync before the
// rename, so a failed sync here costs cache, not data.
#![expect(
    clippy::let_underscore_must_use,
    reason = "a failed drop-behind sync costs page cache, not durability"
)]

use std::fs::File;
use std::io::{BufWriter, Write};

/// One drop-behind stride: flush, fdatasync, drop the clean cache.
pub(crate) fn drop_behind_step(w: &mut BufWriter<File>) {
    if w.flush().is_ok() {
        let file = w.get_ref();
        let _ = file.sync_data();
        drop_cache_all(file);
    }
}

/// Best-effort page-cache drop for a synced streamed file (Linux
/// fadvise; no-op elsewhere). See the drop-behind note in `dump_aof`.
fn drop_cache_all(f: &File) {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let _ = kevy_sys::fadvise_dontneed_all(f.as_raw_fd());
    }
    #[cfg(not(unix))]
    let _ = f;
}
