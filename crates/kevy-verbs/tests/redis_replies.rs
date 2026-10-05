//! Commands against the replies Redis 8.10.2 gave to the same commands,
//! one table per family. Each blank-line-separated group starts on an
//! empty store; arguments and replies escape a byte as `\xNN`, `\r`, `\n`,
//! `\t` or `\\`.

fn unescape(s: &str) -> Vec<u8> {
    let (mut out, b) = (Vec::new(), s.as_bytes());
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' {
            out.push(b[i]);
            i += 1;
            continue;
        }
        let (byte, width) = match b[i + 1] {
            b'r' => Some((b'\r', 2)),
            b'n' => Some((b'\n', 2)),
            b't' => Some((b'\t', 2)),
            b'\\' => Some((b'\\', 2)),
            b'x' => u8::from_str_radix(&s[i + 2..i + 4], 16).ok().map(|b| (b, 4)),
            _ => None,
        }
        .expect("a known escape");
        out.push(byte);
        i += width;
    }
    out
}

fn run_table(table: &str) -> usize {
    let mut checked = 0;
    for group in table.split("\n\n") {
        let mut store = kevy_store::Store::new();
        for line in group.lines() {
            let (cmd, want) = line.split_once("\t=>\t").expect("a command, then its reply");
            let argv: Vec<Vec<u8>> = cmd.split('\t').map(unescape).collect();
            let verb = argv[0].to_ascii_uppercase();
            let mut out = Vec::new();
            let argv = kevy_resp::Argv::from(argv);
            if kevy_verbs::exec(&mut store, &verb, &argv, &mut out).is_none() {
                // the _RO geo twins are not in the verb table
                #[cfg(feature = "streams-geo")]
                kevy_verbs::geo::exec_read_only(&verb, &mut store, &argv, &mut out);
            }
            assert_eq!(
                String::from_utf8_lossy(&out),
                String::from_utf8_lossy(&unescape(want)),
                "{cmd}"
            );
            checked += 1;
        }
    }
    checked
}

/// `SET`'s options, `GETEX`, `DIGEST`, the `EXPIRE` family's conditions and
/// `LPOP` / `RPOP` with a count of 0.
#[test]
fn set_family_matches_redis() {
    assert_eq!(run_table(include_str!("data/redis_set_family.txt")), 269);
}

/// `BITCOUNT` / `BITPOS` in bytes and in bits.
#[test]
fn bitmaps_match_redis() {
    assert_eq!(run_table(include_str!("data/redis_bitmap.txt")), 98);
}

/// The geo searches' option checks, in Redis's order, and their replies.
/// A distance read back after STOREDIST is x86-64 Redis's: its aarch64
/// builds fuse multiply-adds and differ in the last digit.
#[cfg(feature = "streams-geo")]
#[test]
fn geo_searches_match_redis() {
    assert_eq!(run_table(include_str!("data/redis_geo.txt")), 86);
}

/// `XADD` / `XTRIM` with `KEEPREF`, `DELREF` and `ACKED`.
#[cfg(feature = "streams-geo")]
#[test]
fn stream_trims_with_group_references_match_redis() {
    assert_eq!(run_table(include_str!("data/redis_stream_trim.txt")), 105);
}

/// Reference-aware trims over streams of several nodes, each case built the
/// way the Redis run built it — `n` entries, `groups` groups each reading
/// `read - 10 * g` and acknowledging the first `acked - 5 * g` — then
/// trimmed: Redis's count removed, length left, pending per group and first
/// entry.
#[cfg(feature = "streams-geo")]
#[test]
fn stream_trims_over_nodes_match_redis() {
    let run = |store: &mut kevy_store::Store, words: Vec<String>| {
        let argv: Vec<Vec<u8>> = words.into_iter().map(String::into_bytes).collect();
        let verb = argv[0].to_ascii_uppercase();
        let mut out = Vec::new();
        kevy_verbs::exec(store, &verb, &kevy_resp::Argv::from(argv), &mut out);
        out
    };
    let w = |s: &str| s.split(' ').map(str::to_owned).collect::<Vec<_>>();
    let mut checked = 0;
    for line in include_str!("data/redis_stream_trim_nodes.txt").lines() {
        let f: Vec<&str> = line.split('\t').collect();
        let num = |i: usize| f[i].parse::<usize>().expect("a count");
        let (n, read, acked, groups) = (num(0), num(1), num(2), num(3));
        let mut s = kevy_store::Store::new();
        for i in 1..=n {
            run(&mut s, w(&format!("XADD s {i}-0 f v")));
        }
        for g in 0..groups {
            run(&mut s, w(&format!("XGROUP CREATE s g{g} 0")));
            run(&mut s, w(&format!("XREADGROUP GROUP g{g} c COUNT {} STREAMS s >", read - g * 10)));
            let ids: Vec<String> = (1..=acked - g * 5).map(|i| format!("{i}-0")).collect();
            run(&mut s, w(&format!("XACK s g{g} {}", ids.join(" "))));
        }
        let removed = run(&mut s, w(&format!("XTRIM s {}", f[4])));
        assert_eq!(removed, format!(":{}\r\n", f[5]).into_bytes(), "{line}");
        assert_eq!(run(&mut s, w("XLEN s")), format!(":{}\r\n", f[6]).into_bytes(), "{line}");
        for (g, want) in f[7].split(',').filter(|p| !p.is_empty()).enumerate() {
            let pending = run(&mut s, w(&format!("XPENDING s g{g}")));
            assert!(pending.starts_with(format!("*4\r\n:{want}\r\n").as_bytes()), "{line}");
        }
        let first = run(&mut s, w("XRANGE s - + COUNT 1"));
        match f[8] {
            "-" => assert_eq!(first, b"*0\r\n", "{line}"),
            id => assert!(
                first.starts_with(format!("*1\r\n*2\r\n${}\r\n{id}\r\n", id.len()).as_bytes()),
                "{line}"
            ),
        }
        checked += 1;
    }
    assert_eq!(checked, 40);
}

