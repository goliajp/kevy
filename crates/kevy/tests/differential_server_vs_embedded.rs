//! The differential harness: does the embedded facade answer what the server
//! answers?
//!
//! The clone atlas (`tools/clone_atlas.py`, 2026-08-27) found one pair
//! dominating every other duplication signal in the workspace:
//! `kevy-embedded` against `kevy`, 35 of the top 60 cross-crate pairs and 751
//! shared fingerprints, an order of magnitude past anything else. The matches
//! line up command by command — `dispatch/idx_create.rs` with `cmd_index.rs`,
//! `dispatch/zset.rs` with `cmd_zadd.rs`, `dispatch/view.rs` with
//! `cmd_view.rs` — across roughly 4,077 and 5,336 lines.
//!
//! Shape matching is not proof that two implementations agree, and the atlas
//! says so itself: fingerprints find code that was copied, never two
//! different implementations of one capability. This is the instrument that
//! can settle it, because both sides expose the same observable:
//!
//! * server:   `kevy::KevyCommands::dispatch(&mut Store, argv) -> Vec<u8>`
//! * embedded: `kevy_embedded::Store::dispatch_argv(argv, &mut Vec<u8>)`
//!
//! Both take an argv and produce RESP bytes. So the comparison is
//! byte-for-byte with nothing to interpret, no socket, and no server process.
//!
//! What this decides: whether the duplication is redundancy that could be
//! removed, or two implementations that genuinely differ and must both exist.
//! Divergence is not automatically a bug — the two have different transports
//! and different lifetimes — but every divergence must be *named*, in
//! `EXPECTED`, with the reason. An unnamed one fails the test.

use std::collections::BTreeSet;

/// One in-process server dispatcher per thread, so per-state caches persist
/// across a corpus the way they do for a real connection.
fn server_reply(store: &mut kevy_store::Store, argv: &[Vec<u8>]) -> Vec<u8> {
    thread_local! {
        static KEVY: kevy::KevyCommands = kevy::KevyCommands::new();
    }
    let a = kevy::Argv::from(argv.to_vec());
    KEVY.with(|k| k.dispatch(store, &a))
}

fn embedded_reply(store: &kevy_embedded::Store, argv: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    store.dispatch_argv(argv, &mut out);
    out
}

fn argv(cmd: &str) -> Vec<Vec<u8>> {
    cmd.split(' ').map(|s| s.as_bytes().to_vec()).collect()
}

