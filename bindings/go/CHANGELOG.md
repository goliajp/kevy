# Changelog

Earlier releases are described in the repository's
[CHANGELOG.md](https://github.com/goliajp/kevy/blob/develop/CHANGELOG.md).

## 7.6.0

Tracks the kevy 7.6.0 engine. No API change in this module. Against a
server, what you observe is the server's version; its changes are in the
repository changelog and the [7.0 → 7.6 upgrade guide](https://github.com/goliajp/kevy/blob/develop/docs/upgrading-7.0-to-7.6.md).

The module path stays `github.com/goliajp/kevy-go/v7`.

## 7.0.0

Tracks the kevy 7.0.0 engine. Changes in this module:

- **The module path is `github.com/goliajp/kevy-go/v7`** (was `/v6`).
  Change the import path and `go get` it; nothing else in the Go API
  changed.
- **The read-only error's text is the server's, word for word:**
  `READONLY You can't write against a read only replica.` It lacked the
  closing period. Code that checks the error's kind needs nothing.

The published module is the network client. Against a server, what you
observe is the server's version; its changes are in the repository
changelog. The embedded backend (`mem://`, `file://`), built from the kevy
tree with the `kevy_embedded` tag, runs the engine of that tree; from
7.0.0:

- **A killed process keeps every write that returned.** On macOS the AOF
  is written through a memory map; elsewhere appends go to a small mapped
  staging file that the next open replays. Power loss is bounded by the
  fsync policy, as before.
- **Streams and geo run in the embedded engine.** The stream commands and
  the `GEO*` commands answer through `Do` and `DB.Cmd`. A `BLOCK` read is
  refused with `ERR the embedded engine cannot block; call without BLOCK`,
  and a multi-key read or a geo store across shards with `CROSSSLOT`.
- **`SET … NX|XX EX|PX` and the `EXPIRE` family each run as one
  operation** (since 4.0.0 `SET NX EX` took two locks), **writes made
  after a crash inside a transaction survive the next restart** (since
  4.0.0), and **a hash field's own TTL survives a background AOF rewrite**
  (since 3.0.0).
- **`COPY` copies a key of any type** (since 2.0.13 only strings).

Downgrading a `file://` store to 6.4: 6.4 does not understand the mapped
log's zero tail or the staging file, so after a process has been killed on
7.0, open and close the store cleanly with 7.0 first. 6.4 also
opens a directory 7.0 wrote without its indexes, views and tables. See
[the upgrade guide](https://github.com/goliajp/kevy/blob/develop/docs/upgrading-6.4-to-7.0.md).
