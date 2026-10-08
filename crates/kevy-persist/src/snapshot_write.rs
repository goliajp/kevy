//! Snapshot writer: serialize a [`SnapshotSource`] into the binary
//! snapshot format (`crate::snapshot_fmt`), either to a durable temp
//! file (the SAVE path) or to any `Write` sink (the replication ship
//! path).

use crate::SnapshotSource;
use crate::snapshot_fmt::{
    MAGIC, OP_ARRAY, OP_EOF, OP_HASH, OP_HFTTL, OP_LIST, OP_SEGSTUB, OP_SET, OP_STR, OP_STREAM,
    OP_ZSET, SNAPSHOT_BUF_CAP, VERSION, VERSION_FEED_CURSOR, VERSION_HASH_TTL, VERSION_SEG_STUB,
    write_bytes, write_ttl,
};
use crate::snapshot_payload;
use kevy_replicate::feed::FeedPosition;
use kevy_store::Value;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;

/// Write a point-in-time snapshot of `src` (a live [`kevy_store::Store`] or a
/// frozen [`kevy_store::SnapshotView`]) to `path`, atomically: data is written
/// to `<path>.tmp`, fsynced, then renamed over `path`.
///
/// ```
/// use kevy_store::{SetCondition, Store};
///
/// let mut store = Store::new();
/// store.set(b"k", b"v".to_vec(), None, SetCondition::Always);
/// let dir = kevy_tmpdir::unique_dir("save-doc");
/// let path = dir.join("dump.rdb");
/// kevy_persist::save_snapshot(&store, &path)?;
/// let mut back = Store::new();
/// kevy_persist::load_snapshot(&mut back, &path)?;
/// assert_eq!(back.get(b"k").ok().flatten().as_deref(), Some(&b"v"[..]));
/// # std::fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # Errors
///
/// The errors of [`write_snapshot_tmp`], and the I/O error from renaming
/// the temp file over `path`.
pub fn save_snapshot<S: SnapshotSource>(src: &S, path: &Path) -> io::Result<()> {
    let tmp = write_snapshot_tmp(src, path)?;
    std::fs::rename(&tmp, path)
}

/// Serialize a point-in-time snapshot of `src` into any `Write` sink.
/// Used by both [`write_snapshot_tmp`] (sink = `BufWriter<File>` +
/// extra fsync after) and the replication path (sink =
/// `&mut Vec<u8>` for in-memory snapshot ship, see
/// `kevy-replicate/docs/snapshot.md`).
///
/// On-disk bytes are identical regardless of sink — the same magic +
/// version header, same entry stream, same `OP_EOF` trailer. Callers
/// that need durability (disk) wrap in `BufWriter<File>` and call
/// `sync_all` themselves; callers that need bytes (network ship)
/// pass a `Vec<u8>`.
///
/// ```
/// use kevy_store::{SetCondition, Store};
///
/// let mut store = Store::new();
/// store.set(b"k", b"v".to_vec(), None, SetCondition::Always);
/// // ship over the wire: bytes, no file
/// let mut wire = Vec::new();
/// kevy_persist::write_snapshot_to(&store, &mut wire)?;
/// let mut replica = Store::new();
/// kevy_persist::load_snapshot_from(&mut replica, wire.as_slice())?;
/// assert_eq!(replica.dbsize(), 1);
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # Errors
///
/// The same as [`write_snapshot_to_with_cursor`].
pub fn write_snapshot_to<S: SnapshotSource, W: Write>(src: &S, sink: W) -> io::Result<()> {
    write_snapshot_to_with_cursor(src, sink, None)
}