/// The corpus. Ordered and stateful on purpose: a reply that depends on what
/// came before is exactly where two implementations drift apart.
///
/// It leans on the surface the clone atlas flagged — index, zset, view — and
/// on error shapes, because an error string is where a second implementation
/// is most likely to have been written rather than shared.
const CORPUS: &[&str] = &[
    // basics
    "PING",
    "SET k v",
    "GET k",
    "EXISTS k",
    "TYPE k",
    "STRLEN k",
    "APPEND k more",
    "GET k",
    "DEL k",
    "GET k",
    "SET n 10",
    "INCR n",
    "INCRBY n 5",
    "DECR n",
    "GET n",
    // wrong types and arities: the error surface
    "LPUSH n x",
    "INCR",
    "SET",
    "GET a b c",
    "EXPIRE k",
    "SUBSCRIBE",
    // hash
    "HSET h f1 v1 f2 v2",
    "HGET h f1",
    "HMGET h f1 f2 missing",
    "HLEN h",
    "HDEL h f1",
    "HGETALL h",
    "HINCRBY h counter 3",
    "HSETNX h f2 nope",
    "HGET h f2",
    // list
    "RPUSH l a b c",
    "LRANGE l 0 -1",
    "LLEN l",
    "LPOP l",
    "LINDEX l 0",
    // set
    "SADD s a b c",
    "SMEMBERS s",
    "SISMEMBER s a",
    "SCARD s",
    "SREM s a",
    // zset
    "ZADD z 1 one 2 two 3 three",
    "ZSCORE z two",
    "ZCARD z",
    "ZRANGE z 0 -1",
    "ZRANGE z 0 -1 WITHSCORES",
    "ZRANGEBYSCORE z 1 2",
    "ZINCRBY z 5 one",
    "ZSCORE z one",
    "ZRANK z three",
    "ZREM z two",
    "ZCOUNT z 0 10",
    "ZADD z notanumber x",
    // keyspace
    "DBSIZE",
    // A remaining-time read is a function of when it was asked, and this
    // harness asks the two surfaces one after the other. PERSIST's own
    // answer proves the deadline was set (1 = one removed); the TTL that
    // follows is -1, which is about existence rather than the clock.
    // `kevy-embedded/tests/dispatch_oracle.rs` solves the same problem the
    // other way, with an IntSlack(1) tolerance — either is fine, comparing
    // the live value byte-for-byte is not.
    "EXPIRE n 100",
    "PERSIST n",
    "TTL n",
    "TTL nosuchkey",
    "RENAME n n2",
    "GET n2",
    // every verb the shared command layer runs for both surfaces, so the
    // register below can hold that none is left undriven; replies that
    // depend on the clock or on a random draw are kept out
    "DECRBY n2 3",
    "SETNX sn a",
    "SETNX sn b",
    "GETSET sn c",
    "GETDEL sn",
    "GETDEL sn",
    "SET f 1",
    "INCRBYFLOAT f 1.5",
    "SET r hello",
    "GETRANGE r 1 3",
    "SETRANGE r 5 world",
    "SETRANGE r abc x",
    "GETEX r",
    "GETEX r EX 100",
    "GETEX r XX 1",
    "SET t v PX 100000 NX",
    "SET t w NX",
    "SET t w XX EX 0",
    "DIGEST r",
    "DIGEST nokey",
    "SET dx v",
    "DELEX dx IFEQ w",
    "DELEX dx IFDNE 0000000000000000",
    "DELEX dx",
    "INCREX ix",
    "INCREX ix BYFLOAT 0.5 UBOUND 2 SATURATE EX 100",
    "INCREX ix BYINT 1 LBOUND 5",
    "INCREX ix BYFLOAT 1 UBOUND -inf",
    "INCREX ix PERSIST",
    "TTL ix",
    "INCREX ix EXAT 1",
    "EXISTS ix",
    "HSETEX hx FIELDS 2 a 1 b 2",
    "HSETEX hx FNX FIELDS 1 a 9",
    "HSETEX hx EX 100 FIELDS 1 a 3",
    "HSETEX hx KEEPTTL FIELDS 1 a 4",
    "HTTL hx FIELDS 2 a b",
    "HGETEX hx PERSIST FIELDS 2 a b",
    "HGETDEL hx FIELDS 3 a a z",
    "HGETEX hx FIELDS 1 b",
    "HSETEX hx PXAT 1 FIELDS 1 b 1",
    "EXISTS hx",
    "LRANGE hx 01 2",
    "EXPIRE t 010",
    "SET t q IFDEQ 0a51 GET",
    "SET t v IFNE w KEEPTTL GET",
    "BITCOUNT r 3 20 BIT",
    "BITPOS r 0 2 30 BIT",
    "SETBIT b 7 1",
    "GETBIT b 7",
    "BITCOUNT b",
    "BITPOS b 1",
    "BITPOS b 3",
    "HEXISTS h f2",
    "HINCRBYFLOAT h fl 2.5",
    "HKEYS h",
    "HVALS h",
    "HSET one only 1",
    "HRANDFIELD one",
    "HRANDFIELD one 0",
    "HSCAN h 0 MATCH f*",
    "HEXPIRE h 100 FIELDS 1 f2",
    "HPERSIST h FIELDS 1 f2",
    "HTTL h FIELDS 1 f2",
    "HPTTL h FIELDS 2 f2 nope",
    "HPEXPIRE h 100000 NX FIELDS 1 f2",
    "HPEXPIREAT h 1 FIELDS 1 f2",
    "HPEXPIRE h 100 FIELDS 3 f2",
    "HSET h t1 v1 t2 v2",
    "HEXPIREAT h 4102444800 FIELDS 1 t1",
    "HEXPIRETIME h FIELDS 2 t1 t2",
    "HPEXPIRETIME h FIELDS 2 t1 nope",
    "HEXPIREAT h -1 FIELDS 1 t1",
    "HEXPIRE h 100 BAD 1 t1",
    "HSTRLEN h t2",
    "HSTRLEN h nope",
    "LPUSHX nolist a",
    "RPUSHX nolist a",
    "LPUSH l x y",
    "LPUSHX l p",
    "RPUSHX l q r",
    "SUBSTR r 1 3",
    "SET lc1 ohmytext",
    "SET lc2 mynewtext",
    "LCS lc1 lc2",
    "LCS lc1 lc2 IDX MINMATCHLEN 2 WITHMATCHLEN",
    "LCS lc1 nokey LEN",
    "SADD sc1 a b c",
    "SADD sc2 b c d",
    "SINTERCARD 2 sc1 sc2",
    "SINTERCARD 2 sc1 sc2 LIMIT 1",
    "SINTERCARD 0 sc1",
    "ZADD zc1 1 a 2 b 3 c",
    "ZADD zc2 10 b 20 c 30 d",
    "ZINTER 2 zc1 zc2 WITHSCORES",
    "ZUNION 2 zc1 zc2 WEIGHTS 2 1 AGGREGATE MAX WITHSCORES",
    "ZDIFF 2 zc1 zc2",
    "ZDIFF 0 zc1",
    "ZADD lexz 0 a 0 b 0 c 0 d 0 e",
    "ZRANGEBYLEX lexz [b (e",
    "ZRANGEBYLEX lexz - + LIMIT 1 2",
    "ZREVRANGEBYLEX lexz + - LIMIT 0 2",
    "ZRANGE lexz (a [d BYLEX REV",
    "ZRANGE zc1 (1 +inf BYSCORE LIMIT 0 1 WITHSCORES",
    "ZLEXCOUNT lexz [b +",
    "ZLEXCOUNT lexz x y",
    "ZREMRANGEBYLEX lexz [d +",
    "ZRANGE lexz 0 -1",
    "ZRANGESTORE zdst zc2 (5 +inf BYSCORE LIMIT 0 2",
    "ZRANGE zdst 0 -1 WITHSCORES",
    "ZRANGESTORE zdst nozset 0 -1",
    "EXISTS zdst",
    "ZRANGESTORE zdst zc1 0 -1 WITHSCORES",
    "SADD sm1 a b",
    "SADD sm2 x",
    "SMOVE sm1 sm2 a",
    "SMOVE sm1 sm2 nope",
    "SMOVE sm1 smnew b",
    "SMOVE sm2 sm2 x",
    "SMOVE nokey sm2 x",
    "SMOVE sm2 lc1 x",
    "MSETNX mx1 a mx2 b",
    "MSETNX mx2 x mx3 y",
    "EXISTS mx3",
    "MSETNX mx1",
    "PFADD hll1 a b c",
    "PFADD hll1 a",
    "PFADD hll1",
    "PFADD hll2 x y",
    "GET hll1",
    "PFCOUNT hll1",
    "GET hll1",
    "PFCOUNT hll1 hll2 nohll",
    "PFMERGE hllm hll1 hll2",
    "GET hllm",
    "PFCOUNT hllm",
    "PFADD bf1 a",
    "PFCOUNT bf1",
    "PFMERGE hllm bf1",
    "PFADD srt a",
    "PFCOUNT",
    "RPUSH srt 3 1 2 10 1.5 -2",
    "SORT srt",
    "SORT srt DESC LIMIT 1 2",
    "SORT srt ALPHA",
    "SORT srt BY nosort DESC",
    "SORT srt GET # GET #",
    "SORT srt BY w_*",
    "SORT srt GET o_*",
    "SORT srt LIMIT 1",
    "SORT srt STORE srtd",
    "LRANGE srtd 0 -1",
    "SORT nosrt STORE srtd",
    "EXISTS srtd",
    "RPUSH srtbad 1 x",
    "SORT srtbad",
    "ZADD srtz 1 c 2 a 3 b",
    "SORT srtz ALPHA DESC",
    "SORT srtz BY nosort LIMIT 1 1",
    "SADD srts 5 3 9",
    "SORT srts",
    "SORT_RO srt LIMIT 0 2",
    "SORT_RO srt STORE x",
    "SORT bf1",
    "SET bf1 a",
    "BITFIELD bf1 GET u8 0 SET i8 #1 -3 INCRBY u4 3 9 GET i16 0",
    "BITFIELD bf1 OVERFLOW SAT INCRBY u8 0 300 OVERFLOW FAIL INCRBY i8 8 -200",
    "BITFIELD bf1 OVERFLOW WRAP SET u8 0 300 GET u8 0",
    "BITFIELD bfnew GET u8 100",
    "EXISTS bfnew",
    "BITFIELD bfnew2 OVERFLOW FAIL INCRBY u8 16 300",
    "GET bfnew2",
    "BITFIELD bf1 GET u64 0",
    "BITFIELD bf1 SET u8 -1 1",
    "BITFIELD bf1 OVERFLOW BAD",
    "BITFIELD sm2 GET u8 0",
    "BITFIELD_RO bf1 GET i16 0 GET u63 0",
    "BITFIELD_RO bf1 SET u8 0 1",
    "SET et1 v",
    "EXPIREAT et1 4102444800",
    "EXPIRETIME et1",
    "PEXPIRETIME et1",
    "EXPIRETIME bf1",
    "PEXPIRETIME noket",
    "SMISMEMBER sm2 x a nope",
    "SMISMEMBER noset a",
    "SMISMEMBER bf1 a",
    "RPOP l",
    "LSET l 0 z",
    "LINSERT l BEFORE z w",
    "LINSERT l AFTER missing w",
    "LREM l 0 w",
    "LTRIM l 0 0",
    "LRANGE l 0 -1",
    "SADD solo m",
    "SRANDMEMBER solo",
    "SPOP solo",
    "SPOP solo",
    "ZREVRANGE z 0 -1 WITHSCORES",
    "ZREVRANGEBYSCORE z +inf -inf LIMIT 0 1",
    "ZADD q 1 a 2 b 3 c 4 d 5 e",
    "ZPOPMIN q",
    "ZREVRANK q c",
    "ZREVRANK q c WITHSCORE",
    "ZMSCORE q c nope e",
    "ZPOPMAX q",
    "ZRANDMEMBER nope",
    "ZRANDMEMBER q 0",
    "ZADD q1 7 only",
    "ZRANDMEMBER q1 -2 WITHSCORES",
    "ZMPOP 2 nope q1 MAX COUNT 2",
    "ZMPOP 1 nope MIN",
    "ZMPOP 0 q MIN",
    "RPUSH ml a b c",
    "LMPOP 2 nope ml RIGHT COUNT 2",
    "LMPOP 1 ml LEFT COUNT 0",
    "ZPOPMIN.BELOW q 3",
    "ZREMRANGEBYRANK q 0 0",
    "ZREMRANGEBYSCORE q (4 +inf",
    "ZSCAN q 0",
    "ZADD q GT CH 1 d",
    "ZADD q INCR 2 d",
    "ZRANGEBYSCORE q -inf +inf WITHSCORES LIMIT 0 -1",
    "EXISTS n2 nope n2",
    "TOUCH n2",
    "PTTL n2",
    "PEXPIRE n2 100000",
    "PERSIST n2",
    "EXPIREAT n2 4102444800",
    "PERSIST n2",
    "PEXPIREAT n2 1",
    "EXISTS n2",
    "MSET m1 a m2 b",
    "RENAMENX m1 m2",
    "RENAMENX m1 m3",
    "UNLINK m2 m3",
    // streams: explicit IDs only, and no reply that carries an idle time
    "XADD st 1-1 f v",
    "XADD st 2-1 f w",
    "XADD st MAXLEN 5 3-1 g x",
    "XADD st 1-0 f v",
    "XADD nost NOMKSTREAM 1-1 a b",
    "XLEN st",
    "XRANGE st - +",
    "XRANGE st - + COUNT 1",
    "XREVRANGE st + - COUNT 2",
    "XREAD COUNT 1 STREAMS st 0",
    "XREAD STREAMS st 3-1",
    "XGROUP CREATE st g 0",
    "XGROUP CREATE nost g 0",
    "XREADGROUP GROUP g c1 COUNT 2 STREAMS st >",
    "XACKDEL st g ACKED IDS 1 1-1",
    "XDELEX st DELREF IDS 2 2-1 9-9",
    "XDELEX st ACKED IDS 1 3-1",
    "XACKDEL st nogroup IDS 1 1-1",
    "XDELEX st IDS 1 abc",
    "MSETEX 2 msa 1 msb 2 NX EX 100",
    "MSETEX 2 msa 1 msb 2 NX",
    "MSETEX 2 msa 3 msb 4 XX KEEPTTL",
    "TTL msb",
    "MSETEX 2 msa 1 msb",
    "MSETEX 1 msa 1 PXAT 1",
    "EXISTS msa",
    "SADD sca 1 2 3",
    "SADD scb 3 4",
    "SUNIONCARD 2 sca scb",
    "SUNIONCARD 2 sca scb LIMIT 2",
    "SDIFFCARD 2 sca scb",
    "SDIFFCARD 2 nokey sca",
    "XADD stn 1-0 f v",
    "XADD stn 2-0 f v",
    "XGROUP CREATE stn gn 0",
    "XREADGROUP GROUP gn cn STREAMS stn >",
    "XNACK stn gn FAIL IDS 2 1-0 9-0 RETRYCOUNT 3",
    "XPENDING stn gn",
    "XPENDING stn gn IDLE 99999999 - + 10",
    "XAUTOCLAIM stn gn cm 99999999 0 JUSTID",
    "XNACK stn gn BOGUS IDS 1 1-0",
    "XNACK stn nog SILENT IDS 1 1-0",
    "XPENDING st g",
    "XACK st g 1-1",
    "XCLAIM st g c2 0 2-1 JUSTID",
    "XAUTOCLAIM st g c3 0 0 JUSTID",
    "XINFO GROUPS st",
    "XDEL st 3-1",
    "XTRIM st MAXLEN 1",
    "XSETID st 9-9",
    "XADD st 5-1 f v",
    "TYPE st",
    // geo
    "GEOADD g 13.361389 38.115556 Palermo 15.087269 37.502669 Catania",
    "GEOADD g XX CH 13.361389 38.2 Palermo",
    "GEOADD g 200 100 bad",
    "GEOPOS g Palermo nope",
    "GEODIST g Palermo Catania km",
    "GEOHASH g Palermo Catania",
    "GEOSEARCH g FROMLONLAT 15 37 BYRADIUS 200 km ASC WITHDIST",
    "GEOSEARCHSTORE gs g FROMMEMBER Palermo BYRADIUS 200 km STOREDIST",
    "GEORADIUS g 15 37 200 km ASC WITHCOORD",
    "GEORADIUSBYMEMBER g Palermo 200 km STORE gr",
    "ZRANGE gr 0 -1 WITHSCORES",
    // XINFO on groups with no consumer, so no reply carries a clock
    "XADD xi 1-1 a 1",
    "XADD xi 2-1 b 2",
    "XADD xi 3-1 c 3",
    "XGROUP CREATE xi g0 0 ENTRIESREAD 1",
    "XGROUP CREATE xi g1 $",
    "XGROUP CREATE xi g2 0 ENTRIESREAD -2",
    "XINFO STREAM xi",
    "XINFO STREAM xi FULL COUNT 2",
    "XINFO GROUPS xi",
    "XGROUP SETID xi g0 2-1 ENTRIESREAD 2",
    "XGROUP SETID xi nog 0",
    "XDEL xi 3-1",
    "XINFO GROUPS xi",
    "XTRIM xi MAXLEN 1",
    "XINFO STREAM xi",
    "XINFO CONSUMERS xi g0",
    "XINFO CONSUMERS xi nog",
    "XINFO STREAM nokey",
    "XINFO STREAM xi FULL COUNT x",
    "XINFO HELP",
    "XINFO bogus",
    // the internal record verb: both refuse it from a caller, in one wording
    "XINTERNAL.CONSUMERSEEN st g c 1",
    "TYPE q",
    // arrays
    "ARSET ar 0 a b c",
    "ARSET ar 9223372036854775813 far",
    "ARMSET ar 5 7 6 x",
    "ARGET ar 1",
    "ARGET ar nope",
    "ARMGET ar 0 4 9223372036854775813",
    "ARGETRANGE ar 0 6",
    "ARLEN ar",
    "ARCOUNT ar",
    "ARNEXT ar",
    "ARINSERT ar i1 i2",
    "ARSEEK ar 100",
    "ARINSERT ar at100",
    "ARSCAN ar 0 18446744073709551614",
    "ARGREP ar - + RE ^[a-c]$ WITHVALUES",
    "ARGREP ar 0 200 GLOB I* NOCASE",
    "AROP ar 0 10 SUM",
    "AROP ar 0 10 USED",
    "ARLASTITEMS ar 3 REV",
    "ARINFO ar FULL",
    "ARDEL ar 1 2 3",
    "ARDELRANGE ar 0 0 100 200",
    "ARRING ring 3 r1 r2 r3 r4",
    "ARGETRANGE ring 0 2",
    "ARINFO nope",
    "TYPE ar",
    "FLUSHALL",
    "DBSIZE",
    // index — dispatch/idx_create.rs against cmd_index.rs
    "IDX.CREATE t SCHEMA name TEXT age NUMERIC",
    "IDX.LIST",
    "IDX.INFO t",
    "IDX.CREATE t SCHEMA name TEXT",
    "IDX.QUERY t *",
    "IDX.DROP t",
    "IDX.INFO t",
    // view — dispatch/view.rs against cmd_view.rs
    "VIEW.LIST",
    "VIEW.INFO nope",
    // unknown: both sides should agree on not knowing
    "TOTALLY.NOT.A.COMMAND",
    "TOTALLY.NOT.A.COMMAND with args",
];

