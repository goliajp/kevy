//! `MSETEX`: with `NX` / `XX` each key is looked up under its own shard's
//! lock, then each shard's pairs are written under its lock with the one
//! absolute deadline the call was read with — not atomic across shards,
//! as on the server. Each shard records what it wrote.

use kevy_resp::encode_integer;
use kevy_verbs::msetex::{MsetCond, parse_msetex, write_msetex};

use super::Args;
use crate::store::{Store, ensure_writable};
use crate::store_glue::commit_write;

/// `MSETEX`; `false` = verb not in this group.
pub(super) fn dispatch(s: &Store, up: &[u8], argv: &[Vec<u8>], out: &mut Vec<u8>) -> bool {
    if up != b"MSETEX" {
        return false;
    }
    let parsed = (argv.len() >= 4).then(|| parse_msetex(&Args::new(argv)));
    let Some(Ok(m)) = parsed else {
        // the command itself answers a malformed call
        return super::shared::dispatch(s, up, argv, out);
    };
    if let Err(e) = ensure_writable(s) {
        super::kevy_err(out, &e);
        return true;
    }
    let pairs: Vec<(&[u8], &[u8])> =
        argv[m.pairs].chunks(2).map(|p| (p[0].as_slice(), p[1].as_slice())).collect();
    let exists = |k: &[u8]| s.wshard(k).store.key_exists(k);
    let holds = match m.cond {
        MsetCond::Nx => !pairs.iter().any(|p| exists(p.0)),
        MsetCond::Xx => pairs.iter().all(|p| exists(p.0)),
        _ => true,
    };
    if !holds {
        encode_integer(out, 0);
        return true;
    }
    let n = s.shards.len();
    let mut by_shard: Vec<Vec<(&[u8], &[u8])>> = vec![Vec::new(); n];
    for &(k, v) in &pairs {
        by_shard[crate::shard::shard_idx(k, n)].push((k, v));
    }
    for (i, group) in by_shard.iter().enumerate().filter(|(_, g)| !g.is_empty()) {
        let mut g = crate::store::lock_write(&s.shards[i]);
        for frame in write_msetex(&mut g.store, group, m.ttl) {
            let parts: Vec<&[u8]> = frame.iter().map(Vec::as_slice).collect();
            if let Err(e) = commit_write(&mut g, &parts) {
                super::kevy_err(out, &e);
                return true;
            }
        }
    }
    encode_integer(out, 1);
    true
}
