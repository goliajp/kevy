//! Snapshot loader: parse the binary snapshot format
//! (`crate::snapshot_fmt`) back into a [`Store`], from disk or from any
//! `Read` sink (the replication apply path).

use crate::snapshot_fmt::{
    MAGIC, OP_ARRAY, OP_EOF, OP_HASH, OP_HFTTL, OP_LIST, OP_SEGSTUB, OP_SET, OP_STR, OP_STREAM,
    OP_ZSET, VERSION, VERSION_ABSOLUTE_TTL, VERSION_FEED_CURSOR, VERSION_RELATIVE_TTL,
    VERSION_SEG_STUB, capped_capacity, read_bytes, read_ttl, read_u8, read_u32, read_u64,
};
use kevy_replicate::feed::FeedPosition;
use kevy_store::Store;
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;

/// Read the recovery-point cursor from a snapshot's header: the feed
/// position the snapshot was taken at for format v5+, `None` for older
/// (cursor-less) snapshots. Does not load entries.
///
/// ```
/// use kevy_replicate::feed::FeedPosition;
///
/// let dir = kevy_tmpdir::unique_dir("cursor-doc");
/// let path = dir.join("dump.kevy");
/// let file = std::fs::File::create(&path)?;
/// let store = kevy_store::Store::new();
/// kevy_persist::write_snapshot_to_with_cursor(&store, file, Some(FeedPosition::new(3, 42)))?;
/// assert_eq!(kevy_persist::read_snapshot_cursor(&path)?, Some(FeedPosition::new(3, 42)));
/// # std::fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # Errors
///
/// Returns the I/O error from opening or reading `path`, including
/// `UnexpectedEof` for a cut header, and `InvalidData` for a bad magic.
pub fn read_snapshot_cursor(path: &Path) -> io::Result<Option<FeedPosition>> {
    let mut r = BufReader::new(File::open(path)?);
    let mut magic = [0u8; 8];
    r.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "kevy snapshot: bad magic"));
    }
    let version = read_u8(&mut r)?;
    if version < VERSION_FEED_CURSOR {
        return Ok(None);
    }
    let mut gen_bytes = [0u8; 8];
    let mut off_bytes = [0u8; 8];
    r.read_exact(&mut gen_bytes)?;
    r.read_exact(&mut off_bytes)?;
    let generation = u64::from_le_bytes(gen_bytes);
    let offset = u64::from_le_bytes(off_bytes);
    Ok(Some(FeedPosition::new(generation, offset)))
}

/// Load a snapshot from `path` into `store` (entries are inserted, not cleared
/// first — call on a fresh store). Errors on a bad magic/version or truncation.
///
/// ```
/// let dir = kevy_tmpdir::unique_dir("load-doc");
/// let path = dir.join("dump.rdb");
/// std::fs::write(&path, b"not a snapshot")?;
/// let mut store = kevy_store::Store::new();
/// let err = kevy_persist::load_snapshot(&mut store, &path).unwrap_err();
/// assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
/// # std::fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # Errors
///
/// Returns the I/O error from opening `path`, and the errors of
/// [`load_snapshot_from`].
pub fn load_snapshot(store: &mut Store, path: &Path) -> io::Result<()> {
    let r = BufReader::new(File::open(path)?);
    load_snapshot_from(store, r)
}

/// Load a snapshot from any [`std::io::Read`] sink into `store` —
/// symmetric to [`crate::write_snapshot_to`]. Used by the
/// replication path (sink = `&[u8]` wrapped in `std::io::Cursor`) to
/// apply a primary-shipped snapshot to a fresh local store without
/// touching disk. Entries are inserted, not cleared first — call on
/// a fresh store. Errors on bad magic/version or truncation.
///
/// ```
/// use kevy_store::{SetCondition, Store};
///
/// let mut primary = Store::new();
/// primary.set(b"k", b"v".to_vec(), None, SetCondition::Always);
/// let mut shipped = Vec::new();
/// kevy_persist::write_snapshot_to(&primary, &mut shipped)?;
/// let mut replica = Store::new();
/// kevy_persist::load_snapshot_from(&mut replica, std::io::Cursor::new(shipped))?;
/// assert_eq!(replica.get(b"k").ok().flatten().as_deref(), Some(&b"v"[..]));
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # Errors
///
/// Returns `InvalidData` for a bad magic, an unknown version or a
/// malformed record, and `UnexpectedEof` when the stream is cut short.
pub fn load_snapshot_from<R: Read>(store: &mut Store, r: R) -> io::Result<()> {
    load_snapshot_filtered(store, r, |_| true)
}

