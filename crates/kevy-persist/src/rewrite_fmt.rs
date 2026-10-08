//! AOF-rewrite serialization: render the live keyspace as the minimal set of
//! RESP write commands that reconstruct it (`BGREWRITEAOF`'s output), plus the
//! shared multi-bulk frame writer / size estimator the live append path uses.
//!
//! TTL is emitted as an absolute `PEXPIREAT` deadline so a replay
//! reconstructs the original instant rather than re-anchoring to
//! replay-time (which would silently extend every TTL by the key's age).

use crate::SNAPSHOT_BUF_CAP;
use kevy_resp::ArgvView;

use crate::rewrite_chunk::write_verb_items;
use kevy_store::Value;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;

/// Write one command in the image's format: bare multibulk (v1) or a
/// checksummed record envelope (v2).
pub(crate) fn emit<W: Write, A: kevy_resp::ArgvView + ?Sized>(
    w: &mut W,
    args: &A,
    fmt: crate::AofFormat,
    scratch: &mut Vec<u8>,
) -> io::Result<()> {
    match fmt {
        crate::AofFormat::V1 => write_multibulk(w, args),
        crate::AofFormat::V2 => crate::record::write_record_multibulk(w, args, scratch),
    }
}

/// Whether `value` is a seg-backed stub, its segment noted. Its row's data
/// does NOT re-enter the log — the segment's trailing SEGMENTED frame
/// re-establishes the stub at replay (demote-or-insert).
fn noted_seg_stub(value: &kevy_store::Value, cold_seqs: &mut Vec<u32>) -> bool {
    let kevy_store::Value::Cold(c) = value else { return false };
    let Some((seq, _)) = c.seg_parts() else { return false };
    if !cold_seqs.contains(&seq) {
        cold_seqs.push(seq);
    }
    true
}

/// Serialize `src`'s whole state to a fresh compacted AOF at `path`
/// (fsynced): the rewrite image — always the v2 checksummed-record
/// format, prefixed with [`crate::AOF2_MAGIC`] like a fresh
/// `Aof::open` file, so BGREWRITEAOF-produced files replay the same way
/// live-appended ones do. `src` is a live `Store` or a frozen
/// [`kevy_store::SnapshotView`]. Returns the keys written and the file's
/// size.
///
/// The COW rewrite path calls it from a background thread:
/// [`crate::Aof::begin_view_rewrite`] starts the tee, this serializes the
/// frozen view to the temp file off-thread, and
/// `finish_concurrent_rewrite` swaps it in.
///
/// ```
/// use kevy_store::{SetCondition, Store};
///
/// let mut store = Store::new();
/// store.set(b"k", b"v".to_vec(), None, SetCondition::Always);
/// let dir = kevy_tmpdir::unique_dir("dump-aof-doc");
/// let path = dir.join("compact.aof");
/// let stats = kevy_persist::dump_aof(&path, &store)?;
/// assert_eq!((stats.keys, stats.bytes), (1, std::fs::metadata(&path)?.len()));
/// let replayed = kevy_persist::replay_aof_quiet(&path, Default::default(), |_| {})?;
/// assert_eq!(replayed.commands, 1);
/// # std::fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # Errors
///
/// Returns the I/O error from creating, writing or syncing `path`, and an
/// error when a value cannot be serialized, such as a cold value the
/// source did not materialize.
pub fn dump_aof<S: crate::SnapshotSource>(path: &Path, src: &S) -> io::Result<crate::RewriteStats> {
    // Drop-behind stride — a multi-GB image left dirty floods the page
    // cache into direct reclaim inside the server's own fault paths
    const DROP_BEHIND: u64 = 64 << 20;
    let f = File::create(path)?;
    let mut w = BufWriter::with_capacity(SNAPSHOT_BUF_CAP, f);
    let mut scratch = Vec::new();
    w.write_all(crate::record::AOF2_MAGIC)?;
    crate::log_base::write_image_base(&mut w, &mut scratch)?;
    let mut keys = 0u64;
    let mut err: Option<io::Error> = None;
    let mut cold_seqs: Vec<u32> = Vec::new();
    let mut since_drop: u64 = 0;
    crate::iterate_checked(|| {
        src.for_each_entry_at(|key, value, deadline| {
            if err.is_some() {
                return;
            }
            if noted_seg_stub(value, &mut cold_seqs) {
                return;
            }
            if let Err(e) = write_value_as_commands(
                &mut w,
                key,
                value,
                deadline,
                crate::AofFormat::V2,
                &mut scratch,
            ) {
                err = Some(e);
            } else {
                keys += 1;
                // scratch underestimates multi-frame values ⇒ drops only more often.
                since_drop = since_drop.saturating_add(scratch.len() as u64);
                if since_drop >= DROP_BEHIND {
                    since_drop = 0;
                    crate::dump_cache::drop_behind_step(&mut w);
                }
            }
        })
    })?;
    if let Some(e) = err {
        return Err(e);
    }
    finish_dump(w, src, &cold_seqs, &mut scratch, keys)
}

