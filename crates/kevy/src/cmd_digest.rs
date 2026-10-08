//! `PREFIX.DIGEST <prefix>`: order-insensitive checksum of a
//! prefix's rows for migration verification (kevy-cli digest / diff).
//! Rides the extension fan-out; per-shard XOR of each row's
//! [`kevy_store::Store::digest`], reduce XORs shards.

use kevy_store::Store;

use crate::cmd_index_query::{ST_BADARGS, ST_OK};

/// Keys held at once while a shard sweeps its prefix.
const DIGEST_BATCH: usize = 1024;

/// Per-shard half: `[ST_OK][count u64][xor u64]`.
pub(crate) fn extension_op(store: &mut Store, argv: &[Vec<u8>]) -> Vec<u8> {
    let Some(prefix) = argv.get(1) else {
        return vec![ST_BADARGS];
    };
    // The digest sweep is a bulk read — inside the peek scope a
    // cold row costs ONE record read (whole-value decode), never
    // promotes and never advances the 2nd-touch gate (a full-prefix
    // digest must not thrash the hot tier). The keys are walked a batch
    // at a time rather than copied: a copy of ten million keys held about
    // 200 MB for the length of the sweep. The sweep inserts nothing and
    // runs in one op, so the table cannot grow under it and each key is
    // visited once.
    let (count, xor) = store.peek_scope(|s| {
        let mut walk = crate::key_walk::KeyWalk::new(prefix);
        let (mut count, mut xor) = (0u64, 0u64);
        while !walk.is_done() {
            for key in walk.next_batch(s, DIGEST_BATCH) {
                xor ^= s.digest(&key);
                count += 1;
            }
        }
        (count, xor)
    });
    let mut chunk = vec![ST_OK];
    chunk.extend_from_slice(&count.to_le_bytes());
    chunk.extend_from_slice(&xor.to_le_bytes());
    chunk
}

/// Origin reduce: XOR shards, sum counts → `[count, hex64]`.
pub(crate) fn extension_reduce(chunks: Vec<Vec<u8>>) -> Vec<u8> {
    let mut out = Vec::new();
    let (mut count, mut xor) = (0u64, 0u64);
    for c in &chunks {
        if c.first() != Some(&ST_OK) || c.len() < 17 {
            kevy_resp::encode_error(&mut out, "ERR bad PREFIX.DIGEST arguments");
            return out;
        }
        count +=
            u64::from_le_bytes(c[1..9].try_into().expect("the c.len() < 17 guard returned above"));
        xor ^=
            u64::from_le_bytes(c[9..17].try_into().expect("the c.len() < 17 guard returned above"));
    }
    kevy_resp::encode_array_len(&mut out, 2);
    kevy_resp::encode_integer(&mut out, count as i64);
    kevy_resp::encode_bulk(&mut out, format!("{xor:016x}").as_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sweep_counts_and_digests_every_row_once_across_batches() {
        let mut s = Store::new();
        for i in 0..5_000u32 {
            let k = format!("row:{i}");
            s.hset(k.as_bytes(), &[(b"f".as_slice(), format!("v{i}").as_bytes())]).unwrap();
        }
        for i in 0..300u32 {
            s.set(
                format!("other:{i}").as_bytes(),
                b"x".to_vec(),
                None,
                kevy_store::SetCondition::Always,
            );
        }
        let want = (0..5_000u32).fold(0u64, |x, i| x ^ s.digest(format!("row:{i}").as_bytes()));
        let chunk = extension_op(&mut s, &[b"PREFIX.DIGEST".to_vec(), b"row:".to_vec()]);
        assert_eq!(chunk[0], ST_OK);
        assert_eq!(u64::from_le_bytes(chunk[1..9].try_into().unwrap()), 5_000);
        assert_eq!(u64::from_le_bytes(chunk[9..17].try_into().unwrap()), want);
    }
}