/// [`write_snapshot_to`] with the recovery-point header: when `cursor`
/// is `Some`, the snapshot records the feed position it was taken at
/// (format v5); `None` writes the legacy v4 stream unchanged.
///
/// ```
/// let mut bytes = Vec::new();
/// let store = kevy_store::Store::new();
/// let at = kevy_replicate::feed::FeedPosition::new(3, 42);
/// kevy_persist::write_snapshot_to_with_cursor(&store, &mut bytes, Some(at))?;
/// assert!(bytes.starts_with(b"KEVYSNAP"));
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # Errors
///
/// Returns the I/O error from writing to `sink`, and an error when a
/// value is a cold stub the source did not materialize.
pub fn write_snapshot_to_with_cursor<S: SnapshotSource, W: Write>(
    src: &S,
    sink: W,
    cursor: Option<FeedPosition>,
) -> io::Result<()> {
    // Field-TTL records force format v6; collect them first so
    // the header version is known before anything is written.
    let mut fttl: Vec<(Vec<u8>, Vec<u8>, u64)> = Vec::new();
    src.for_each_hash_ttl(|k, f, d| fttl.push((k.to_vec(), f.to_vec(), d)));
    let mut w = BufWriter::with_capacity(SNAPSHOT_BUF_CAP, sink);
    w.write_all(MAGIC)?;
    let version = snapshot_version(src, !fttl.is_empty(), cursor.is_some());
    w.write_all(&[version])?;
    if version >= VERSION_FEED_CURSOR {
        let at = cursor.unwrap_or_default();
        w.write_all(&at.generation.to_le_bytes())?;
        w.write_all(&at.offset.to_le_bytes())?;
    }
    // v3 persists the absolute Unix-ms deadline, so the TTL survives a
    // restart
    // Enumeration is infallible; capture the first write error to surface.
    let mut err: Option<io::Error> = None;
    let mut group_reads = Vec::new();
    crate::iterate_checked(|| {
        src.for_each_entry_at(|key, value, deadline| {
            if err.is_none()
                && let Err(e) = write_entry(&mut w, key, value, deadline)
            {
                err = Some(e);
            }
            crate::snapshot_group_reads::collect(key, value, &mut group_reads);
        });
    })?;
    if let Some(e) = err {
        return Err(e);
    }
    for (k, f, d) in &fttl {
        w.write_all(&[OP_HFTTL])?;
        write_bytes(&mut w, k)?;
        write_bytes(&mut w, f)?;
        w.write_all(&d.to_le_bytes())?;
    }
    w.write_all(&[OP_EOF])?;
    write_trailer(&mut w, src.aux_frame(), &group_reads)?;
    crate::snapshot_stamps::write(&mut w, src)?;
    w.flush()?;
    Ok(())
}

/// What follows `OP_EOF`: the aux frame, then the group read records.
fn write_trailer<W: Write>(
    w: &mut W,
    aux: Option<crate::Argv>,
    group_reads: &[crate::snapshot_group_reads::GroupReads],
) -> io::Result<()> {
    if let Some(frame) = aux {
        crate::snapshot_aux::write_aux(w, &frame)?;
    }
    for r in group_reads {
        crate::snapshot_group_reads::write(w, r)?;
    }
    Ok(())
}

/// The highest format feature the stream needs — lower versions stay
/// byte-identical for stores that never used the newer features.
fn snapshot_version<S: SnapshotSource>(src: &S, has_fttl: bool, has_cursor: bool) -> u8 {
    if !src.row_seg_files().is_empty() {
        VERSION_SEG_STUB
    } else if has_fttl {
        VERSION_HASH_TTL
    } else if has_cursor {
        VERSION_FEED_CURSOR
    } else {
        VERSION
    }
}

