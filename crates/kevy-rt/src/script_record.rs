//! How a script is recorded: by what its writes did, as Redis records
//! one, so a replica or an AOF replay applies what the script did rather
//! than running it again (whose `TIME`, random picks and clock would come
//! out differently).

use crate::propagation::{Propagate, set_override, take_for_script};
use core::cell::{Cell, RefCell};

const AOF: u8 = 1;
const REPLICAS: u8 = 2;
const BOTH: u8 = AOF | REPLICAS;

/// The running script's records, each with where it goes.
struct Script {
    frames: Vec<(u8, Vec<Vec<u8>>)>,
    targets: u8,
}

thread_local! {
    /// Whether this shard records its writes at all (an AOF or replicas).
    static RECORDS_WANTED: Cell<bool> = const { Cell::new(false) };
    /// The script running on this thread, while one runs on a shard that
    /// records its writes.
    static SCRIPT: RefCell<Option<Script>> = const { RefCell::new(None) };
}

/// Tell this thread whether its shard records writes; set once, when the
/// shard starts, since neither its AOF nor its replication feed changes
/// afterwards.
pub(crate) fn set_records_wanted(on: bool) {
    RECORDS_WANTED.with(|c| c.set(on));
}

/// A script starts: from here its writes are recorded by their effects.
/// Nothing is collected on a shard that records nothing.
///
/// ```
/// use kevy_rt::propagation::{script_begin, script_end};
/// script_begin();
/// // a thread that is no shard records nothing, so the script leaves nothing
/// script_end();
/// # kevy_rt::propagation::discard_override();
/// ```
pub fn script_begin() {
    if RECORDS_WANTED.with(Cell::get) {
        SCRIPT.with(|s| *s.borrow_mut() = Some(Script { frames: Vec::new(), targets: BOTH }));
    }
}

/// `redis.set_repl(flags)`: where the script's next writes go — bit 1 the
/// AOF, bit 2 the replicas, none of them nowhere.
///
/// ```
/// // outside a script it changes nothing
/// kevy_rt::propagation::script_set_repl(0);
/// ```
pub fn script_set_repl(flags: u8) {
    SCRIPT.with(|s| {
        if let Some(script) = s.borrow_mut().as_mut() {
            script.targets = flags & BOTH;
        }
    });
}

/// A write the running script made succeeded: keep the frames it would be
/// recorded by — its argv, the effect it set in its place, or the frames
/// its deferred effect builds from the store as it is now. Off a
/// recording shard, or outside a script, its record is dropped.
///
/// ```
/// let store = kevy_rt::Store::new();
/// let argv = kevy_rt::Argv::from(vec![b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()]);
/// // outside a script, on a thread that is no shard: nothing is kept
/// kevy_rt::propagation::script_collect(&store, &argv);
/// ```
pub fn script_collect<A: kevy_resp::ArgvView + ?Sized>(store: &kevy_store::Store, argv: &A) {
    let (over, deferred) = take_for_script();
    SCRIPT.with(|s| {
        let mut s = s.borrow_mut();
        let Some(script) = s.as_mut().filter(|s| s.targets != 0) else { return };
        let to = script.targets;
        let frames = &mut script.frames;
        match over {
            Propagate::AsIs => {
                frames.push((to, (0..argv.len()).map(|i| argv[i].to_vec()).collect()))
            }
            Propagate::Replace(f) => frames.push((to, f)),
            Propagate::Many(fs) => frames.extend(fs.into_iter().map(|f| (to, f))),
            Propagate::Suppress => {
                for f in
                    deferred.iter().flat_map(|e| kevy_verbs::aof::deferred_frames(store, argv, e))
                {
                    frames.push((to, (0..f.len()).map(|i| f[i].to_vec()).collect()));
                }
            }
            Propagate::Split { .. } => {}
        }
    });
}

/// The script ended, however it ended: the command that ran it is
/// recorded by the frames its writes left, or not at all if it wrote
/// nothing.
///
/// ```
/// use kevy_rt::propagation::{discard_override, script_begin, script_end};
/// // with no script running, ending one leaves nothing to record and can repeat
/// script_end();
/// script_begin();
/// script_end();
/// script_end();
/// # discard_override();
/// ```
pub fn script_end() {
    let Some(script) = SCRIPT.with(|s| s.borrow_mut().take()) else { return };
    if script.frames.iter().all(|(to, _)| *to == BOTH) {
        let frames: Vec<_> = script.frames.into_iter().map(|(_, f)| f).collect();
        set_override(if frames.is_empty() { Propagate::Suppress } else { Propagate::Many(frames) });
        return;
    }
    let pick = |bit: u8| -> Vec<Vec<Vec<u8>>> {
        script.frames.iter().filter(|(to, _)| to & bit != 0).map(|(_, f)| f.clone()).collect()
    };
    set_override(Propagate::Split { aof: pick(AOF), replicas: pick(REPLICAS) });
}
