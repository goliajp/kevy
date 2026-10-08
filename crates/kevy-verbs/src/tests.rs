use kevy_resp::Argv;
use kevy_resp::ops_table::OP_TABLE;
use kevy_store::Store;

use crate::{Effect, VERBS, exec, verb};

pub(super) fn run(store: &mut Store, cmd: &str) -> (Option<Effect>, Vec<u8>) {
    let argv = Argv::from(cmd.split(' ').map(|s| s.as_bytes().to_vec()).collect::<Vec<_>>());
    let mut buf = [0u8; 32];
    let up = crate::args::upper_verb(&argv[0], &mut buf).to_vec();
    let mut out = Vec::new();
    (exec(store, &up, &argv, &mut out), out)
}

#[test]
fn the_table_is_sorted_and_unique() {
    assert!(VERBS.len() > 90, "the table lost rows: {}", VERBS.len());
    for w in VERBS.windows(2) {
        assert!(w[0].name.as_bytes() < w[1].name.as_bytes(), "{} before {}", w[0].name, w[1].name);
    }
    for v in VERBS {
        assert_eq!(verb(v.name.as_bytes()), Some(v));
    }
}

/// The feature's rows are exactly the verbs `is_streams_geo` names, so a
/// caller filtering by it keeps out the whole family and nothing else.
#[test]
fn the_feature_rows_are_the_streams_geo_names() {
    let named = VERBS.iter().filter(|v| crate::is_streams_geo(v.name.as_bytes())).count();
    assert_eq!(named, if cfg!(feature = "streams-geo") { 26 } else { 0 });
    for name in ["GET", "GETEX", "EXPIRE", "PEXPIREAT", "HEXPIRE"] {
        assert!(!crate::is_streams_geo(name.as_bytes()), "{name}");
    }
    // the read-only radius twins have no registry row, so no table row
    for name in ["GEORADIUS_RO", "GEORADIUSBYMEMBER_RO"] {
        assert_eq!(run(&mut Store::new(), name).0, None, "{name}");
    }
}

/// The table and `exec` answer for the same verbs: every row runs, and
/// nothing outside the table does. The candidates are every registry
/// row plus the table itself, so a verb added to one and not the other
/// fails here.
#[test]
fn exec_answers_exactly_the_table() {
    let mut store = Store::new();
    let mut probed = 0;
    for name in OP_TABLE.iter().map(|o| o.name).chain(VERBS.iter().map(|v| v.name)) {
        let (effect, out) = run(&mut store, name);
        let listed = verb(name.as_bytes()).is_some();
        assert_eq!(effect.is_some(), listed, "{name}: exec and VERBS disagree");
        assert_eq!(!out.is_empty(), listed || effect.is_some(), "{name}: answered nothing");
        probed += 1;
    }
    assert!(probed > 250, "probed only {probed}");
}

/// The write column agrees with the registry's, and the lookup a caller
/// asks on every command agrees with the table.
#[test]
fn the_write_column_matches_the_registry() {
    let mut compared = 0;
    for v in VERBS {
        let Some(row) = OP_TABLE.iter().find(|o| o.name == v.name) else {
            panic!("{}: in VERBS but not in the registry", v.name);
        };
        assert_eq!(v.write, row.write, "{}: write column disagrees", v.name);
        assert_eq!(crate::is_write(v.name.as_bytes()), Some(v.write), "{}", v.name);
        compared += 1;
    }
    assert!(compared > 90);
    for name in ["PING", "COPY", "EVAL", "get"] {
        assert_eq!(crate::is_write(name.as_bytes()), None, "{name}");
    }
}

/// A blocking pop that pops is recorded as the plain pop it performed;
/// one that pops nothing asks for no record.
#[test]
fn a_blocking_pop_records_the_pop_it_performed() {
    let mut s = Store::new();
    assert_eq!(run(&mut s, "BLPOP q 0"), (Some(Effect::Unchanged), Vec::new()));
    assert_eq!(run(&mut s, "BLPOP q r 0"), (Some(Effect::Unchanged), Vec::new()));
    run(&mut s, "RPUSH q a b");
    let pop = |v: &str| Some(Effect::Record(vec![v.as_bytes().to_vec(), b"q".to_vec()]));
    assert_eq!(run(&mut s, "BLPOP q 0").0, pop("LPOP"));
    assert_eq!(run(&mut s, "BRPOP q 0").0, pop("RPOP"));
    assert_eq!(run(&mut s, "LLEN q").1, b":0\r\n");
}