/// [`load_snapshot_from`] with a key predicate: only records
/// whose key satisfies `keep` are loaded (skipped records are still
/// parsed to stay in frame). The single-source replica path broadcasts
/// one snapshot payload to every shard and each loads its own hash
/// slice — no intermediate store, no re-serialization.
///
/// ```
/// use kevy_store::{SetCondition, Store};
///
/// let mut primary = Store::new();
/// for key in [&b"user:1"[..], b"order:1"] {
///     primary.set(key, b"v".to_vec(), None, SetCondition::Always);
/// }
/// let mut shipped = Vec::new();
/// kevy_persist::write_snapshot_to(&primary, &mut shipped)?;
/// // this shard owns only the users
/// let mut shard = Store::new();
/// kevy_persist::load_snapshot_filtered(&mut shard, shipped.as_slice(), |k| k.starts_with(b"user:"))?;
/// assert_eq!(shard.dbsize(), 1);
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # Errors
///
/// The same as [`load_snapshot_from`].
pub fn load_snapshot_filtered<R: Read>(
    store: &mut Store,
    r: R,
    keep: impl Fn(&[u8]) -> bool,
) -> io::Result<()> {
    load_snapshot_with_aux(store, r, keep).map(drop)
}

/// [`load_snapshot_filtered`], returning the auxiliary frame the snapshot
/// carried beside the keyspace, if any (see
/// [`crate::SnapshotSource::aux_frame`]).
///
/// ```
/// let store = kevy_store::Store::new();
/// let mut image = Vec::new();
/// kevy_persist::write_snapshot_to(&store, &mut image)?;
/// let mut back = kevy_store::Store::new();
/// assert!(kevy_persist::load_snapshot_with_aux(&mut back, image.as_slice(), |_| true)?.is_none());
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # Errors
///
/// The same as [`load_snapshot_from`].
pub fn load_snapshot_with_aux<R: Read>(
    store: &mut Store,
    mut r: R,
    keep: impl Fn(&[u8]) -> bool,
) -> io::Result<Option<crate::Argv>> {
    let version = read_snapshot_header(&mut r)?;
    // v3+ stores absolute Unix-ms deadlines: the key is loaded without one
    // and then given it exactly, as PEXPIREAT gives it (one already past
    // removes the key, matching "expired key is gone"). v2 ttls are
    // remaining ms, loaded as they are.
    let absolute_ttl = version >= VERSION_ABSOLUTE_TTL;

    // In-load demotion: the loader drives entries straight
    // into the hot map, so a snapshot bigger than the tier budget must
    // spill inline — check the watermark every K records and drain once
    // more at EOF. A cheap no-op branch when tiering is off.
    let mut records: u64 = 0;
    loop {
        let op = read_u8(&mut r)?;
        if op == OP_EOF {
            store.demote_to_watermark();
            return crate::snapshot_aux::read_trailer(&mut r, store, &keep);
        }
        records += 1;
        if records.is_multiple_of(crate::REPLAY_DEMOTE_INTERVAL) {
            store.demote_to_watermark();
        }
        // Field-TTL records: no ttl/value framing of their own.
        if op == OP_HFTTL {
            load_hfttl_record(store, &mut r, &keep)?;
            continue;
        }
        let raw_ttl = read_ttl(&mut r)?;
        let key = read_bytes(&mut r)?;
        match raw_ttl.filter(|_| absolute_ttl) {
            Some(deadline) => {
                let name = key.clone();
                load_record(store, &mut r, op, version, key, None, &keep)?;
                store.expire_at_unix_ms(&name, deadline);
            }
            None => load_record(store, &mut r, op, version, key, raw_ttl, &keep)?,
        }
    }
}

