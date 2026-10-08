Geo `*STORE` family — `GEOSEARCHSTORE dst src …` and
`GEORADIUS[BYMEMBER] src … STORE|STOREDIST dst`.

These must be routed, not left to the catch-all `Route::Single(1)`:
GEOSEARCHSTORE puts the destination at `argv[1]` while GEORADIUS puts
the source there, so routing by `argv[1]` would read or write one of
the two keys on the wrong shard. Both keys are carried
here because neither sits at a fixed argv index — the legacy forms
hide `dst` behind an option-soup scan.

The search runs on `src`'s shard ([`crate::Commands::geo_search`]),
the write lands on `dst`'s (`Op::ZStoreResult`) — see
the runtime's geo-store orchestration.

```
use kevy_rt::Route;

// `GEOSEARCHSTORE dst src ...`: the destination comes first on the wire.
let route = Route::GeoStore { src: b"src".to_vec(), dst: b"dst".to_vec() };
assert!(matches!(route, Route::GeoStore { ref src, .. } if src == b"src"));
```