#[test]
fn a_write_that_changes_nothing_says_so() {
    let mut s = Store::new();
    assert_eq!(run(&mut s, "SET k v NX").0, Some(Effect::Write));
    assert_eq!(run(&mut s, "SET k w NX"), (Some(Effect::Unchanged), b"$-1\r\n".to_vec()));
    assert_eq!(run(&mut s, "SET gone v XX EX 5").0, Some(Effect::Unchanged));
    assert_eq!(run(&mut s, "HDEL h f").0, Some(Effect::Unchanged));
    assert_eq!(run(&mut s, "HSET h f v").0, Some(Effect::Write));
    assert_eq!(run(&mut s, "HDEL h f").0, Some(Effect::Write));
    assert_eq!(run(&mut s, "EXPIRE none 10").0, Some(Effect::Unchanged));
    assert_eq!(run(&mut s, "EXPIRE k 10").0, Some(Effect::Write));
    assert_eq!(run(&mut s, "PERSIST k").0, Some(Effect::Write));
    assert_eq!(run(&mut s, "PERSIST k").0, Some(Effect::Unchanged));
    assert_eq!(run(&mut s, "LPOP l").0, Some(Effect::Unchanged));
    assert_eq!(run(&mut s, "GET k").0, Some(Effect::Read));
}

#[test]
fn spop_is_recorded_as_what_it_removed() {
    let mut s = Store::new();
    assert_eq!(run(&mut s, "SPOP s").0, Some(Effect::Skip));
    run(&mut s, "SADD s a");
    let (effect, out) = run(&mut s, "SPOP s 5");
    assert_eq!(out, b"*1\r\n$1\r\na\r\n");
    assert_eq!(effect, Some(Effect::Record(vec![b"SREM".to_vec(), b"s".to_vec(), b"a".to_vec()])));
    assert_eq!(run(&mut s, "SRANDMEMBER s").0, Some(Effect::Read));
}

/// A store serving from a cached clock (as the server's shards do) whose
/// cache is older than a key's deadline: the key is past its deadline by
/// the fresh clock but not yet by the cached one.
fn stale_clock_store_with_lapsed_key() -> Store {
    let mut s = Store::new();
    s.set_cached_clock(true);
    s.refresh_clock();
    run(&mut s, "SET k v PX 20");
    std::thread::sleep(std::time::Duration::from_millis(60));
    s
}

/// EXPIRE decides whether the key exists with the same probe that writes
/// it, so a key lapsed between two clocks gets one answer, not two: a
/// non-positive TTL and a positive one both find it gone.
#[test]
fn expire_decides_existence_with_the_probe_that_writes() {
    let lapsed =
        ["EXPIRE k 0", "PEXPIRE k -1", "EXPIRE k 100", "PEXPIREAT k 1", "EXPIREAT k 99999999999"];
    for cmd in lapsed {
        let mut s = stale_clock_store_with_lapsed_key();
        assert_eq!(run(&mut s, cmd), (Some(Effect::Unchanged), b":0\r\n".to_vec()), "{cmd}");
        assert_eq!(s.dbsize(), 0, "{cmd}");
    }
    let mut s = Store::new();
    run(&mut s, "SET k v");
    assert_eq!(run(&mut s, "EXPIRE k 0"), (Some(Effect::Write), b":1\r\n".to_vec()));
    assert_eq!(run(&mut s, "EXPIRE k 0"), (Some(Effect::Unchanged), b":0\r\n".to_vec()));
    run(&mut s, "SET k v");
    assert_eq!(run(&mut s, "PEXPIREAT k 1"), (Some(Effect::Write), b":1\r\n".to_vec()));
    assert_eq!(s.dbsize(), 0);
}

#[test]
fn recording_a_deadline_reaps_nothing() {
    use kevy_store::{SetCondition, Store};
    use std::time::Duration;
    let mut store = Store::new();
    store.set(b"k", b"v".to_vec(), Some(Duration::from_millis(1)), SetCondition::Always);
    // the TTL runs out between the write and its record
    std::thread::sleep(Duration::from_millis(5));
    let f = crate::aof::deadline_frame(&store, b"k").expect("the deadline is recorded");
    let at: u64 = std::str::from_utf8(&f[2]).unwrap().parse().unwrap();
    let now =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis();
    assert!(u128::from(at) <= now, "recorded as the past deadline it is");
    assert_eq!(store.dbsize(), 1, "the record removed the key");
    assert_eq!(store.expired_keys_total(), 0, "the record counted an expiry");
}