/// Validate the magic + version header, skipping the (loader-side
/// advisory) v5+ feed cursor — restore tooling reads it via
/// [`read_snapshot_cursor`]. Returns the format version.
fn read_snapshot_header<R: Read>(r: &mut R) -> io::Result<u8> {
    let mut magic = [0u8; 8];
    r.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "kevy snapshot: bad magic"));
    }
    let version = read_u8(r)?;
    if !(VERSION_RELATIVE_TTL..=VERSION_SEG_STUB).contains(&version) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "kevy snapshot: bad version"));
    }
    if version >= VERSION_FEED_CURSOR {
        let mut cur = [0u8; 16];
        r.read_exact(&mut cur)?;
    }
    Ok(version)
}

/// One `OP_SEGSTUB` record: `[seq u32 LE][value_weight u32 LE]` — the
/// row re-enters the map as a seg-backed stub.
fn load_segstub_record<R: Read>(
    store: &mut Store,
    r: &mut R,
    key: Vec<u8>,
    keep: &impl Fn(&[u8]) -> bool,
) -> io::Result<()> {
    let mut seq = [0u8; 4];
    r.read_exact(&mut seq)?;
    let mut weight = [0u8; 4];
    r.read_exact(&mut weight)?;
    if !keep(&key) {
        return Ok(());
    }
    // the browser build keeps no row segments, so a snapshot that points
    // into them cannot be loaded there
    #[cfg(target_arch = "wasm32")]
    return {
        let _ = (store, seq, weight);
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot holds a cold-row record, and this target has no row segments",
        ))
    };
    #[cfg(not(target_arch = "wasm32"))]
    {
        store.load_row_stub(key, u32::from_le_bytes(seq), u32::from_le_bytes(weight));
        Ok(())
    }
}

/// One `OP_HFTTL` record: `[key][field][deadline_ms: u64 LE]`.
fn load_hfttl_record<R: Read>(
    store: &mut Store,
    r: &mut R,
    keep: &impl Fn(&[u8]) -> bool,
) -> io::Result<()> {
    let key = read_bytes(r)?;
    let field = read_bytes(r)?;
    let mut d = [0u8; 8];
    r.read_exact(&mut d)?;
    if keep(&key) {
        store.load_hash_field_ttl(&key, &field, u64::from_le_bytes(d));
    }
    Ok(())
}

/// Parse one value record's payload and insert it (when `keep(key)`).
/// Skipped records are still fully parsed to stay in frame.
// LOC-WAIVER: pure data-driven snapshot opcode dispatch — one
// load-call arm per opcode, no control flow beyond per-arm framing.
fn load_record<R: Read>(
    store: &mut Store,
    r: &mut R,
    op: u8,
    version: u8,
    key: Vec<u8>,
    ttl: Option<u64>,
    keep: &impl Fn(&[u8]) -> bool,
) -> io::Result<()> {
    match op {
        OP_STR => {
            let val = read_bytes(r)?;
            if keep(&key) {
                store.load_str(key, val, ttl);
            }
        }
        OP_HASH => {
            let fields = read_pair_vec(r)?;
            if keep(&key) {
                store.load_hash(key, fields, ttl);
            }
        }
        OP_LIST => {
            let items = read_bulk_vec(r)?;
            if keep(&key) {
                store.load_list(key, items, ttl);
            }
        }
        OP_SET => {
            let members = read_bulk_vec(r)?;
            if keep(&key) {
                store.load_set(key, members, ttl);
            }
        }
        OP_ZSET => {
            let pairs = read_zset_pairs(r)?;
            if keep(&key) {
                store.load_zset(key, pairs, ttl);
            }
        }
        OP_STREAM => load_stream_record(store, r, version, key, ttl, keep)?,
        OP_SEGSTUB => load_segstub_record(store, r, key, keep)?,
        OP_ARRAY => {
            let k = keep(&key);
            crate::array_fmt::load_array_record(store, r, key, ttl, k)?;
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("kevy snapshot: unknown opcode {other}"),
            ));
        }
    }
    Ok(())
}