/// Divergences that are correct, each with the reason it is correct.
///
/// Written after the first run, not before: a reason invented ahead of the
/// measurement is a reason invented to make a test pass. Each was checked
/// against the source before being written down.
///
/// Note that three of these four are boundaries of THIS HARNESS rather than
/// differences between the implementations. That distinction matters and is
/// why the reason, not the entry, is the useful part.
const EXPECTED: &[(&str, &str)] = &[
    (
        "SUBSCRIBE",
        "A real difference, and the right one. The embedded facade exposes          subscription as a typed API — ops.rs:439, `pub fn subscribe(&self,          channels) -> Subscription` — rather than as a RESP verb, because an          in-process caller holds the Subscription object and there is no          connection whose state SUBSCRIBE could change. The server answers          with an arity error because it does know the verb.",
    ),
    (
        "IDX.LIST",
        "A boundary of this harness, not of the server. cmd_resolve.rs:189          routes IDX.LIST to Route::Extension, and the bare KevyCommands          dispatcher driven here does not carry the index runtime, so it          reports the verb as unknown. The server does implement it          (cmd_index_query.rs:86). Closing this means driving the server          through its extension route.",
    ),
    (
        "IDX.QUERY t *",
        "Same harness boundary: cmd_resolve.rs:184 routes IDX.QUERY to          Route::Extension. The server implements it in          cmd_index_query.rs:105.",
    ),
    (
        "VIEW.LIST",
        "Same harness boundary: cmd_resolve.rs:191 routes VIEW.LIST to          Route::Extension. The server implements it in          cmd_view_reduce.rs:182.",
    ),
];