/// `SINTERCARD` checks every key's type before a missing set answers 0.
#[test]
fn sintercard_matches_redis() {
    assert_eq!(run_table(include_str!("data/redis_sintercard.txt")), 8);
}

/// `SORT` of a set into a key: sorted as asked, by bytes only under `BY
/// nosort`.
#[test]
fn sort_of_a_set_into_a_key_matches_redis() {
    assert_eq!(run_table(include_str!("data/redis_sort_set_store.txt")), 9);
}

/// INCR and HINCRBY read a stored integer only in its canonical form: no
/// leading zeros, no plus sign, no `-0`.
#[test]
fn stored_integers_parse_as_redis_parses_them() {
    assert_eq!(run_table(include_str!("data/redis_int_parse.txt")), 29);
}

/// `DELEX`: `DEL` of one key, or of a string its condition holds for.
#[test]
fn delex_matches_redis() {
    assert_eq!(run_table(include_str!("data/redis_delex.txt")), 45);
}

/// `INCREX`: bounds, saturation, the deadline options and the order its
/// errors come in.
#[test]
fn increx_matches_redis() {
    assert_eq!(run_table(include_str!("data/redis_increx.txt")), 216);
}

/// `XDELEX` / `XACKDEL`: deletions minding the groups' references.
#[cfg(feature = "streams-geo")]
#[test]
fn stream_deletions_mind_group_references() {
    assert_eq!(run_table(include_str!("data/redis_stream_delex.txt")), 124);
}

/// `XNACK`: pending entries released to their group, and what the
/// other group commands make of a released entry.
#[cfg(feature = "streams-geo")]
#[test]
fn xnack_matches_redis() {
    assert_eq!(run_table(include_str!("data/redis_xnack.txt")), 164);
}

/// `SUNIONCARD` / `SDIFFCARD`: the grammar `SINTERCARD` has, and every
/// key's type checked before a missing one decides the answer.
#[test]
fn union_and_difference_cardinality_match_redis() {
    assert_eq!(run_table(include_str!("data/redis_set_card.txt")), 51);
}

/// `LMOVEM` / `BLMOVEM`: several elements moved between two lists, the
/// blocking form where it does not block.
#[test]
fn lmovem_matches_redis() {
    assert_eq!(run_table(include_str!("data/redis_lmovem.txt")), 115);
}

/// `MSETEX`: several keys with one deadline, all or none.
#[test]
fn msetex_matches_redis() {
    assert_eq!(run_table(include_str!("data/redis_msetex.txt")), 73);
}

/// `HGETDEL`, `HGETEX`, `HSETEX`: fields read or written with their TTLs,
/// the option grammar and which errors come first.
#[test]
fn hash_field_ttl_commands_match_redis() {
    assert_eq!(run_table(include_str!("data/redis_hash_ex.txt")), 274);
}

/// Integer arguments read as Redis reads them: no `+`, no leading zero,
/// no `-0`.
#[test]
fn integer_arguments_are_read_strictly() {
    assert_eq!(run_table(include_str!("data/redis_int_args.txt")), 106);
}

/// Deadlines past what nanoseconds since the epoch can hold (about 2554),
/// up to `i64::MAX` milliseconds: set by each command that sets one, read
/// back exactly, compared by `GT` / `LT`, carried by `RENAME` and `COPY`.
#[test]
fn far_deadlines_match_redis() {
    assert_eq!(run_table(include_str!("data/redis_far_deadlines.txt")), 81);
}

/// The array table: every reply byte for byte, except where kevy reports
/// its own structure — `OBJECT ENCODING` and the geometry fields of
/// `ARINFO` (chunks of 256 slots, not Redis's slices of 4096). A group
/// stops at the first command outside this crate (a rename, a copy, a
/// scan); the server's run of the same table checks the rest.
#[test]
fn arrays_match_redis() {
    let checked = run_array_table(include_str!("data/redis_array.txt"));
    assert!(checked > 450, "{checked} lines checked");
}

/// `ARGREP … RE` over two value sets, one of them with NUL bytes: every
/// pattern with and without `NOCASE`, matches and refusals alike.
#[test]
fn array_regexes_match_redis() {
    let checked = run_array_table(include_str!("data/redis_array_re.txt"));
    assert_eq!(checked, 896);
}

fn run_array_table(table: &str) -> usize {
    let mut checked = 0;
    for group in table.split("\n\n") {
        let mut store = kevy_store::Store::new();
        for line in group.lines() {
            let (cmd, want) = line.split_once("\t=>\t").expect("a command, then its reply");
            let argv: Vec<Vec<u8>> = cmd.split('\t').map(unescape).collect();
            let verb = argv[0].to_ascii_uppercase();
            let mut out = Vec::new();
            let argv = kevy_resp::Argv::from(argv);
            if kevy_verbs::exec(&mut store, &verb, &argv, &mut out).is_none() {
                // the rest of the group depends on what this command did
                break;
            }
            if verb == b"ARINFO" && want.starts_with('*') {
                continue;
            }
            assert_eq!(
                String::from_utf8_lossy(&out),
                String::from_utf8_lossy(&unescape(want)),
                "{cmd}"
            );
            checked += 1;
        }
    }
    checked
}
