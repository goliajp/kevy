//! A cold list, set, sorted set, stream or array answers every command
//! exactly as the same value in memory does. Two stores load the same
//! data; one keeps it hot, the other pushes every key to disk before each
//! command, and each command runs twice (a cold value's first read is
//! served without bringing it back, the second brings it back), so both
//! ways in are compared reply by reply.

use kevy_resp::Argv;
use kevy_store::Store;

use crate::{Effect, exec};

/// Replies whose order is the set's own or random: compared as multisets
/// of lines (each call here asks for every member, so the members match).
const UNORDERED: &[&str] = &["SMEMBERS", "SSCAN", "SRANDMEMBER", "SPOP", "ZRANDMEMBER", "ZSCAN"];

/// The reply, and what the command reports it did (what gets recorded).
fn run(store: &mut Store, cmd: &[Vec<u8>]) -> (Vec<u8>, Effect) {
    let argv = Argv::from(cmd.to_vec());
    let mut buf = [0u8; 32];
    let up = crate::args::upper_verb(&argv[0], &mut buf).to_vec();
    let mut out = Vec::new();
    let ran = exec(store, &up, &argv, &mut out);
    let effect =
        ran.unwrap_or_else(|| panic!("{} is not a verb here", String::from_utf8_lossy(&up)));
    (out, effect)
}

fn words(cmd: &str) -> Vec<Vec<u8>> {
    cmd.split(' ').map(|w| w.as_bytes().to_vec()).collect()
}

/// What a command did, its recorded members in order unless the verb's
/// order is the set's own.
fn normal_effect(cmd: &str, e: Effect) -> Effect {
    let verb = cmd.split(' ').next().unwrap_or_default().to_ascii_uppercase();
    match e {
        Effect::Record(mut parts) if UNORDERED.contains(&verb.as_str()) && parts.len() > 2 => {
            parts[2..].sort();
            Effect::Record(parts)
        }
        e => e,
    }
}

fn normal(cmd: &str, reply: &[u8]) -> Vec<Vec<u8>> {
    let mut lines: Vec<Vec<u8>> = reply.split(|&b| b == b'\n').map(<[u8]>::to_vec).collect();
    let verb = cmd.split(' ').next().unwrap_or_default().to_ascii_uppercase();
    if UNORDERED.contains(&verb.as_str()) {
        lines.sort();
    }
    lines
}

struct Pair {
    hot: Store,
    cold: Store,
    dir: std::path::PathBuf,
    keys: Vec<Vec<u8>>,
}