/// `dump_aof`'s tail: trailing hash-TTL + SEGMENTED frames, final
/// flush + fsync, size readout. Split for the 50-LOC rule.
fn finish_dump<S: crate::SnapshotSource>(
    mut w: BufWriter<File>,
    src: &S,
    cold_seqs: &[u32],
    scratch: &mut Vec<u8>,
    keys: u64,
) -> io::Result<crate::RewriteStats> {
    write_hash_ttl_frames(&mut w, src, crate::AofFormat::V2, scratch)?;
    crate::segmented::write_segmented_frames(&mut w, src, cold_seqs, scratch)?;
    if let Some(frame) = src.aux_frame() {
        emit(&mut w, &frame, crate::AofFormat::V2, scratch)?;
    }
    let mut err = None;
    crate::snapshot_stamps::for_each_frame(src, |f| {
        if err.is_none() {
            err = emit(&mut w, f, crate::AofFormat::V2, scratch).err();
        }
    });
    if let Some(e) = err {
        return Err(e);
    }
    w.flush()?;
    let inner = w.into_inner().map_err(|e| io::Error::other(e.to_string()))?;
    let bytes = inner.metadata().map_or(0, |m| m.len());
    inner.sync_all()?;
    Ok(crate::RewriteStats { keys, bytes })
}