#[test]
fn hrandfield_on_a_key_of_another_type_answers_wrongtype() {
    let mut s = Store::new();
    run(&mut s, "SET k v");
    let wrongtype = b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n";
    for cmd in ["HRANDFIELD k", "HRANDFIELD k 2", "HRANDFIELD k 2 WITHVALUES"] {
        assert_eq!(run(&mut s, cmd).1, wrongtype, "{cmd}");
    }
}

#[test]
fn zadd_takes_each_condition_and_refuses_the_clashing_ones() {
    let mut s = Store::new();
    assert_eq!(run(&mut s, "ZADD z XX 1 m").1, b":0\r\n", "XX adds no new member");
    assert_eq!(run(&mut s, "ZADD z 5 m").1, b":1\r\n");
    assert_eq!(run(&mut s, "ZADD z LT CH 7 m").1, b":0\r\n", "LT keeps the lower score");
    assert_eq!(run(&mut s, "ZADD z LT CH 3 m").1, b":1\r\n");
    assert_eq!(run(&mut s, "ZSCORE z m").1, b"$1\r\n3\r\n");
    let clash = b"-ERR GT, LT, and/or NX options at the same time are not compatible\r\n";
    for cmd in ["ZADD z GT LT 1 m", "ZADD z NX GT 1 m", "ZADD z NX LT 1 m"] {
        assert_eq!(run(&mut s, cmd).1, clash, "{cmd}");
    }
    // a condition on a key of another type is refused by type, as plain ZADD is
    let wrongtype = b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n";
    run(&mut s, "SET str v");
    assert_eq!(run(&mut s, "ZADD str XX 1 m").1, wrongtype);
}

#[test]
fn a_scan_refusal_displays_its_wire_text_without_the_code() {
    use crate::args::ScanOptsError;
    let cases = [
        (ScanOptsError::InvalidCursor, "invalid cursor"),
        (ScanOptsError::NotInteger, "value is not an integer or out of range"),
        (ScanOptsError::Syntax, "syntax error"),
    ];
    for (e, text) in cases {
        assert_eq!(e.to_string(), text);
        assert_eq!(e.as_wire(), format!("ERR {text}"));
    }
}

#[test]
fn the_default_claim_took_and_dropped_nothing() {
    use crate::aof::{Claim, Consumer};
    let c = Claim::default();
    assert!(c.is_empty());
    assert_eq!(c, Claim::new(Vec::new(), Vec::new(), Consumer::Existing));
}

#[test]
fn a_float_argument_takes_every_infinity_spelling_and_refuses_nan() {
    use crate::args::arg_f64;
    for s in ["inf", "+inf", "INF", "Infinity", "+InFiNiTy"] {
        assert_eq!(arg_f64(s.as_bytes()), Some(f64::INFINITY), "{s:?}");
    }
    for s in ["-inf", "-INFINITY", "-Inf"] {
        assert_eq!(arg_f64(s.as_bytes()), Some(f64::NEG_INFINITY), "{s:?}");
    }
    for s in ["nan", "NaN", "+nan", "infin", "infinityx", "", " inf ", "1_0", "0x"] {
        assert_eq!(arg_f64(s.as_bytes()), None, "{s:?}");
    }
    // hexadecimal, as Redis reads it through strtod
    assert_eq!(arg_f64(b"0x1"), Some(1.0));
    assert_eq!(arg_f64(b"\xff"), None);
    assert_eq!(arg_f64(b" -2.5e1\t"), None, "white space around a number is refused");
    assert_eq!(arg_f64(b"-2.5e1"), Some(-25.0));
}