impl Pair {
    fn new(name: &str, load: &[String], keys: &[&str]) -> Pair {
        let dir =
            std::env::temp_dir().join(format!("kevy-verbs-cold-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cold = Store::new();
        cold.enable_tiering(&dir, 1 << 30).expect("a tier directory");
        let mut hot = Store::new();
        for c in load {
            let w = words(c);
            assert_eq!(run(&mut hot, &w), run(&mut cold, &w), "loading: {c}");
        }
        let keys = keys.iter().map(|k| k.as_bytes().to_vec()).collect();
        let mut p = Pair { hot, cold, dir, keys };
        p.chill();
        assert!(
            p.cold.type_of(&p.keys[0]) != "none" && !p.cold.debug_force_demote(&p.keys[0]),
            "{name}: the main key is not cold"
        );
        p
    }

    /// Push every key to disk; how many went.
    fn chill(&mut self) -> usize {
        self.keys.iter().filter(|k| self.cold.debug_force_demote(k)).count()
    }

    /// Each command twice on both stores, the cold one chilled first.
    fn check(&mut self, cmds: &[&str]) {
        for c in cmds {
            self.chill();
            let w = words(c);
            for pass in 0..2 {
                let ((h, he), (k, ke)) = (run(&mut self.hot, &w), run(&mut self.cold, &w));
                assert_eq!(
                    normal_effect(c, ke),
                    normal_effect(c, he),
                    "{c} (pass {pass}): what it did"
                );
                assert_eq!(
                    normal(c, &k),
                    normal(c, &h),
                    "{c} (pass {pass}): cold {:?} hot {:?}",
                    String::from_utf8_lossy(&k),
                    String::from_utf8_lossy(&h)
                );
            }
        }
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn many(verb: &str, key: &str, n: usize, item: impl Fn(usize) -> String) -> Vec<String> {
    (0..n)
        .collect::<Vec<_>>()
        .chunks(500)
        .map(|c| {
            let items: Vec<String> = c.iter().map(|&i| item(i)).collect();
            format!("{verb} {key} {}", items.join(" "))
        })
        .collect()
}

const LIST_CMDS: &[&str] = &[
    "TYPE l",
    "LLEN l",
    "LINDEX l 0",
    "LINDEX l -1",
    "LINDEX l 5",
    "LRANGE l 0 -1",
    "LRANGE l 2 7",
    "LPOS l elem-3",
    "LPOS l elem-3 RANK -1 COUNT 0",
    "GET l",
    "SADD l x",
    "LPUSH l front-1 front-2",
    "RPUSH l back-1",
    "LPUSHX l px",
    "RPUSHX l rx",
    "LSET l 1 changed",
    "LINSERT l BEFORE elem-4 inserted",
    "LINSERT l AFTER missing x",
    "LREM l 0 elem-6",
    "LPOP l",
    "RPOP l 2",
    "LMOVE l l2 LEFT RIGHT",
    "RPOPLPUSH l l2",
    "LMPOP 2 nothing l RIGHT COUNT 2",
    "LMOVE l2 l RIGHT LEFT",
    "LRANGE l2 0 -1",
    "LTRIM l 1 -2",
    "LRANGE l 0 -1",
    "SORT l ALPHA LIMIT 0 5",
    "LLEN l",
];

#[test]
fn a_cold_list_answers_as_a_hot_one() {
    for (name, n) in [("list", 40), ("list-long", 3000)] {
        let mut load = many("RPUSH", "l", n, |i| format!("elem-{}", i % 37));
        load.extend(many("RPUSH", "l2", 30, |i| format!("other-{i}")));
        let mut p = Pair::new(name, &load, &["l", "l2"]);
        p.check(LIST_CMDS);
    }
}

const SET_CMDS: &[&str] = &[
    "TYPE s",
    "SCARD s",
    "SISMEMBER s m-3",
    "SISMEMBER s nope",
    "SMISMEMBER s m-1 nope m-2",
    "SMEMBERS s",
    "SSCAN s 0 COUNT 100000",
    "SRANDMEMBER s 100000",
    "SINTERCARD 2 s s2",
    "SINTERCARD 2 s s2 LIMIT 3",
    "SUNIONCARD 2 s s2",
    "SDIFFCARD 2 s s2",
    "LPUSH s x",
    "SADD s new-1 m-1",
    "SREM s m-2 nope",
    "SMOVE s s2 m-4",
    "SMOVE s2 s shared-1",
    "SORT s ALPHA LIMIT 0 10",
    "SCARD s",
    "SCARD s2",
    "SPOP s2 100000",
    "EXISTS s2",
];

#[test]
fn a_cold_set_answers_as_a_hot_one() {
    for (name, n) in [("set", 40), ("set-large", 3000)] {
        let mut load = many("SADD", "s", n, |i| format!("m-{i}"));
        load.extend(many("SADD", "s2", 30, |i| {
            if i % 2 == 0 { format!("m-{i}") } else { format!("shared-{i}") }
        }));
        let mut p = Pair::new(name, &load, &["s", "s2"]);
        p.check(SET_CMDS);
    }
}

const ZSET_CMDS: &[&str] = &[
    "TYPE z",
    "ZCARD z",
    "ZSCORE z m-3",
    "ZMSCORE z m-1 nope m-2",
    "ZRANK z m-5",
    "ZREVRANK z m-5 WITHSCORE",
    "ZRANGE z 0 -1 WITHSCORES",
    "ZRANGE z 3 8 REV",
    "ZRANGE z 1 5 BYSCORE LIMIT 1 3",
    "ZRANGE zl [m-1 (m-3 BYLEX",
    "ZLEXCOUNT zl [m-2 +",
    "ZRANGEBYSCORE z -inf 4 WITHSCORES",
    "ZREVRANGEBYSCORE z +inf 2",
    "ZCOUNT z 1 3",
    "ZLEXCOUNT z - +",
    "ZSCAN z 0 COUNT 100000",
    "ZRANDMEMBER z 100000",
    "ZINTER 2 z z2 WITHSCORES",
    "ZUNION 2 z z2 WITHSCORES",
    "ZDIFF 2 z z2",
    "SADD z x",
    "ZADD z 2.5 new-1 NX",
    "ZADD z XX GT CH 100 m-1",
    "ZADD z INCR 1.5 m-2",
    "ZINCRBY z 3 m-3",
    "ZREM z m-4 nope",
    "ZREMRANGEBYRANK z 0 1",
    "ZREMRANGEBYSCORE z 50 60",
    "ZREMRANGEBYLEX zl [m-60 [m-62",
    "ZPOPMIN z 2",
    "ZPOPMAX z",
    "ZMPOP 2 nothing z MIN COUNT 2",
    "ZRANGESTORE zd z 0 4",
    "ZRANGE zu 0 -1 WITHSCORES",
    "ZRANGE z 0 -1 WITHSCORES",
];

#[test]
fn a_cold_zset_answers_as_a_hot_one() {
    for (name, n) in [("zset", 40), ("zset-large", 1500)] {
        let mut load = many("ZADD", "z", n, |i| format!("{} m-{i}", (i % 97) as f64 / 4.0));
        load.extend(many("ZADD", "z2", 30, |i| format!("{i} m-{}", i * 2)));
        // a lex range is defined over equal scores only
        load.extend(many("ZADD", "zl", 200, |i| format!("0 m-{i}")));
        let mut p = Pair::new(name, &load, &["z", "z2", "zd", "zu", "zl"]);
        p.check(ZSET_CMDS);
    }
}

const ARRAY_CMDS: &[&str] = &[
    "TYPE a",
    "ARLEN a",
    "ARCOUNT a",
    "ARNEXT a",
    "ARGET a 3",
    "ARGET a 70000",
    "ARMGET a 0 1 2 999",
    "ARGETRANGE a 0 20",
    "ARSCAN a 0 100000 LIMIT 50",
    "ARLASTITEMS a 3 REV",
    "AROP a 0 100000 SUM",
    "AROP a 0 100000 MAX",
    "AROP a 0 100000 MATCH 7",
    "ARGREP a - + MATCH 1 LIMIT 5 WITHVALUES",
    "ARGREP a - + RE ^[0-9]+\\.5$",
    "ARINFO a",
    "GET a",
    "ARSET a 5 x y z",
    "ARMSET a 70001 p 9 q",
    "ARDEL a 1 2 999",
    "ARDELRANGE a 10 20",
    "ARINSERT a w1 w2",
    "ARSEEK a 3",
    "ARRING a 4 r1 r2",
    "ARGETRANGE a 0 30",
    "ARINFO a",
];

#[test]
fn a_cold_array_answers_as_a_hot_one() {
    let mut load = vec!["ARSET a 0 7 7.5 -3 1.0 text a-long-string-past-the-slot".to_owned()];
    load.extend(many("ARMSET", "a", 400, |i| format!("{} {}", i * 173, i % 11)));
    let mut p = Pair::new("array", &load, &["a"]);
    p.check(ARRAY_CMDS);
}

#[cfg(feature = "streams-geo")]
const STREAM_CMDS: &[&str] = &[
    "TYPE x",
    "XLEN x",
    "XRANGE x - +",
    "XREVRANGE x + - COUNT 3",
    "XREAD COUNT 2 STREAMS x 0",
    "XINFO STREAM x",
    "XINFO GROUPS x",
    "XPENDING x g1",
    "GET x",
    "XADD x 900-1 f v",
    "XDEL x 3-0 nope-0",
    "XGROUP CREATECONSUMER x g2 carol",
    "XREADGROUP GROUP g2 carol COUNT 2 STREAMS x >",
    "XACK x g1 1-0",
    "XCLAIM x g1 bob 0 4-0 JUSTID",
    "XGROUP DELCONSUMER x g2 carol",
    "XGROUP SETID x g2 5-0",
    "XTRIM x MAXLEN 6",
    "XSETID x 1000-0",
    "XRANGE x - +",
    "XGROUP DESTROY x g2",
    "XINFO GROUPS x",
];

#[cfg(feature = "streams-geo")]
#[test]
fn a_cold_stream_answers_as_a_hot_one() {
    let mut load: Vec<String> = (1..=12).map(|i| format!("XADD x {i}-0 f v{i} g w{i}")).collect();
    load.push("XGROUP CREATE x g1 0".to_owned());
    load.push("XGROUP CREATE x g2 $".to_owned());
    load.push("XREADGROUP GROUP g1 alice COUNT 5 STREAMS x >".to_owned());
    let mut p = Pair::new("stream", &load, &["x"]);
    p.check(STREAM_CMDS);
}