/// Hash field TTLs re-emitted as absolute HPEXPIREAT frames (after the
/// HSETs that recreate their fields).
pub(crate) fn write_hash_ttl_frames<W: Write, S: crate::SnapshotSource>(
    w: &mut W,
    src: &S,
    fmt: crate::AofFormat,
    scratch: &mut Vec<u8>,
) -> io::Result<()> {
    let mut err: Option<io::Error> = None;
    src.for_each_hash_ttl(|key, field, deadline_ms| {
        if err.is_some() {
            return;
        }
        let ms = deadline_ms.to_string();
        let mut argv = kevy_resp::Argv::with_capacity(6, 0);
        argv.push(b"HPEXPIREAT");
        argv.push(key);
        argv.push(ms.as_bytes());
        argv.push(b"FIELDS");
        argv.push(b"1");
        argv.push(field);
        if let Err(e) = emit(w, &argv, fmt, scratch) {
            err = Some(e);
        }
    });
    match err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Emit one (or two, if TTL'd) RESP write commands that, when replayed,
/// reconstruct `key`'s `value` and TTL exactly.
///
/// Marked `#[cold]` — AOF rewrite only runs on `BGREWRITEAOF`
/// or `auto-aof-rewrite-percentage`, never on the live write path.
/// The full type-switch over `Value` variants is ~9 KB; pushing it
/// off the hot iTLB pages around `start_command` is the point.
#[cold]
// LOC-WAIVER: pure per-Value-variant dispatch table — one arm per
// stored type mapping it to its canonical rewrite verb; no control flow.
pub(crate) fn write_value_as_commands<W: Write>(
    w: &mut W,
    key: &[u8],
    value: &Value,
    deadline: Option<u64>,
    fmt: crate::AofFormat,
    scratch: &mut Vec<u8>,
) -> io::Result<()> {
    match value {
        // Every SnapshotSource materializes cold values from the
        // (pinned) vlog before yielding them, so a stub here means a
        // producer bypassed the source contract. Failing the rewrite is
        // the only honest outcome — a skip would silently drop the value
        // from the sole durability truth.
        Value::Cold(_) => {
            return Err(io::Error::other(
                "cold stub reached the AOF rewrite — SnapshotSource must materialize",
            ));
        }
        Value::Str(s) => write_verb_items(w, b"SET", key, 1, [s.to_vec()], fmt, scratch)?,
        // persist Int as the canonical ASCII bytes; replay's SET
        // auto-detects it back to Int via parse_canonical_i64.
        Value::Int(n) => {
            write_verb_items(w, b"SET", key, 1, [n.to_string().into_bytes()], fmt, scratch)?
        }
        // Arc-bulk serialises via the same SET argv path; replay picks
        // ArcBulk again for > BULK_THRESHOLD bytes.
        Value::ArcBulk(a) => {
            write_verb_items(w, b"SET", key, 1, [a.as_ref().to_vec()], fmt, scratch)?
        }
        Value::Hash(h) => {
            let fv = h.iter().flat_map(|(f, v)| [f.to_vec(), v.to_vec()]);
            write_verb_items(w, b"HSET", key, 2, fv, fmt, scratch)?;
        }
        // inline hash / list / zset rewrite to the same HSET / RPUSH
        // / ZADD forms as their heap-backed twins; replay re-runs the
        // encoding switch so small values land inline again.
        Value::SmallHashInline(h) => {
            let fv = h.iter().flat_map(|(f, v)| [f.to_vec(), v.to_vec()]);
            write_verb_items(w, b"HSET", key, 2, fv, fmt, scratch)?;
        }
        // A declared row rewrites to the same HSET a client would have sent:
        // the log is a command stream, so replay rebuilds the packed form by
        // running the declaration again. Nothing about the encoding reaches
        // the file, which is why the packed row needs no format version.
        Value::PackedRow(r) => {
            let fv = r
                .fields()
                .map(|(f, v)| (f.to_vec(), v.to_vec()))
                .collect::<Vec<_>>()
                .into_iter()
                .flat_map(|(f, v)| [f, v]);
            write_verb_items(w, b"HSET", key, 2, fv, fmt, scratch)?;
        }
        Value::SegHash(h) => {
            let fv = h.iter().flat_map(|(f, v)| [f.to_vec(), v.to_vec()]);
            write_verb_items(w, b"HSET", key, 2, fv, fmt, scratch)?;
        }
        Value::List(l) => write_verb_items(w, b"RPUSH", key, 1, l.iter().cloned(), fmt, scratch)?,
        Value::SegList(l) => {
            write_verb_items(w, b"RPUSH", key, 1, l.iter().cloned(), fmt, scratch)?;
        }
        Value::SmallListInline(l) => {
            write_verb_items(w, b"RPUSH", key, 1, l.iter().map(<[u8]>::to_vec), fmt, scratch)?;
        }
        // inline-encoded set rewrites to the same SADD command form
        // as the heap-backed `Value::Set`; replaying through the live SADD
        // handler re-runs the encoding switch (small → inline, big → KevySet).
        Value::Set(s) => {
            write_verb_items(
                w,
                b"SADD",
                key,
                1,
                s.iter().map(kevy_store::SmallBytes::to_vec),
                fmt,
                scratch,
            )?;
        }
        Value::SegSet(s) => {
            write_verb_items(
                w,
                b"SADD",
                key,
                1,
                s.keys().map(kevy_store::SmallBytes::to_vec),
                fmt,
                scratch,
            )?;
        }
        Value::SmallSetInline(s) => {
            write_verb_items(w, b"SADD", key, 1, s.iter().map(<[u8]>::to_vec), fmt, scratch)?;
        }
        Value::ZSet(z) => {
            let ms = z.ordered().flat_map(|(m, sc)| [fmt_zset_score(sc), m.to_vec()]);
            write_verb_items(w, b"ZADD", key, 2, ms, fmt, scratch)?;
        }
        Value::SegZSet(z) => {
            let ms = z.ordered().flat_map(|(m, sc)| [fmt_zset_score(sc), m.to_vec()]);
            write_verb_items(w, b"ZADD", key, 2, ms, fmt, scratch)?;
        }
        Value::SmallZSetInline(z) => {
            let ms = z.iter().flat_map(|(m, sc)| [fmt_zset_score(sc), m.to_vec()]);
            write_verb_items(w, b"ZADD", key, 2, ms, fmt, scratch)?;
        }
        Value::Stream(s) => {
            _ = crate::rewrite_stream_fmt::stream_as_commands(w, key, s, fmt, scratch)?
        }
        Value::Array(a) => crate::array_fmt::array_as_commands(w, key, a, fmt, scratch)?,
    }
    write_pexpireat(w, key, deadline, fmt, scratch)
}

/// The deadline (Unix ms) as an absolute `PEXPIREAT`, so a replay of the
/// rewritten AOF reconstructs the original instant instead of re-anchoring
/// to replay-time (which would silently extend the TTL).
fn write_pexpireat<W: Write>(
    w: &mut W,
    key: &[u8],
    deadline: Option<u64>,
    fmt: crate::AofFormat,
    scratch: &mut Vec<u8>,
) -> io::Result<()> {
    let Some(deadline) = deadline else { return Ok(()) };
    write_verb_items(w, b"PEXPIREAT", key, 1, [deadline.to_string().into_bytes()], fmt, scratch)
}

/// A sorted-set score as ZSCORE prints it, digits that read back to the
/// same double: an integer as itself, anything else in the shortest
/// plain or scientific form (`1e-20`, `1.5e+300`).
fn fmt_zset_score(s: f64) -> Vec<u8> {
    let mut out = Vec::with_capacity(24);
    kevy_resp::write_double(&mut out, s);
    out
}

/// Cheap byte-count estimator for a single multi-bulk frame:
/// `*<n>\r\n` + per-arg `$<len>\r\n<bytes>\r\n`. No allocation, no
/// double-pass — accurate to within a couple of bytes per arg.
pub(crate) fn estimate_multibulk_bytes<A: ArgvView + ?Sized>(args: &A) -> u64 {
    let mut n: u64 = 3 + u64::from(decimal_digits(args.len() as u64));
    for i in 0..args.len() {
        let a = &args[i];
        n += 3 + u64::from(decimal_digits(a.len() as u64)) + a.len() as u64 + 2;
    }
    n
}

#[inline]
fn decimal_digits(mut x: u64) -> u32 {
    if x == 0 {
        return 1;
    }
    let mut d = 0;
    while x > 0 {
        d += 1;
        x /= 10;
    }
    d
}

/// Encode one command as a RESP multi-bulk frame (`*<n>\r\n` then
/// `$<len>\r\n<bytes>\r\n` per argument) — the exact byte shape
/// [`Aof::append`](crate::Aof::append) writes and
/// [`replay_aof`](crate::replay_aof) parses back. Public so external AOF
/// producers (host-mediated persistence pumps) emit frames byte-compatible
/// with kevy-written logs.
///
/// ```
/// use kevy_persist::{Argv, write_multibulk};
///
/// let mut frame = Vec::new();
/// write_multibulk(&mut frame, &Argv::from(vec![b"GET".to_vec(), b"k".to_vec()]))?;
/// assert_eq!(frame, b"*2\r\n$3\r\nGET\r\n$1\r\nk\r\n");
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # Errors
///
/// Returns the I/O error from writing to `w`.
pub fn write_multibulk<W: Write, A: ArgvView + ?Sized>(mut w: W, args: &A) -> io::Result<()> {
    write!(w, "*{}\r\n", args.len())?;
    for i in 0..args.len() {
        let a = &args[i];
        write!(w, "${}\r\n", a.len())?;
        w.write_all(a)?;
        w.write_all(b"\r\n")?;
    }
    Ok(())
}

/// Parity manifest: every verb the AOF rewrite emits.
/// Cross-checked against `kevy_resp::ops_table` below.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const REWRITE_EMIT_VERBS: &[&str] = &[
    "SET",
    "HSET",
    "RPUSH",
    "SADD",
    "ZADD",
    "PEXPIREAT",
    "HPEXPIREAT",
    "XADD",
    "XSETID",
    "XGROUP",
    "XCLAIM",
    "XNACK",
    "XINTERNAL.PENDING",
    "XINTERNAL.CONSUMERSEEN",
    "XINTERNAL.STAMPS",
    "ARMSET",
    "ARSEEK",
];

#[cfg(test)]
mod op_table_parity {
    use super::REWRITE_EMIT_VERBS;
    use kevy_resp::ops_table::{CONSUMER_SEEN, PENDING, STAMPS, ops_with, surface};
    use std::collections::BTreeSet;

    #[test]
    fn rewrite_manifest_matches_table() {
        let m: BTreeSet<&str> = REWRITE_EMIT_VERBS.iter().copied().collect();
        let t: BTreeSet<&str> = ops_with(surface::REWRITE).into_iter().collect();
        assert_eq!(
            m, t,
            "rewrite emit set != OP_TABLE REWRITE flags — update both when changing rewrite_fmt"
        );
    }

    #[test]
    fn rewrite_manifest_verbs_have_source_literals() {
        // the emitters only, and byte literals or the internal verbs'
        // constants only: the manifest above spells every verb as a `"…"`
        // string and would vouch for itself
        let src = [
            include_str!("rewrite_fmt.rs"),
            include_str!("rewrite_stream_fmt.rs"),
            include_str!("array_fmt.rs"),
            include_str!("snapshot_stamps.rs"),
        ]
        .concat();
        let internal = [(PENDING, "PENDING"), (CONSUMER_SEEN, "CONSUMER_SEEN"), (STAMPS, "STAMPS")];
        for v in REWRITE_EMIT_VERBS {
            let spelled = match internal.iter().find(|(verb, _)| verb == v) {
                Some((_, name)) => format!("ops_table::{name}.as_bytes()"),
                None => format!("b\"{v}\""),
            };
            assert!(
                src.contains(&spelled),
                "REWRITE_EMIT_VERBS lists {v} but no rewrite emitter writes it"
            );
        }
    }
}
