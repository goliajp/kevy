//! A script is recorded by what its writes did, as Redis records one: an
//! AOF replay applies the effects instead of running the script again,
//! whose `TIME` and random picks would come out differently.

use std::net::TcpStream;

use crate::spop_propagation::{Resp, cmd, members, with_runtime};
use kevy_testnet::free_port;

fn bulk(r: Resp) -> Vec<u8> {
    match r {
        Resp::Bulk(Some(b)) => b,
        other => panic!("expected a bulk reply, got {other:?}"),
    }
}

#[test]
fn a_scripts_writes_replay_from_their_effects() {
    let dir = kevy_tmpdir::TmpDir::new("script-effects");
    let port = free_port();
    let stamp =
        b"return redis.call('SET', KEYS[1], redis.call('TIME')[1] .. ':' .. redis.call('TIME')[2])";
    let (mut clock, mut left) = (Vec::new(), Vec::new());
    with_runtime(port, dir.path(), |p| {
        let mut s = TcpStream::connect(("127.0.0.1", p)).unwrap();
        assert_eq!(cmd(&mut s, &[b"EVAL", stamp, b"1", b"clock"]), Resp::Simple(b"+OK".to_vec()));
        clock = bulk(cmd(&mut s, &[b"GET", b"clock"]));
        let members_in: Vec<Vec<u8>> = (0..30).map(|i| format!("m{i}").into_bytes()).collect();
        let mut sadd: Vec<&[u8]> = vec![b"SADD", b"set"];
        sadd.extend(members_in.iter().map(Vec::as_slice));
        cmd(&mut s, &sadd);
        let pops = b"redis.call('SPOP', KEYS[1]) redis.call('SPOP', KEYS[1]) return redis.call('SCARD', KEYS[1])";
        assert_eq!(cmd(&mut s, &[b"EVAL", pops, b"1", b"set"]), Resp::Int(28));
        left = members(cmd(&mut s, &[b"SMEMBERS", b"set"]));
        // a script that fails after a write keeps the write, as in Redis
        let failing = b"redis.call('SET', KEYS[1], 'kept') error('stop')";
        assert!(
            matches!(cmd(&mut s, &[b"EVAL", failing, b"1", b"after"]), Resp::Simple(e) if e.starts_with(b"-ERR"))
        );
        // a script that only reads is not recorded at all
        cmd(&mut s, &[b"EVAL", b"return redis.call('GET', KEYS[1])", b"1", b"clock"]);
    });
    let aof = std::fs::read(dir.path().join("aof-0.aof")).unwrap();
    assert!(!aof.windows(4).any(|w| w == b"EVAL"), "a script's text reached the AOF");
    // only the script with two writes is bracketed, and both sit inside
    let at = |needle: &[u8]| aof.windows(needle.len()).position(|w| w == needle);
    let count = |needle: &[u8]| aof.windows(needle.len()).filter(|w| *w == needle).count();
    assert_eq!((count(b"KEVYTXNBEGIN"), count(b"KEVYTXNCOMMIT")), (1, 1));
    let (begin, commit) = (at(b"KEVYTXNBEGIN").unwrap(), at(b"KEVYTXNCOMMIT").unwrap());
    let srem: Vec<usize> =
        aof.windows(4).enumerate().filter(|(_, w)| *w == b"SREM").map(|(i, _)| i).collect();
    assert_eq!(srem.len(), 2);
    assert!(srem.iter().all(|&i| begin < i && i < commit), "a script's writes outside its bracket");
    with_runtime(port, dir.path(), |p| {
        let mut s = TcpStream::connect(("127.0.0.1", p)).unwrap();
        assert_eq!(bulk(cmd(&mut s, &[b"GET", b"clock"])), clock, "the replay ran TIME again");
        assert_eq!(
            members(cmd(&mut s, &[b"SMEMBERS", b"set"])),
            left,
            "the replay drew other members"
        );
        assert_eq!(bulk(cmd(&mut s, &[b"GET", b"after"])), b"kept");
    });
}

/// A write a script makes fails the transactions watching its key, whether
/// or not the script was handed the key.
#[test]
fn a_scripts_writes_fail_the_watches_on_their_keys() {
    let dir = kevy_tmpdir::TmpDir::new("script-watch");
    with_runtime(free_port(), dir.path(), |p| {
        for (script, numkeys, keys) in [
            (&b"redis.call('SET', KEYS[1], 'x')"[..], &b"1"[..], &[&b"w"[..]][..]),
            (b"redis.call('SET', KEYS[2], 'x')", b"2", &[b"other", b"w"]),
            (b"redis.call('SET', 'w', 'x')", b"0", &[]),
        ] {
            let mut a = TcpStream::connect(("127.0.0.1", p)).unwrap();
            let mut b = TcpStream::connect(("127.0.0.1", p)).unwrap();
            cmd(&mut a, &[b"SET", b"w", b"0"]);
            cmd(&mut a, &[b"WATCH", b"w"]);
            cmd(&mut a, &[b"MULTI"]);
            cmd(&mut a, &[b"SET", b"w", b"from-tx"]);
            let mut eval: Vec<&[u8]> = vec![b"EVAL", script, numkeys];
            eval.extend_from_slice(keys);
            cmd(&mut b, &eval);
            assert_eq!(
                cmd(&mut a, &[b"EXEC"]),
                Resp::Array(vec![]),
                "{}",
                String::from_utf8_lossy(script)
            );
        }
    });
}

/// `redis.set_repl` picks where a script's next writes are recorded: one
/// sent to the replicas only, or nowhere, is gone from the AOF.
#[test]
fn set_repl_picks_where_a_scripts_writes_go() {
    let dir = kevy_tmpdir::TmpDir::new("script-set-repl");
    let port = free_port();
    let script = b"redis.set_repl(redis.REPL_NONE) redis.call('SET', 'none', '1') \
        redis.set_repl(redis.REPL_REPLICA) redis.call('SET', 'replica', '1') \
        redis.set_repl(redis.REPL_AOF) redis.call('SET', 'aof', '1') \
        redis.set_repl(redis.REPL_ALL) redis.call('SET', 'all', '1') return 1";
    with_runtime(port, dir.path(), |p| {
        let mut s = TcpStream::connect(("127.0.0.1", p)).unwrap();
        assert_eq!(cmd(&mut s, &[b"EVAL", script, b"0"]), Resp::Int(1));
    });
    with_runtime(port, dir.path(), |p| {
        let mut s = TcpStream::connect(("127.0.0.1", p)).unwrap();
        for (key, kept) in
            [(&b"none"[..], false), (b"replica", false), (b"aof", true), (b"all", true)]
        {
            let got = cmd(&mut s, &[b"EXISTS", key]);
            assert_eq!(got, Resp::Int(i64::from(kept)), "{}", String::from_utf8_lossy(key));
        }
    });
}
