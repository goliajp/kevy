# kevy-cli

A `redis-cli`-compatible client for kevy or any RESP server, plus
kevy's operator tools behind `--kevy`. Pure Rust; it depends only on
other kevy crates, with no third-party dependencies.

```sh
cargo install kevy-cli

# one-shot
kevy-cli -p 6379 SET foo bar
kevy-cli -p 6379 GET foo

# interactive REPL
kevy-cli -h 127.0.0.1 -p 6379
127.0.0.1:6379> HSET user:1 name alice
(integer) 1
127.0.0.1:6379> HGETALL user:1
1) "name"
2) "alice"
```

## Install

```sh
cargo install kevy-cli
```

## Flags

The options are redis-cli's. The connection options:

| Flag | Meaning | Default |
|---|---|---|
| `-h <host>` | RESP server hostname | `127.0.0.1` |
| `-p <port>` | RESP server port | `6379` |
| `-s <path>` | Unix-domain socket path (replaces host + port) | — |
| `-u <uri>` | Server URI (`redis://host:port/db`) | — |
| `-a <password>`, `--user <name>` | Credentials sent with `AUTH` | — |
| `-n <db>` | Database number | `0` |
| `-2` / `-3` | Speak RESP2 / RESP3 | RESP2 |
| `-c` | Cluster mode: follow `MOVED` / `ASK` redirects | off |
| `-t <secs>` | Connection timeout in seconds (decimals allowed) | none |

`kevy-cli --help` lists the rest (output formats, `-r` / `-i` repeat,
`--pipe`, `--bigkeys`, `--cluster` and the other redis-cli modes).
`--kevy <tool> [args]` runs one of kevy's tools; it goes after the
connection options, and everything after the tool name belongs to the
tool. [docs/relational-cli.md](../../docs/relational-cli.md) describes
the tools.

## Reply rendering

Replies are pretty-printed in the standard `redis-cli` style:

- Errors → `(error) <message>`, exit code `1` for one-shot calls.
- Integers → `(integer) <n>`.
- Bulk strings → `"<bytes>"` or `(nil)`.
- Arrays → numbered list, recursively.

## Backup and restore

```sh
kevy-cli --kevy backup --data-dir /var/lib/kevy --to ./2026-07-01.kevybkp
kevy-cli --kevy restore --from ./2026-07-01.kevybkp --to /var/lib/kevy-restored
```

Both work on files and do not connect to a server. `backup` packs the
snapshot and AOF files of a data directory into one `.kevybkp` file;
against a running kevy, send `SAVE` first and run `backup` after it
replies. `restore` unpacks the file into a data directory, and the
server loads it on its next start. To copy a live keyspace over the
wire instead, use `--kevy export` / `--kevy import`.

## SQL schema compiler

```sh
kevy-cli --kevy sql compile schema.sql                   # print the compiled script
kevy-cli -p 6004 --kevy sql compile schema.sql --apply   # run it against a server
```

The [`kevy-sql`](https://crates.io/crates/kevy-sql) declaration-time
compiler: `CREATE TABLE` / `CREATE [UNIQUE] INDEX` /
single-table `CREATE VIEW` compile ONCE into explicit `TABLE.DECLARE`
and `VIEW.CREATE` commands plus `IDX.QUERY` query cards (`$N`
templates the app fills at runtime). `--apply` runs the declaration
commands against the server named by the connection options, printing
each reply, and exits non-zero on any error reply. This is a build
step, like a migration tool: the server itself never accepts SQL. The
full walk-through is in the cookbook's "Porting a PG/MySQL schema"
chapter.

## License

Licensed under either of [MIT](../../LICENSE-MIT) or
[Apache-2.0](../../LICENSE-APACHE), at your option.
