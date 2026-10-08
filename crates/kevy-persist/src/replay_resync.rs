//! The resync arm of the v2 replay. See
//! [`crate::replay::replay_aof_resync`] for the contract.

use std::fs::File;
use std::io::{self, Read, Seek};
use std::path::Path;

use crate::replay_walk::{ReplayStop, Sink, V2Walk, apply_record};

/// The resync arm of [`stream_v2`]: corruption is the rare path and the
/// rescan needs random access, so slice-load the remainder (O(damaged
/// remainder) memory, only on damaged files) and hop from valid record
/// to valid record.
pub(crate) fn resync_fallback(
    path: &Path,
    w: &mut V2Walk,
    apply: &mut Option<Sink<'_>>,
    ranges: &mut Vec<(u64, u64)>,
) -> io::Result<()> {
    let mut rest = Vec::new();
    let mut f = File::open(path)?;
    f.seek(io::SeekFrom::Start(w.pos))?;
    f.read_to_end(&mut rest)?;
    let base = w.pos;
    let (local_end, ended_torn) = resync_slice(&rest, base, w, apply, ranges);
    w.pos = base + local_end;
    // Re-tag for the summary: the file WAS corrupt (the report keeps that
    // truth), but the tail came back — the WARN carries the skipped ranges.
    w.stop = if ended_torn { ReplayStop::TruncatedTail } else { ReplayStop::Clean };
    if !ranges.is_empty() {
        eprintln!(
            "kevy WARN: AOF {} resync skipped {} corrupt range(s) totalling {} bytes \
             and recovered the records after them; the bad bytes stay in place \
             until the next rewrite compacts them away.",
            path.display(),
            ranges.len(),
            ranges.iter().map(|(a, b)| b - a).sum::<u64>(),
        );
    }
    Ok(())
}

/// The resync walk over the damaged remainder (`rest` starts at absolute
/// offset `base`, positioned AT the first corrupt record). Hops to each
/// next valid record via [`crate::record::resync_scan`], replays the good
/// runs the way the clean walk does — transaction markers included — and
/// records every skipped `(abs_start, abs_end)` range. A transaction open
/// when a range is skipped is dropped and counted: its commit may have
/// been in the skipped bytes. Returns (local end of the last good record,
/// ended-torn?).
fn resync_slice(
    rest: &[u8],
    base: u64,
    w: &mut V2Walk,
    apply: &mut Option<Sink<'_>>,
    ranges: &mut Vec<(u64, u64)>,
) -> (u64, bool) {
    let mut good_end = 0usize; // local offset after the last applied record
    let mut scan_from = 1usize; // the corrupt record starts at 0
    let mut args = kevy_resp::Argv::default();
    loop {
        let Some(g) = crate::record::resync_scan(rest, scan_from) else {
            // Nothing valid ahead — the remainder past good_end is either
            // the corrupt region + torn tail or empty.
            return (good_end as u64, true);
        };
        ranges.push((base + good_end as u64, base + g as u64));
        if w.txn.take().is_some() {
            w.txn_discarded += 1;
        }
        let mut at = g;
        loop {
            match crate::record::next_record(rest, at) {
                crate::record::RecordStep::Ok { payload, consumed } => {
                    w.pos = base + at as u64;
                    let len = (consumed - 8) as u32;
                    if !apply_record(payload, len, &mut args, apply, w) {
                        scan_from = at + 1;
                        break;
                    }
                    at += consumed;
                    good_end = at;
                }
                crate::record::RecordStep::Truncated => {
                    return (good_end as u64, at < rest.len());
                }
                crate::record::RecordStep::Corrupt => {
                    scan_from = at + 1;
                    break;
                }
            }
        }
    }
}
