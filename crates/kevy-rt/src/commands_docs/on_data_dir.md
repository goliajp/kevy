The directory this runtime snapshots to and loads from — the one
`Runtime::builder().with_data_dir()` set.

A `Commands` implementation carries its own configuration; this
hook tells it where the runtime actually writes, so an answer
such as `CONFIG GET dir` can report the real directory on a
server built programmatically.

Called once per shard, on the shard's thread, beside
[`Self::on_shard_start`]. Default: no-op, so an implementor that
has no configuration to correct is unaffected:

```
use kevy_rt::{ArgvView, Commands, Route, Store, TxnKind};
use std::path::Path;

#[derive(Clone)]
struct Minimal;
impl Commands for Minimal {
    fn route<A: ArgvView + ?Sized>(&self, _a: &A) -> Route { Route::Local }
    fn dispatch<A: ArgvView + ?Sized>(&self, _s: &mut Store, _a: &A) -> Vec<u8> {
        b"+OK\r\n".to_vec()
    }
    fn is_quit<A: ArgvView + ?Sized>(&self, _a: &A) -> bool { false }
    fn is_write<A: ArgvView + ?Sized>(&self, _a: &A) -> bool { false }
    fn txn_kind<A: ArgvView + ?Sized>(&self, _a: &A) -> TxnKind { TxnKind::Other }
}

Minimal.on_data_dir(Path::new("/var/lib/kevy"));
```

An implementor that answers `CONFIG GET dir` overrides it and
points that answer here; kevy's own does exactly that.