/// Verbs the shared command layer runs for the server only. The embedded
/// engine does not serve them, and says so.
const SERVER_ONLY: &[(&str, &str)] = &[
    ("BLPOP", "blocking; an in-process caller has no connection to park"),
    ("BRPOP", "blocking, as BLPOP"),
    ("BRPOPLPUSH", "blocking, as BLPOP"),
    ("BZPOPMIN", "blocking, as BLPOP"),
    ("BZPOPMAX", "blocking, as BLPOP"),
    ("BZMPOP", "blocking, as BLPOP"),
    ("BLMPOP", "blocking, as BLPOP"),
    ("BLMOVE", "blocking, as BLPOP"),
    ("BLMOVEM", "blocking, as BLMOVE"),
    ("FLUSHDB", "the embedded surface names the one keyspace FLUSHALL"),
    ("HMSET", "the deprecated alias of HSET; the embedded surface never had it"),
    ("LMOVE", "two keys that may live on two embedded shards"),
    ("LMOVEM", "two keys, as LMOVE"),
    ("RPOPLPUSH", "two keys, as LMOVE"),
    ("LPOS", "not on the embedded surface"),
    ("PSETEX", "not on the embedded surface; SET … PX is"),
    ("SETEX", "not on the embedded surface; SET … EX is"),
    ("SSCAN", "not on the embedded surface; the registry ledgers it as a gap"),
];