#[test]
fn zadd_and_set_options_match_in_any_case() {
    let mut s = Store::new();
    assert_eq!(run(&mut s, "ZADD z nx Ch 1 a").1, b":1\r\n");
    assert_eq!(run(&mut s, "ZADD z xX cH 2 a").1, b":1\r\n");
    assert_eq!(run(&mut s, "ZADD z iNcR 3 a").1, b"$1\r\n5\r\n");
    assert!(run(&mut s, "ZADD z Nx xx 1 a").1.starts_with(b"-ERR"));
    assert_eq!(run(&mut s, "ZADD z inf b -Inf c").1, b":2\r\n");
    assert_eq!(run(&mut s, "ZADD z 4 d 5").1, b"-ERR syntax error\r\n");
    assert_eq!(run(&mut s, "ZADD z x d").1, b"-ERR value is not a valid float\r\n");
    assert!(run(&mut s, "ZADD z INCR 1 a 2 b").1.starts_with(b"-ERR INCR"));
    assert_eq!(run(&mut s, "ZRANGE z 0 -1").1, b"*3\r\n$1\r\nc\r\n$1\r\na\r\n$1\r\nb\r\n");
    assert_eq!(run(&mut s, "SET k v nX pX 100000").1, b"+OK\r\n");
    assert_eq!(run(&mut s, "SET k v Nx").1, b"$-1\r\n");
    assert!(run(&mut s, "SET k v bogus").1.starts_with(b"-ERR syntax"));
}

/// `INCREX` is recorded as a `SET` and the `PEXPIREAT` of the deadline the
/// key holds (or a `DEL`), forms every release reads, that, replayed on the
/// state it started from, leave the same value and deadline.
#[test]
fn increx_is_recorded_as_the_set_it_amounts_to() {
    let cases: &[(&str, Option<&[&str]>)] = &[
        ("INCREX k BYINT 2", Some(&["SET k 7", "PEXPIREAT k 99999999999000"])),
        ("INCREX k BYINT 2 EX 50 ENX", Some(&["SET k 7", "PEXPIREAT k 99999999999000"])),
        ("INCREX k BYINT 2 PERSIST", Some(&["SET k 7"])),
        (
            "INCREX k BYFLOAT 0.5 PXAT 99999999999999",
            Some(&["SET k 5.5", "PEXPIREAT k 99999999999999"]),
        ),
        ("INCREX k BYINT 2 PXAT 1", Some(&["DEL k"])),
        ("INCREX k BYINT 2 UBOUND 6 EX 50", None),
    ];
    for &(cmd, want) in cases {
        let start = || {
            let mut s = Store::new();
            run(&mut s, "SET k 5 PXAT 99999999999000");
            s
        };
        let (mut live, mut replayed) = (start(), start());
        let (effect, _) = run(&mut live, cmd);
        let frames = match (effect, want) {
            (Some(Effect::Record(r)), Some(_)) => vec![r],
            (Some(Effect::Records(f)), Some(_)) => f,
            (effect, None) => {
                assert_eq!(effect, Some(Effect::Unchanged), "{cmd}");
                Vec::new()
            }
            (effect, _) => panic!("{cmd}: {effect:?}"),
        };
        let lines: Vec<String> =
            frames.iter().map(|f| String::from_utf8(f.join(&b' ')).unwrap()).collect();
        assert_eq!(lines, want.unwrap_or(&[]), "{cmd}");
        for line in &lines {
            run(&mut replayed, line);
        }
        assert_eq!(live.get(b"k").unwrap(), replayed.get(b"k").unwrap(), "{cmd}");
        // each store reads the clock to turn its deadline back into unix time
        let (a, b) = (live.deadline_unix_ms(b"k"), replayed.deadline_unix_ms(b"k"));
        assert_eq!(a.is_some(), b.is_some(), "{cmd}");
        assert!(a.zip(b).is_none_or(|(a, b)| a.abs_diff(b) <= 1), "{cmd}: {a:?} {b:?}");
    }
}