/// The write half of [`save_snapshot`]: produce the durable (fsynced)
/// `<path>.tmp` and return its path **without** the final rename. For the
/// COW background-save flow: the serializer thread writes the temp file at
/// leisure, then the store-owning thread renames it in the same critical
/// section that resets the AOF — keeping the snapshot/AOF commit adjacent
/// instead of seconds apart.
///
/// ```
/// let dir = kevy_tmpdir::unique_dir("snapshot-tmp-doc");
/// let path = dir.join("dump.rdb");
/// let tmp = kevy_persist::write_snapshot_tmp(&kevy_store::Store::new(), &path)?;
/// assert!(tmp.exists() && !path.exists(), "durable, not yet visible");
/// std::fs::rename(&tmp, &path)?; // the commit, next to the AOF reset
/// # std::fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # Errors
///
/// The same as [`write_snapshot_tmp_with_cursor`].
pub fn write_snapshot_tmp<S: SnapshotSource>(
    src: &S,
    path: &Path,
) -> io::Result<std::path::PathBuf> {
    write_snapshot_tmp_with_cursor(src, path, None)
}

/// [`write_snapshot_tmp`] with the recovery-point header of
/// [`write_snapshot_to_with_cursor`]. The file ends with the snapshot's
/// id, which the log reset that commits with it names
/// ([`crate::Aof::commit_snapshot`]).
///
/// ```
/// let dir = kevy_tmpdir::unique_dir("snapshot-tmp-cursor-doc");
/// let path = dir.join("dump.rdb");
/// let at = kevy_replicate::feed::FeedPosition::new(3, 42);
/// let tmp = kevy_persist::write_snapshot_tmp_with_cursor(&kevy_store::Store::new(), &path, Some(at))?;
/// assert_eq!(kevy_persist::read_snapshot_cursor(&tmp)?, Some(at));
/// # std::fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # Errors
///
/// Returns the I/O error from creating, writing or syncing the temp file,
/// and an error when a value is a cold stub the source did not
/// materialize.
pub fn write_snapshot_tmp_with_cursor<S: SnapshotSource>(
    src: &S,
    path: &Path,
    cursor: Option<FeedPosition>,
) -> io::Result<std::path::PathBuf> {
    let tmp = tmp_path(path);
    {
        let mut file = File::create(&tmp)?;
        write_snapshot_to_with_cursor(src, &mut file, cursor)?;
        crate::log_base::write_snapshot_id(&mut file)?;
        file.sync_all()?; // durably on disk before the rename
    }
    Ok(tmp)
}

/// Serialize one entry: `[op][ttl][key][payload]`.
fn write_entry<W: Write>(w: &mut W, key: &[u8], value: &Value, ttl: Option<u64>) -> io::Result<()> {
    let op = op_for(value)?;
    w.write_all(&[op])?;
    write_ttl(w, ttl)?;
    write_bytes(w, key)?;
    write_payload(w, value)
}

/// The wire opcode for a value (encoding-agnostic per type).
fn op_for(value: &Value) -> io::Result<u8> {
    Ok(match value {
        Value::Str(_) | Value::Int(_) | Value::ArcBulk(_) => OP_STR, // L1/L2: all reuse OP_STR.

        Value::Hash(_) | Value::SegHash(_) | Value::SmallHashInline(_) | Value::PackedRow(_) => {
            OP_HASH
        }
        Value::List(_) | Value::SegList(_) | Value::SmallListInline(_) => OP_LIST,
        // both Set encodings share the OP_SET wire format —
        // payload is `[len: u32 LE][bulk: len-prefixed bytes]*`, agnostic
        // of whether the in-memory representation is `SmallSetInline` or
        // `Arc<KevySet>`.
        Value::Set(_) | Value::SegSet(_) | Value::SmallSetInline(_) => OP_SET,
        Value::ZSet(_) | Value::SegZSet(_) | Value::SmallZSetInline(_) => OP_ZSET,
        Value::Stream(_) => OP_STREAM,
        Value::Array(_) => OP_ARRAY,
        // Seg-backed stub: persist the REFERENCE — the row's data is
        // truth in the segment directory beside this snapshot.
        Value::Cold(c) if c.seg_parts().is_some() => OP_SEGSTUB,
        // Every SnapshotSource materializes VLOG stubs before yielding
        // them — one here means a producer bypassed the contract. Fail
        // the snapshot rather than silently dropping the value.
        Value::Cold(_) => {
            return Err(io::Error::other(
                "vlog stub reached the snapshot writer — SnapshotSource must materialize",
            ));
        }
    })
}

