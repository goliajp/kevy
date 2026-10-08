//! Row write stamps (see `kevy_store::Store::row_stamp`) carried beside
//! the keyspace.
//!
//! In a snapshot they are `OP_STAMPS` records after `OP_EOF`, the aux
//! frame and the group reads, `[n u32 LE]([key][secs u32 LE])*`, up to
//! [`CHUNK`] keys each; a reader from before them stops at `OP_EOF`. In a
//! rewritten log they are `XINTERNAL.STAMPS key secs …` frames, which a
//! version from before them refuses as an unknown command and replays on
//! past.

use std::io::{self, Read, Write};

use kevy_store::Store;

use crate::snapshot_fmt::{OP_STAMPS, read_bytes, read_u32, write_bytes};
use crate::{Argv, SnapshotSource};

/// Keys a record or frame carries at most.
const CHUNK: usize = 4096;

/// Write `src`'s stamps as snapshot records.
pub(crate) fn write<W: Write, S: SnapshotSource>(w: &mut W, src: &S) -> io::Result<()> {
    let mut chunk: Vec<(Vec<u8>, u32)> = Vec::new();
    let mut err = None;
    let flush = |w: &mut W, chunk: &mut Vec<(Vec<u8>, u32)>| -> io::Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        w.write_all(&[OP_STAMPS])?;
        w.write_all(&(chunk.len() as u32).to_le_bytes())?;
        for (k, secs) in chunk.drain(..) {
            write_bytes(w, &k)?;
            w.write_all(&secs.to_le_bytes())?;
        }
        Ok(())
    };
    src.for_each_row_stamp(|k, secs| {
        chunk.push((k.to_vec(), secs));
        if chunk.len() == CHUNK && err.is_none() {
            err = flush(w, &mut chunk).err();
        }
    });
    match err {
        Some(e) => Err(e),
        None => flush(w, &mut chunk),
    }
}

/// Read one `OP_STAMPS` record (the opcode already consumed) and set the
/// stamps of the keys `keep` admits.
pub(crate) fn read_and_apply<R: Read>(
    r: &mut R,
    store: &mut Store,
    keep: &impl Fn(&[u8]) -> bool,
) -> io::Result<()> {
    let n = read_u32(r)?;
    for _ in 0..n {
        let key = read_bytes(r)?;
        let secs = read_u32(r)?;
        if keep(&key) {
            store.set_row_stamp(&key, secs);
        }
    }
    Ok(())
}

/// `src`'s stamps as `XINTERNAL.STAMPS` frames, handed to `f` one by one.
pub(crate) fn for_each_frame<S: SnapshotSource>(src: &S, mut f: impl FnMut(&Argv)) {
    let verb = kevy_resp::ops_table::STAMPS.as_bytes().to_vec();
    let mut parts = vec![verb.clone()];
    src.for_each_row_stamp(|k, secs| {
        parts.push(k.to_vec());
        parts.push(secs.to_string().into_bytes());
        if parts.len() > CHUNK * 2 {
            f(&Argv::from(std::mem::replace(&mut parts, vec![verb.clone()])));
        }
    });
    if parts.len() > 1 {
        f(&Argv::from(parts));
    }
}

#[cfg(test)]
mod tests {
    use kevy_store::Store;

    fn stamped(n: u32) -> Store {
        let mut s = Store::new();
        s.set_stamped_prefixes(vec![b"t:".to_vec()]);
        for i in 0..n {
            s.set_stamp_clock(1_000 + i);
            s.hset(format!("t:{i}").as_bytes(), &[(b"f", b"v")]).unwrap();
        }
        s.hset(b"untimed", &[(b"f", b"v")]).unwrap();
        s
    }

    fn stamps(s: &mut Store, n: u32) -> Vec<Option<u32>> {
        (0..n).map(|i| s.row_stamp(format!("t:{i}").as_bytes())).collect()
    }

    /// More keys than a record holds, through the store and through a
    /// frozen view, come back with their stamps; an unstamped key stays so.
    #[test]
    fn a_snapshot_carries_the_stamps() {
        let n = super::CHUNK as u32 + 10;
        let mut src = stamped(n);
        let want = stamps(&mut src, n);
        assert!(want.iter().all(|s| s.is_some_and(|s| s >= 1_000)));
        for view in [false, true] {
            let mut image = Vec::new();
            if view {
                crate::write_snapshot_to(&src.collect_snapshot(), &mut image).unwrap();
            } else {
                crate::write_snapshot_to(&src, &mut image).unwrap();
            }
            let mut back = Store::new();
            crate::load_snapshot_with_aux(&mut back, image.as_slice(), |_| true).unwrap();
            assert_eq!(stamps(&mut back, n), want, "view {view}");
            assert_eq!(back.row_stamp(b"untimed"), Some(0));
        }
    }

    /// A rewritten log's frames name every stamped key with its second.
    #[test]
    fn the_rewrite_frames_name_every_stamp() {
        let n = super::CHUNK as u32 * 2 + 1;
        let src = stamped(n);
        let mut pairs = 0;
        let mut frames = 0;
        super::for_each_frame(&src, |f| {
            frames += 1;
            assert_eq!(f.get(0), Some(kevy_resp::ops_table::STAMPS.as_bytes()));
            pairs += (f.len() - 1) / 2;
        });
        assert_eq!((pairs, frames), (n as usize, 3));
    }
}