/// `HGETDEL`, `HGETEX` and `HSETEX` are recorded as frames that, replayed
/// on the state they started from, leave the same fields and deadlines.
#[test]
fn hash_field_ttl_commands_record_what_they_did() {
    let cases: &[(&str, &[&str])] = &[
        ("HGETDEL h FIELDS 3 a a x", &["HDEL h a"]),
        ("HGETDEL h FIELDS 1 x", &[]),
        ("HGETEX h PXAT 70000000000000 FIELDS 2 a x", &["HPEXPIREAT h 70000000000000 FIELDS 1 a"]),
        ("HGETEX h PERSIST FIELDS 2 a b", &["HPERSIST h FIELDS 1 a"]),
        ("HGETEX h PXAT 1 FIELDS 2 a b", &["HDEL h a b"]),
        ("HGETEX h FIELDS 1 a", &[]),
        ("HSETEX h FIELDS 2 a 7 c 8", &["HSET h a 7 c 8"]),
        ("HSETEX h FNX FIELDS 1 a 7", &[]),
        (
            "HSETEX h FXX PXAT 70000000000000 FIELDS 1 b 7",
            &["HSET h b 7", "HPEXPIREAT h 70000000000000 FIELDS 1 b"],
        ),
        (
            "HSETEX h KEEPTTL FIELDS 3 a 7 b 8 c 9",
            &["HSET h a 7 b 8 c 9", "HPEXPIREAT h 69999999999000 FIELDS 1 a"],
        ),
        ("HSETEX h PXAT 1 FIELDS 2 a 7 c 8", &["HDEL h a c"]),
    ];
    let words = |s: &str| s.split(' ').map(|p| p.as_bytes().to_vec()).collect::<Vec<_>>();
    for &(cmd, want) in cases {
        let start = || {
            let mut s = Store::new();
            run(&mut s, "HSET h a 1 b 2");
            run(&mut s, "HPEXPIREAT h 69999999999000 FIELDS 1 a");
            s
        };
        let (mut live, mut replayed) = (start(), start());
        let (effect, _) = run(&mut live, cmd);
        let frames = match effect {
            Some(Effect::Record(f)) => vec![f],
            Some(Effect::Records(f)) => f,
            _ => Vec::new(),
        };
        assert_eq!(frames, want.iter().map(|w| words(w)).collect::<Vec<_>>(), "{cmd}");
        for f in &frames {
            run(&mut replayed, &String::from_utf8(f.join(&b' ')).unwrap());
        }
        let fields: [&[u8]; 3] = [b"a", b"b", b"c"];
        assert_eq!(live.hmget(b"h", &fields), replayed.hmget(b"h", &fields), "{cmd}");
        let d = |s: &Store| s.hash_field_deadlines(b"h", &fields);
        assert_eq!(d(&live), d(&replayed), "{cmd}");
    }
}

/// `XDELEX` / `XACKDEL` are recorded as `XACK`s and an `XDEL` that,
/// replayed on the state they started from, leave the same entries and
/// pending lists.
#[cfg(feature = "streams-geo")]
#[test]
fn stream_deletions_record_what_they_did() {
    let cases: &[(&str, &[&str])] = &[
        ("XDELEX s IDS 2 1-0 9-0", &["XDEL s 1-0"]),
        ("XDELEX s DELREF IDS 2 1-0 3-0", &["XACK s g1 1-0", "XACK s g2 1-0", "XDEL s 1-0 3-0"]),
        // neither group has read 3-0, and both hold 1-0
        ("XDELEX s ACKED IDS 2 1-0 3-0", &[]),
        ("XDELEX s IDS 1 9-0", &[]),
        ("XACKDEL s g1 IDS 2 1-0 3-0", &["XACK s g1 1-0", "XDEL s 1-0"]),
        ("XACKDEL s g1 ACKED IDS 1 1-0", &["XACK s g1 1-0"]),
        ("XACKDEL s g2 DELREF IDS 1 1-0", &["XACK s g2 1-0", "XACK s g1 1-0", "XDEL s 1-0"]),
        ("XACKDEL s nogroup IDS 1 1-0", &[]),
    ];
    let words = |s: &str| s.split(' ').map(|p| p.as_bytes().to_vec()).collect::<Vec<_>>();
    let start = || {
        let mut s = Store::new();
        for c in ["XADD s 1-0 f v", "XADD s 2-0 f v", "XADD s 3-0 f v", "XGROUP CREATE s g1 0"] {
            run(&mut s, c);
        }
        run(&mut s, "XGROUP CREATE s g2 0");
        run(&mut s, "XREADGROUP GROUP g1 c1 COUNT 2 STREAMS s >");
        run(&mut s, "XREADGROUP GROUP g2 c2 COUNT 1 STREAMS s >");
        s
    };
    for &(cmd, want) in cases {
        let (mut live, mut replayed) = (start(), start());
        let argv = Argv::from(words(cmd));
        let frames = match run(&mut live, cmd).0 {
            Some(Effect::Record(f)) => vec![f],
            Some(e) => crate::aof::deferred_frames(&live, &argv, &e)
                .iter()
                .map(|f| (0..f.len()).map(|i| f[i].to_vec()).collect())
                .collect(),
            None => Vec::new(),
        };
        let got: Vec<String> =
            frames.iter().map(|f| String::from_utf8(f.join(&b' ')).unwrap()).collect();
        assert_eq!(got, want, "{cmd}");
        for f in &got {
            run(&mut replayed, f);
        }
        for read in ["XRANGE s - +", "XPENDING s g1", "XPENDING s g2"] {
            assert_eq!(run(&mut live, read).1, run(&mut replayed, read).1, "{cmd}: {read}");
        }
    }
}

