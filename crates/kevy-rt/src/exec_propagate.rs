//! Recording a write as something other than its argv: the cold side of
//! [`Shard::post_write_housekeeping`].

use kevy_resp::{Argv, ArgvView};

use crate::message::DispatchMeta;
use crate::shard::Shard;
use crate::{BlockKind, Commands};

impl<C: Commands> Shard<C> {
    /// Cold sibling of the AsIs arm in [`Self::post_write_housekeeping`]:
    /// record a `Replace` effect frame to the AOF + replication backlog
    /// (same gates as the AsIs path); for a `Suppress`, record the frames
    /// a deferred effect describes, built only when there is somewhere to
    /// record them, else nothing. Out-of-line — only verbs whose effect
    /// the argv does not pin down (SPOP, a generated XADD ID, a claim)
    /// land here.
    #[cold]
    #[inline(never)]
    pub(crate) fn record_propagation_override<A: ArgvView + ?Sized>(
        &mut self,
        prop: crate::propagation::Propagate,
        args: &A,
    ) {
        if let crate::propagation::Propagate::Split { aof, replicas } = prop {
            self.record_split(&aof, &replicas);
            return;
        }
        if let crate::propagation::Propagate::Many(frames) = prop {
            // a script's writes replay all or nothing, as EXEC's do
            let marked = frames.len() > 1;
            if marked {
                self.aof_begin_group();
            }
            for frame in &frames {
                let total: usize = frame.iter().map(Vec::len).sum();
                let mut argv = Argv::with_capacity(frame.len(), total);
                for part in frame {
                    argv.push(part);
                }
                self.record_frame(&argv);
            }
            if marked {
                self.aof_end_group_logged();
            }
            return;
        }
        if let crate::propagation::Propagate::Replace(frame) = prop {
            let total: usize = frame.iter().map(Vec::len).sum();
            let mut argv = Argv::with_capacity(frame.len(), total);
            for part in &frame {
                argv.push(part);
            }
            self.record_frame(&argv);
            return;
        }
        let Some(effect) = crate::propagation::take_deferred() else {
            return; // Suppress: nothing recorded, nothing pushed.
        };
        let replicating =
            self.replicate.is_some() && !crate::replication_gate::is_applying_replicated();
        if self.aof.is_none() && !replicating {
            return;
        }
        for frame in kevy_verbs::aof::deferred_frames(&self.store, args, &effect) {
            self.record_frame(&frame);
        }
    }

    /// Record a command that ran outside the dispatch path — a parked
    /// blocking command served once its key got data, or the undo that
    /// puts a cross-shard serve's element back — the way the dispatch
    /// path records a write: AOF, replicas, WATCH, index upkeep. `ran`
    /// says whether it answered anything; one that did not (the data was
    /// already gone) changed nothing, and whatever record it armed is
    /// dropped rather than left for the next command on this thread.
    pub(crate) fn record_served<A: ArgvView + ?Sized>(
        &mut self,
        argv: &A,
        key_idx: usize,
        ran: bool,
    ) {
        if !ran || !self.commands.is_write(argv) {
            crate::propagation::discard_override();
            return;
        }
        let meta = DispatchMeta {
            is_write: true,
            wake_idx: None,
            key_idx: u8::try_from(key_idx).ok(),
            verb: crate::VerbId::UNKNOWN,
            key_hash: 0,
        };
        self.post_write_housekeeping(argv, meta);
    }

    /// The rest of a write's housekeeping when something armed the
    /// propagation thread-locals: the override or the argv recorded, the
    /// notification it asked for, the key wake, then the Lua wakes and
    /// the script's publishes, in that order.
    #[cold]
    #[inline(never)]
    pub(crate) fn post_write_armed<A: ArgvView + ?Sized>(
        &mut self,
        args: &A,
        wake_idx: Option<u8>,
    ) {
        let notify = crate::propagation::take_notify();
        match crate::propagation::take_override() {
            crate::propagation::Propagate::AsIs => self.record_as_is(args),
            prop => self.record_propagation_override(prop, args),
        }
        self.maybe_notify_dispatch(args, notify);
        if let Some(idx) = wake_idx
            && let Some(key) = kevy_resp::ops_table::wake_key(args, idx)
        {
            self.wake_key(key);
        }
        for key in crate::lua_wake_bridge::drain_lua_wake_buffer() {
            self.wake_key(&key);
        }
        self.deliver_script_publishes();
    }

    /// Record what a command asked to be recorded, for a command that is
    /// not recorded by its argv: a blocking command that parked (a group
    /// read creates its consumer before it waits), or a fan-out whose
    /// reduce changed state kept outside the store. Left armed, the next
    /// write on this thread would take it as its own and lose its own
    /// record.
    pub(crate) fn record_armed<A: ArgvView + ?Sized>(&mut self, args: &A) {
        if !crate::propagation::take_armed() {
            return;
        }
        // a parked command has nothing to announce yet
        crate::propagation::take_notify();
        match crate::propagation::take_override() {
            crate::propagation::Propagate::AsIs => {}
            prop => self.record_propagation_override(prop, args),
        }
    }

    /// A script's writes sent to the AOF only, the replicas only, or both
    /// (`redis.set_repl`): each list recorded where it goes, the AOF's
    /// bracketed when it holds more than one.
    fn record_split(&mut self, aof: &[Vec<Vec<u8>>], replicas: &[Vec<Vec<u8>>]) {
        let as_argv = |frame: &Vec<Vec<u8>>| {
            let mut argv = Argv::with_capacity(frame.len(), frame.iter().map(Vec::len).sum());
            frame.iter().for_each(|part| argv.push(part));
            argv
        };
        if self.aof.is_some() && !aof.is_empty() {
            let marked = aof.len() > 1;
            if marked {
                self.aof_begin_group();
            }
            for frame in aof {
                self.log_write(&as_argv(frame));
            }
            if marked {
                self.aof_end_group_logged();
            }
        }
        for frame in replicas {
            self.push_replicated(&as_argv(frame));
        }
    }

    fn record_frame(&mut self, argv: &Argv) {
        if self.aof.is_some() {
            self.log_write(argv);
        }
        self.push_replicated(argv);
    }
}

/// Where a served blocking command names its key: the stream forms end
/// `… STREAMS <key> <id>`, every other one names it first.
pub(crate) fn served_key_idx(kind: BlockKind, argc: usize) -> usize {
    match kind {
        BlockKind::XReadBlock | BlockKind::XReadGroupBlock => argc.saturating_sub(2),
        BlockKind::Bzmpop | BlockKind::Blmpop => 3,
        _ => 1,
    }
}