/// The register over the shared command layer, held both ways: every
/// verb `kevy_verbs::exec` runs is either driven by the corpus above or
/// named as server-only, and a server-only name is one the embedded
/// engine really refuses. A verb added to the layer without a corpus
/// line or a reason fails here.
#[test]
fn every_shared_layer_verb_is_driven_or_server_only() {
    let driven: BTreeSet<&str> = CORPUS.iter().filter_map(|c| c.split(' ').next()).collect();
    let server_only: BTreeSet<&str> = SERVER_ONLY.iter().map(|(n, _)| *n).collect();
    assert!(kevy_verbs::VERBS.len() > 90, "the shared layer's table is nearly empty");
    let embedded = kevy_embedded::Store::open(kevy_embedded::Config::default()).expect("open");
    let mut silent = Vec::new();
    for v in kevy_verbs::VERBS {
        let refused = embedded_reply(&embedded, &argv(v.name)).starts_with(b"-ERR unknown command");
        if server_only.contains(v.name) {
            assert!(refused, "{}: named server-only but the embedded engine serves it", v.name);
        } else if !driven.contains(v.name) {
            silent.push(v.name);
        }
    }
    let stale: Vec<&str> =
        server_only.iter().copied().filter(|n| kevy_verbs::verb(n.as_bytes()).is_none()).collect();
    assert!(silent.is_empty(), "shared-layer verbs the corpus never drives: {silent:?}");
    assert!(stale.is_empty(), "server-only names the shared layer does not run: {stale:?}");
}

