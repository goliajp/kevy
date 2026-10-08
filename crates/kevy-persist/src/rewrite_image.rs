//! The rewrite's in-memory image: the same records [`crate::dump_aof`]
//! writes, built into a buffer under the store lock and spilled off it.

use std::io;

/// Serialize `src`'s state into an in-memory AOF image (magic + the same
/// RESP command stream [`crate::dump_aof`] writes). Returns the bytes and the key
/// count. Used by the non-blocking rewrite (the caller produces this buffer
/// under the store lock, then spills it to disk *off* the lock) and by
/// host-mediated persistence (targets without a filesystem hand the image
/// to the host to store).
///
/// # Panics
///
/// When `src` yields a cold stub instead of its value, which a
/// [`crate::SnapshotSource`] must not, or a cold value it cannot read back:
/// the image would lack that value.
/// [`try_dump_store_to_buf`] returns the error instead.
///
/// ```
/// use kevy_persist::{AofFormat, dump_store_to_buf};
/// use kevy_store::{SetCondition, Store};
///
/// let mut store = Store::new();
/// store.set(b"k", b"v".to_vec(), None, SetCondition::Always);
/// // a host without a filesystem stores the image itself
/// let (image, keys) = dump_store_to_buf(&store, AofFormat::V1);
/// assert_eq!(keys, 1);
/// let text = String::from_utf8_lossy(&image);
/// assert!(text.contains("SET\r\n$1\r\nk\r\n$1\r\nv"));
/// ```
pub fn dump_store_to_buf<S: crate::SnapshotSource>(
    src: &S,
    fmt: crate::AofFormat,
) -> (Vec<u8>, u64) {
    try_dump_store_to_buf(src, fmt).expect("every value could be rendered")
}

/// [`dump_store_to_buf`], with the value a source could not render as
/// the error: the image is refused rather than written without it.
///
/// # Errors
///
/// When `src` yields a cold stub instead of its value, or a cold value it
/// cannot read back.
///
/// ```
/// use kevy_persist::{AofFormat, try_dump_store_to_buf};
/// let mut store = kevy_store::Store::new();
/// store.set(b"k", b"v".to_vec(), None, kevy_store::SetCondition::Always);
/// assert_eq!(try_dump_store_to_buf(&store, AofFormat::V2)?.1, 1);
/// # Ok::<(), std::io::Error>(())
/// ```
pub fn try_dump_store_to_buf<S: crate::SnapshotSource>(
    src: &S,
    fmt: crate::AofFormat,
) -> io::Result<(Vec<u8>, u64)> {
    let mut buf = Vec::with_capacity(crate::SNAPSHOT_BUF_CAP);
    buf.extend_from_slice(match fmt {
        crate::AofFormat::V1 => crate::aof::AOF_MAGIC,
        crate::AofFormat::V2 => crate::record::AOF2_MAGIC,
    });
    let mut scratch = Vec::new();
    if fmt == crate::AofFormat::V2 {
        crate::log_base::write_image_base(&mut buf, &mut scratch)?;
    }
    let mut keys = 0u64;
    let mut failed = None;
    crate::iterate_checked(|| {
        src.for_each_entry_at(|key, value, deadline| {
            if failed.is_some() {
                return;
            }
            match crate::rewrite_frames::write_value_into_vec(
                &mut buf,
                key,
                value,
                deadline,
                fmt,
                &mut scratch,
            ) {
                Ok(()) => keys += 1,
                Err(e) => failed = Some(e),
            }
        })
    })?;
    if let Some(e) = failed {
        return Err(e);
    }
    // the per-field deadlines, as `dump_aof` writes them after the values
    crate::rewrite_fmt::write_hash_ttl_frames(&mut buf, src, fmt, &mut scratch)?;
    if let Some(frame) = src.aux_frame() {
        crate::rewrite_fmt::emit(&mut buf, &frame, fmt, &mut scratch)?;
    }
    let mut stamped = Ok(());
    crate::snapshot_stamps::for_each_frame(src, |f| {
        if stamped.is_ok() {
            stamped = crate::rewrite_fmt::emit(&mut buf, f, fmt, &mut scratch);
        }
    });
    stamped?;
    Ok((buf, keys))
}
