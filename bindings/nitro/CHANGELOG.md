# Changelog

Earlier releases are described in the repository's
[CHANGELOG.md](https://github.com/goliajp/kevy/blob/develop/CHANGELOG.md).

## 7.6.0

Tracks the kevy 7.6.0 engine. No API change in this package; the engine
libraries it ships (`KevyEngine.xcframework` on iOS, `libkevy_ffi` on
Android) are built from 7.6.0. `cpp/kevy.h` now gives each return code:
`kevy_get` answers -2 when the store refused the read (another type) or
the engine panicked, -1 for a misused call. What changes underneath is in the repository changelog and the
[7.0 → 7.6 upgrade guide](https://github.com/goliajp/kevy/blob/develop/docs/upgrading-7.0-to-7.6.md). The ones an app can see:

- **A value on disk that cannot be read back is an error, not a crash.**
  With tiering on, a damaged or missing spill file made a read of that
  value abort the process; it now fails with `ERR the value could not be
  read back from the cold tier` and the key stays (it can be deleted).
- **`ZINTERSTORE` / `ZUNIONSTORE` refuse a `WEIGHTS` list without one
  weight per key**, as Redis does; missing weights used to count as 1.
- **The commands added since 7.0** (the array type, `VIEW.COUNT`,
  `FILTER` on `VIEW.QUERY`, and the Redis 8.x additions) are listed in the
  guide; the engine answers 287.

## 7.0.0

Tracks the kevy 7.0.0 engine. No API change in this package; the engine
libraries it ships (`KevyEngine.xcframework` on iOS, `libkevy_ffi` on
Android) are built from 7.0.0. What changes underneath:

- **A killed app keeps every write that returned.** Appends used to wait
  in a user-space buffer until the next tick or fsync, so an app killed in
  between (a crash, the iOS or Android memory killer) lost them. On iOS the
  AOF is now written through a memory map; on Android appends go to a small
  mapped staging file that the next open replays. Power loss is bounded by
  the fsync policy, as before.
- **Streams and geo run in the embedded engine.** The stream commands
  (`XADD`, `XRANGE`, `XREADGROUP`, `XACK`, `XCLAIM`, `XINFO`, …) and the
  `GEO*` commands answer through `cmd()`. A `BLOCK` read is refused with
  `ERR the embedded engine cannot block; call without BLOCK`, and a
  multi-key read or a geo store across shards with `CROSSSLOT`.
- **`SET … NX|XX EX|PX` and the `EXPIRE` family each run as one
  operation.** Since 4.0.0 `SET NX EX` set the value and its TTL under two
  locks.
- **Writes made after a crash inside a transaction survive the next
  restart** (since 4.0.0), and **a hash field's own TTL survives a
  background AOF rewrite** (since 3.0.0).
- **`COPY` copies a key of any type.** Since 2.0.13 only strings were
  copied; other types answered `WRONGTYPE`.
- **Opening is about 2.8× faster and closing returns at once.** Closing
  used to wait up to 100 ms for the background reaper.

Downgrading: 6.4 does not understand the mapped log's zero tail or the
staging file. After an app has been killed on 7.0, open and close the store
cleanly with 7.0 before installing a 6.4 build. 6.4 also opens a directory
7.0 wrote without its indexes, views and tables. See
[the upgrade guide](https://github.com/goliajp/kevy/blob/develop/docs/upgrading-6.4-to-7.0.md).
