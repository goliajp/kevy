//! Clock records: while the store keeps write stamps, every record in the
//! AOF and the replication stream is preceded by `XINTERNAL.CLOCK unix-ms`
//! whenever the store's clock has moved since the last one on that stream,
//! so a replay or a replica dates the writes after it by when they were
//! made. At most one a second per stream; none at all without stamps.

use kevy_resp::{Argv, ArgvView};

use crate::Commands;
use crate::shard::Shard;

/// `XINTERNAL.CLOCK ms`, carrying the stamped prefixes too when the
/// stream has not had these yet: each shard's log and stream then date its
/// own writes, whatever the other shards' replays have reached.
fn clock_frame(secs: u32, prefixes: Option<&[Vec<u8>]>) -> Argv {
    let ms = (u64::from(secs) * 1000).to_string();
    let mut parts = vec![kevy_resp::ops_table::CLOCK.as_bytes().to_vec(), ms.into_bytes()];
    if let Some(p) = prefixes {
        parts.push(b"PREFIXES".to_vec());
        parts.extend(p.iter().cloned());
    }
    Argv::from(parts)
}

fn is_clock<A: ArgvView + ?Sized>(args: &A) -> bool {
    args.get(0).is_some_and(|v| v == kevy_resp::ops_table::CLOCK.as_bytes())
}

impl<C: Commands> Shard<C> {
    /// The clock record due on the AOF ahead of `args`, if any. A clock
    /// record itself (a replica logging its primary's) only moves the mark.
    pub(crate) fn aof_clock_due<A: ArgvView + ?Sized>(&mut self, args: &A) -> Option<Argv> {
        let secs = self.store.stamp_clock()?;
        let (prefixes, epoch) = self.store.stamped_prefixes()?;
        if secs == self.aof_clock && epoch == self.aof_epoch {
            return None;
        }
        let carry = (epoch != self.aof_epoch).then_some(prefixes);
        let frame = (!is_clock(args)).then(|| clock_frame(secs, carry));
        (self.aof_clock, self.aof_epoch) = (secs, epoch);
        frame
    }

    /// Push `args` to the replication stream, preceded by a clock record
    /// when one is due; nothing while this shard is applying a frame from
    /// its own upstream (a replica re-emitting what it applied is how a
    /// chain loops).
    pub(crate) fn push_replicated<A: ArgvView + ?Sized>(&mut self, args: &A) {
        // no replica (the default) answers before the thread-local read
        let Some(feed) = self.replicate.as_mut() else { return };
        if crate::replication_gate::is_applying_replicated() {
            return;
        }
        if let (Some(secs), Some((prefixes, epoch))) =
            (self.store.stamp_clock(), self.store.stamped_prefixes())
            && (secs != self.repl_clock || epoch != self.repl_epoch)
        {
            if !is_clock(args) {
                let carry = (epoch != self.repl_epoch).then_some(prefixes);
                feed.source_mut().push_mutation(&clock_frame(secs, carry));
            }
            (self.repl_clock, self.repl_epoch) = (secs, epoch);
        }
        feed.source_mut().push_mutation(args);
    }
}
