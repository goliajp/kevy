//! Arrays in the two persistence forms. A snapshot record (`OP_ARRAY`)
//! is `[cursor u64 LE][n u64 LE]` then `n` times `[index u64 LE][bulk]`,
//! indices ascending. A rewritten log holds `ARMSET` commands (index and
//! value pairs, chunked like every other collection) and, when the cursor
//! is not at 0, an `ARSEEK`.
//!
//! The record is an ordinary keyspace opcode, so a snapshot without an
//! array is byte-identical to one from before arrays existed; a reader
//! from before them stops at the first array with "unknown opcode"
//! rather than loading the keyspace without it.

use std::io::{self, Read, Write};

use kevy_store::{ArrayData, Store};

use crate::rewrite_chunk::write_verb_items;
use crate::snapshot_fmt::{read_bytes, read_u64, write_bytes};

/// The snapshot payload of one array.
pub(crate) fn write_array_payload<W: Write>(w: &mut W, a: &ArrayData) -> io::Result<()> {
    w.write_all(&a.cursor().to_le_bytes())?;
    w.write_all(&a.count().to_le_bytes())?;
    let mut text = Vec::new();
    for (i, v) in a.range(0, kevy_store::ARRAY_MAX_INDEX) {
        w.write_all(&i.to_le_bytes())?;
        write_bytes(w, kevy_store::array_text(v, &mut text))?;
    }
    Ok(())
}

/// Read one array payload; install it when `keep`. A skipped record is
/// still read to stay in frame.
pub(crate) fn load_array_record<R: Read>(
    store: &mut Store,
    r: &mut R,
    key: Vec<u8>,
    ttl: Option<u64>,
    keep: bool,
) -> io::Result<()> {
    let cursor = read_u64(r)?;
    let n = read_u64(r)?;
    let mut items = Vec::with_capacity(crate::snapshot_fmt::capped_capacity(n as usize));
    for _ in 0..n {
        let i = read_u64(r)?;
        if i > kevy_store::ARRAY_MAX_INDEX {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "kevy snapshot: array index out of range",
            ));
        }
        items.push((i, read_bytes(r)?));
    }
    if keep {
        store.load_array(key, items, cursor, ttl);
    }
    Ok(())
}

/// One array as the commands that rebuild it.
pub(crate) fn array_as_commands<W: Write>(
    w: &mut W,
    key: &[u8],
    a: &ArrayData,
    fmt: crate::AofFormat,
    scratch: &mut Vec<u8>,
) -> io::Result<()> {
    let pairs = a
        .range(0, kevy_store::ARRAY_MAX_INDEX)
        .flat_map(|(i, v)| [i.to_string().into_bytes(), text_of(v)]);
    write_verb_items(w, b"ARMSET", key, 2, pairs, fmt, scratch)?;
    if a.cursor() != 0 {
        write_verb_items(
            w,
            b"ARSEEK",
            key,
            1,
            [a.cursor().to_string().into_bytes()],
            fmt,
            scratch,
        )?;
    }
    Ok(())
}

/// The text of an array value, owned.
fn text_of(v: kevy_store::ArrayValue<'_>) -> Vec<u8> {
    kevy_store::array_text(v, &mut Vec::new()).to_vec()
}