/// The per-encoding payload writer half of [`write_entry`].
fn write_payload<W: Write>(w: &mut W, value: &Value) -> io::Result<()> {
    match value {
        Value::Str(v) => write_bytes(w, v.as_slice()),
        Value::Int(n) => write_bytes(w, n.to_string().as_bytes()),
        Value::ArcBulk(a) => write_bytes(w, a.as_ref()),
        Value::Hash(h) => snapshot_payload::write_hash_payload(w, h),
        // Same OP_HASH payload as every other hash encoding — the snapshot
        // records a hash, not how this process happened to store it.
        Value::PackedRow(r) => snapshot_payload::write_pairs_payload(w, r.len(), r.fields()),
        Value::SegHash(h) => snapshot_payload::write_seghash_payload(w, h),
        Value::SmallHashInline(h) => snapshot_payload::write_small_hash_payload(w, h),
        Value::List(l) => snapshot_payload::write_list_payload(w, l),
        Value::SegList(l) => snapshot_payload::write_seglist_payload(w, l),
        Value::SmallListInline(l) => snapshot_payload::write_small_list_payload(w, l),
        Value::Set(set) => snapshot_payload::write_set_payload(w, set),
        Value::SegSet(set) => snapshot_payload::write_segset_payload(w, set),
        Value::SmallSetInline(s) => snapshot_payload::write_small_set_payload(w, s),
        Value::ZSet(z) => snapshot_payload::write_zset_payload(w, z),
        Value::SegZSet(z) => snapshot_payload::write_segzset_payload(w, z),
        Value::SmallZSetInline(z) => snapshot_payload::write_small_zset_payload(w, z),
        Value::Stream(s) => snapshot_payload::write_stream_payload(w, s),
        Value::Array(a) => crate::array_fmt::write_array_payload(w, a),
        Value::Cold(c) => {
            let (seq, weight) = c.seg_parts().expect("vlog stubs error in the op match");
            w.write_all(&seq.to_le_bytes())?;
            w.write_all(&weight.to_le_bytes())
        }
    }
}

/// v4 consumer-group section: `[n_groups][per group: name, last_delivered,
/// consumers (name + last_seen_ms), PEL rows]`. Tombstone PEL rows are
/// kept (the AOF rewrite re-creates them with `XINTERNAL.PENDING`).
pub(crate) fn write_stream_groups<W: Write>(
    w: &mut W,
    groups: &[kevy_store::LoadedGroup],
) -> io::Result<()> {
    w.write_all(&(groups.len() as u32).to_le_bytes())?;
    for g in groups {
        write_bytes(w, &g.name)?;
        w.write_all(&g.last_delivered.0.to_le_bytes())?;
        w.write_all(&g.last_delivered.1.to_le_bytes())?;
        w.write_all(&(g.consumers.len() as u32).to_le_bytes())?;
        for (name, last_seen_ms) in &g.consumers {
            write_bytes(w, name)?;
            w.write_all(&last_seen_ms.to_le_bytes())?;
        }
        w.write_all(&(g.pel.len() as u32).to_le_bytes())?;
        for (ms, seq, consumer, delivery_time_ms, delivery_count) in &g.pel {
            w.write_all(&ms.to_le_bytes())?;
            w.write_all(&seq.to_le_bytes())?;
            write_bytes(w, consumer)?;
            w.write_all(&delivery_time_ms.to_le_bytes())?;
            // a count past 32 bits goes in the group reads record
            let count = u32::try_from(*delivery_count).unwrap_or(u32::MAX);
            w.write_all(&count.to_le_bytes())?;
        }
    }
    Ok(())
}

fn tmp_path(path: &Path) -> std::path::PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".tmp");
    s.into()
}
