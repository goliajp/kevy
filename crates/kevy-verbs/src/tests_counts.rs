//! Counts and numbers at their edges: random picks past a key's size or
//! the repeat bound, and scores in every form a reply prints.

use super::tests::run;
use kevy_store::Store;

#[test]
fn a_draw_with_repeats_past_the_bound_is_refused_unless_the_key_is_empty() {
    let mut s = Store::new();
    run(&mut s, "SADD s a");
    run(&mut s, "HSET h f v");
    run(&mut s, "ZADD z 1 m");
    let refused = b"-ERR count is out of range, at most 1048576 picks with repeats\r\n";
    for cmd in [
        "SRANDMEMBER s -1048577",
        "HRANDFIELD h -1048577",
        "HRANDFIELD h -9223372036854775807 WITHVALUES",
        "ZRANDMEMBER z -9223372036854775807",
    ] {
        assert_eq!(run(&mut s, cmd).1, refused, "{cmd}");
    }
    for cmd in
        ["SRANDMEMBER none -1048577", "HRANDFIELD none -1048577", "ZRANDMEMBER none -1048577"]
    {
        assert_eq!(run(&mut s, cmd).1, b"*0\r\n", "{cmd}");
    }
    let at_bound = run(&mut s, "SRANDMEMBER s -1048576").1;
    assert!(at_bound.starts_with(b"*1048576\r\n$1\r\na\r\n"), "the bound itself is served");
}

#[test]
fn a_count_far_past_the_size_returns_every_member() {
    let mut s = Store::new();
    run(&mut s, "SADD s a b c");
    run(&mut s, "HSET h f v g w");
    run(&mut s, "ZADD z 1 m 2 n");
    let max = i64::MAX;
    for (cmd, len) in [
        (format!("SRANDMEMBER s {max}"), 3),
        (format!("HRANDFIELD h {max}"), 2),
        (format!("ZRANDMEMBER z {max}"), 2),
        (format!("SPOP s {max}"), 3),
    ] {
        assert!(run(&mut s, &cmd).1.starts_with(format!("*{len}\r\n").as_bytes()), "{cmd}");
    }
    assert_eq!(run(&mut s, "EXISTS s").1, b":0\r\n", "SPOP took every member");
    assert_eq!(run(&mut s, &format!("SPOP none {max}")).1, b"*0\r\n");
}

#[test]
fn every_score_a_reply_prints_reads_back_through_zadd() {
    let mut s = Store::new();
    for v in [
        1e-20,
        -2.5e-7,
        1.5e300,
        5e-324,
        f64::MIN_POSITIVE,
        0.1,
        4611686018427388928.0,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ] {
        let text = String::from_utf8(crate::reply::fmt_score(v)).unwrap();
        assert_eq!(run(&mut s, &format!("ZADD z {text} m")).1.first(), Some(&b':'), "ZADD {text}");
        assert_eq!(s.zscore(b"z", b"m").unwrap().map(f64::to_bits), Some(v.to_bits()), "{text}");
    }
}