fn render(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).replace("\r\n", "\\r\\n").chars().take(160).collect()
}

#[test]
fn embedded_answers_what_the_server_answers() {
    let dir = kevy_tmpdir::TmpDir::new("diff-embedded");
    let mut cfg = kevy_embedded::Config::default();
    cfg = cfg.with_persist(dir.path().to_str().expect("utf8 path"));
    let embedded = kevy_embedded::Store::open(cfg).expect("open embedded store");
    let mut server = kevy_store::Store::new();

    let expected: BTreeSet<&str> = EXPECTED.iter().map(|(c, _)| *c).collect();
    let mut diverged = Vec::new();
    let mut agreed = 0usize;

    for cmd in CORPUS {
        let a = argv(cmd);
        let s = server_reply(&mut server, &a);
        let e = embedded_reply(&embedded, &a);
        if s == e {
            agreed += 1;
        } else {
            diverged.push((*cmd, s, e));
        }
    }

    let unnamed: Vec<_> = diverged.iter().filter(|(c, _, _)| !expected.contains(c)).collect();

    println!(
        "differential: {} of {} commands agree byte-for-byte; {} diverge \
         ({} named in EXPECTED, {} not)",
        agreed,
        CORPUS.len(),
        diverged.len(),
        diverged.len() - unnamed.len(),
        unnamed.len()
    );
    for (cmd, s, e) in &diverged {
        let tag = if expected.contains(cmd) { "named" } else { "UNNAMED" };
        println!("  [{tag}] {cmd}");
        println!("      server:   {}", render(s));
        println!("      embedded: {}", render(e));
    }

    // A harness that measured nothing must not read as agreement.
    assert!(
        agreed + diverged.len() == CORPUS.len() && !CORPUS.is_empty(),
        "the corpus did not run"
    );

    assert!(
        unnamed.is_empty(),
        "{} command(s) diverge without a stated reason; \
         add each to EXPECTED with why it is correct, or fix the divergence",
        unnamed.len()
    );
}