/// `XINFO STREAM … FULL` shows a released entry with no consumer and no
/// delivery time, and counts it as `nacked-count`, as Redis 8.10.2 does.
/// The stream's head is compared elsewhere: Redis adds idempotent-write
/// fields there that kevy does not serve.
#[cfg(feature = "streams-geo")]
#[test]
fn xinfo_full_shows_released_entries_as_redis_does() {
    let mut s = Store::new();
    for c in ["XADD s 1-0 f v", "XADD s 2-0 f v", "XGROUP CREATE s g 0"] {
        run(&mut s, c);
    }
    run(&mut s, "XNACK s g FAIL IDS 1 1-0 FORCE RETRYCOUNT 3");
    let reply = run(&mut s, "XINFO STREAM s FULL").1;
    let at = reply.windows(10).position(|w| w == b"$6\r\ngroups").expect("a groups field");
    let redis = b"$6\r\ngroups\r\n*1\r\n*16\r\n$4\r\nname\r\n$1\r\ng\r\n$17\r\nlast-delivered-id\r\n$3\r\n0-0\r\n$12\r\nentries-read\r\n$-1\r\n$3\r\nlag\r\n:2\r\n$9\r\npel-count\r\n:1\r\n$12\r\nnacked-count\r\n:1\r\n$7\r\npending\r\n*1\r\n*4\r\n$3\r\n1-0\r\n$0\r\n\r\n:0\r\n:3\r\n$9\r\nconsumers\r\n*0\r\n";
    assert_eq!(String::from_utf8_lossy(&reply[at..]), String::from_utf8_lossy(redis));
}

/// `XNACK` reads no clock, so the command itself is its record: replayed
/// on the state it started from, it leaves the same pending list.
#[cfg(feature = "streams-geo")]
#[test]
fn xnack_is_recorded_as_it_ran() {
    let start = || {
        let mut s = Store::new();
        for c in ["XADD s 1-0 f v", "XADD s 2-0 f v", "XADD s 3-0 f v", "XGROUP CREATE s g 0"] {
            run(&mut s, c);
        }
        run(&mut s, "XREADGROUP GROUP g c COUNT 2 STREAMS s >");
        s
    };
    for cmd in [
        "XNACK s g SILENT IDS 2 1-0 9-0",
        "XNACK s g FATAL IDS 1 2-0 RETRYCOUNT 4",
        "XNACK s g FAIL IDS 1 3-0 FORCE",
    ] {
        let (mut live, mut replayed) = (start(), start());
        assert_eq!(run(&mut live, cmd).0, Some(Effect::Write), "{cmd}");
        run(&mut replayed, cmd);
        // the summary counts each consumer's entries; the long idle bound
        // lists exactly the released ones, whose idle time reads -1
        for read in ["XPENDING s g", "XPENDING s g IDLE 99999999 - + 10"] {
            assert_eq!(run(&mut live, read).1, run(&mut replayed, read).1, "{cmd}: {read}");
        }
    }
    let mut s = start();
    assert_eq!(run(&mut s, "XNACK s g SILENT IDS 1 9-0").0, Some(Effect::Unchanged));
}