/// One `OP_STREAM` payload: scalars, entries, and (v4+) the
/// consumer-group section — v2/v3 files predate groups-in-snapshot,
/// so they load with none.
fn load_stream_record<R: Read>(
    store: &mut Store,
    r: &mut R,
    version: u8,
    key: Vec<u8>,
    ttl: Option<u64>,
    keep: &impl Fn(&[u8]) -> bool,
) -> io::Result<()> {
    let last_ms = read_u64(r)?;
    let last_seq = read_u64(r)?;
    let mxd_ms = read_u64(r)?;
    let mxd_seq = read_u64(r)?;
    let entries_added = read_u64(r)?;
    let n = read_u32(r)? as usize;
    let mut entries = Vec::with_capacity(capped_capacity(n));
    for _ in 0..n {
        let ms = read_u64(r)?;
        let seq = read_u64(r)?;
        let fv = read_pair_vec(r)?;
        entries.push((ms, seq, fv));
    }
    let groups = if version >= VERSION { read_stream_groups(r)? } else { Vec::new() };
    if keep(&key) {
        store.load_stream(
            key,
            entries,
            (last_ms, last_seq),
            (mxd_ms, mxd_seq),
            entries_added,
            groups,
            ttl,
        );
    }
    Ok(())
}

/// `[len: u32 LE][bulk]*` — list items / set members.
fn read_bulk_vec<R: Read>(r: &mut R) -> io::Result<Vec<Vec<u8>>> {
    let n = read_u32(r)? as usize;
    let mut items = Vec::with_capacity(capped_capacity(n));
    for _ in 0..n {
        items.push(read_bytes(r)?);
    }
    Ok(items)
}

/// `[len: u32 LE][bulk, bulk]*` — hash fields / stream entry field-values.
fn read_pair_vec<R: Read>(r: &mut R) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let n = read_u32(r)? as usize;
    let mut pairs = Vec::with_capacity(capped_capacity(n));
    for _ in 0..n {
        let f = read_bytes(r)?;
        let v = read_bytes(r)?;
        pairs.push((f, v));
    }
    Ok(pairs)
}

/// `[len: u32 LE][bulk, f64-bits u64 LE]*` — zset (member, score) pairs.
fn read_zset_pairs<R: Read>(r: &mut R) -> io::Result<Vec<(Vec<u8>, f64)>> {
    let n = read_u32(r)? as usize;
    let mut pairs = Vec::with_capacity(capped_capacity(n));
    for _ in 0..n {
        let m = read_bytes(r)?;
        let score = f64::from_bits(read_u64(r)?);
        pairs.push((m, score));
    }
    Ok(pairs)
}

/// Loader-side twin of [`crate::snapshot_write::write_stream_groups`].
fn read_stream_groups<R: Read>(r: &mut R) -> io::Result<Vec<kevy_store::LoadedGroup>> {
    let n = read_u32(r)? as usize;
    let mut groups = Vec::with_capacity(capped_capacity(n));
    for _ in 0..n {
        let name = read_bytes(r)?;
        let last_delivered = (read_u64(r)?, read_u64(r)?);
        let nc = read_u32(r)? as usize;
        let mut consumers = Vec::with_capacity(capped_capacity(nc));
        for _ in 0..nc {
            let cname = read_bytes(r)?;
            consumers.push((cname, read_u64(r)?));
        }
        let np = read_u32(r)? as usize;
        let mut pel = Vec::with_capacity(capped_capacity(np));
        for _ in 0..np {
            let ms = read_u64(r)?;
            let seq = read_u64(r)?;
            let consumer = read_bytes(r)?;
            let delivery_time_ms = read_u64(r)?;
            // a count past 32 bits follows in the group reads record
            let delivery_count = u64::from(read_u32(r)?);
            pel.push((ms, seq, consumer, delivery_time_ms, delivery_count));
        }
        groups.push(kevy_store::LoadedGroup::new(name, last_delivered, consumers, pel));
    }
    Ok(groups)
}
