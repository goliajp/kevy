`RPOPLPUSH src dst` / `LMOVE src dst LEFT|RIGHT LEFT|RIGHT` /
`BRPOPLPUSH src dst timeout`, once the blocking form has an element
to serve.

These must be routed, not left to `Route::Single(1)`: the source and
the destination are different keys and can live on different shards,
and the catch-all route hashes `args[1]` (the source), which would run
the destination push on the source's shard.

Same-shard pairs are one atomic Op on the owning shard. Cross-shard
pairs run the Take→Push orchestrator (mirroring [`Self::Rename`]),
which is NOT atomic — see `exec_listmove`.

```
use kevy_rt::Route;
use kevy_store::ListEnd;

// `RPOPLPUSH src dst`: pop the tail, push the head.
let route = Route::ListMove { from: ListEnd::Right, to: ListEnd::Left };
assert!(matches!(route, Route::ListMove { .. }));
```