/// `LMOVEM` is recorded as the take and the pushes — and, when one list
/// moved whole onto itself, the deadline it kept — so a replay on the
/// state it started from leaves the same lists and deadline.
#[test]
fn lmovem_records_what_it_moved() {
    let cases: &[(&str, &[&str])] = &[
        ("LMOVEM s d LEFT LEFT COUNT 2 OBO", &["LPOP s 2", "LPUSH d a b"]),
        ("LMOVEM s d RIGHT LEFT COUNT 2 BULK", &["RPOP s 2", "LPUSH d c b"]),
        ("LMOVEM s s LEFT RIGHT COUNT 2 BULK", &["LPOP s 2", "RPUSH s a b"]),
        (
            "LMOVEM s s RIGHT LEFT COUNT 9 OBO",
            &["RPOP s 3", "LPUSH s c b a", "PEXPIREAT s 9999999999999"],
        ),
        ("LMOVEM s d LEFT RIGHT EXACTLY 4 OBO", &[]),
    ];
    let words = |s: &str| s.split(' ').map(|p| p.as_bytes().to_vec()).collect::<Vec<_>>();
    let start = || {
        let mut s = Store::new();
        run(&mut s, "RPUSH s a b c");
        run(&mut s, "PEXPIREAT s 9999999999999");
        s
    };
    for &(cmd, want) in cases {
        let (mut live, mut replayed) = (start(), start());
        let frames = match run(&mut live, cmd).0 {
            Some(Effect::Records(f)) => f,
            Some(Effect::Record(f)) => vec![f],
            _ => Vec::new(),
        };
        // a deadline read back as unix time may be one millisecond early:
        // the store keeps it on a monotonic clock
        let ms = |f: &Vec<Vec<u8>>| String::from_utf8_lossy(&f[2]).parse::<u64>().unwrap();
        let mut want: Vec<Vec<Vec<u8>>> = want.iter().map(|w| words(w)).collect();
        if let (Some(g), Some(w)) = (frames.last(), want.last_mut())
            && g[0] == b"PEXPIREAT"
        {
            assert!(ms(w).abs_diff(ms(g)) <= 1, "{cmd}: deadline {g:?}");
            w[2] = g[2].clone();
        }
        assert_eq!(frames, want, "{cmd}");
        for f in &frames {
            run(&mut replayed, &String::from_utf8(f.join(&b' ')).unwrap());
        }
        for read in ["LRANGE s 0 -1", "LRANGE d 0 -1"] {
            assert_eq!(run(&mut live, read).1, run(&mut replayed, read).1, "{cmd}: {read}");
        }
        let at = |s: &Store| s.deadline_unix_ms(b"s").unwrap_or(0);
        assert!(at(&live).abs_diff(at(&replayed)) <= 1, "{cmd}: deadline");
    }
}

#[test]
fn offsets_past_a_strings_limit_are_refused_as_redis_refuses_them() {
    let mut s = Store::new();
    let bit = b"-ERR bit offset is not an integer or out of range\r\n".to_vec();
    assert_eq!(run(&mut s, "SETBIT b 4294967296 1").1, bit);
    assert_eq!(run(&mut s, "GETBIT b 4294967296").1, bit);
    let big = b"-ERR string exceeds maximum allowed size (proto-max-bulk-len)\r\n".to_vec();
    assert_eq!(run(&mut s, "SETRANGE k 536870912 x").1, big);
    assert_eq!(run(&mut s, "SETRANGE k 536870912 ").1, b":0\r\n".to_vec());
    assert_eq!(run(&mut s, "EXISTS k").1, b":0\r\n".to_vec());
}

/// Write forms that came after 7.0 are recorded only as a bare `SET`,
/// `PEXPIREAT`, `PERSIST`, `DEL` or `MSET`, which every older release
/// replays: one replaying this log, or replicating from it, keeps them.
#[test]
fn newer_write_forms_are_recorded_in_forms_older_releases_read() {
    let older = |f: &Vec<Vec<u8>>| match f[0].as_slice() {
        b"SET" | b"PEXPIREAT" => f.len() == 3,
        b"PERSIST" | b"DEL" => f.len() == 2,
        b"MSET" => f.len() % 2 == 1,
        _ => false,
    };
    let mut s = Store::new();
    run(&mut s, "SET a v EX 1000");
    for cmd in [
        "SET a v KEEPTTL",
        "SET a w IFEQ v",
        "SET a x IFNE q",
        "SET a y GET",
        "SET a z EXAT 4102444800",
        "SET a z PXAT 4102444800000",
        "GETEX a PERSIST",
        "GETEX a EXAT 4102444800",
        "GETEX a PX 100000",
        "INCREX n BYINT 1",
        "INCREX n BYINT 1 EX 100",
        "INCREX n BYFLOAT 1.5 PERSIST",
        "MSETEX 2 m1 v m2 w EX 100",
        "MSETEX 1 m1 x KEEPTTL",
        "MSETEX 1 m3 x",
    ] {
        let frames = match run(&mut s, cmd).0 {
            Some(Effect::Record(f)) => vec![f],
            Some(Effect::Records(f)) => f,
            other => panic!("{cmd}: {other:?}"),
        };
        assert!(frames.iter().all(older), "{cmd}: {frames:?}");
    }
}
