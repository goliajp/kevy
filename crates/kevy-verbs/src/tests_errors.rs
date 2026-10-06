//! Refusals in Redis 8.10.2's words, each measured against it.

use super::tests::run;
use kevy_store::Store;

#[test]
fn zadd_refuses_in_redis_order_and_words() {
    let mut s = Store::new();
    for (cmd, want) in [
        ("ZADD z NX XX 1 m", "-ERR XX and NX options at the same time are not compatible\r\n"),
        ("ZADD z 1 m 2", "-ERR syntax error\r\n"),
        ("ZADD z NX 1", "-ERR syntax error\r\n"),
        ("ZADD z NX XX", "-ERR syntax error\r\n"),
        ("ZADD z NX", "-ERR wrong number of arguments for 'zadd' command\r\n"),
        (
            "ZADD z NX GT 1 m",
            "-ERR GT, LT, and/or NX options at the same time are not compatible\r\n",
        ),
    ] {
        assert_eq!(run(&mut s, cmd).1, want.as_bytes(), "{cmd}");
    }
    assert_eq!(run(&mut s, "EXISTS z").1, b":0\r\n");
}

#[test]
fn a_nan_weight_is_not_a_float() {
    let argv = |w: &str| {
        let parts = ["ZUNIONSTORE", "d", "1", "z", "WEIGHTS", w];
        kevy_resp::Argv::from(parts.iter().map(|p| p.as_bytes().to_vec()).collect::<Vec<_>>())
    };
    let refused = crate::multikey::parse_zstore(&argv("nan")).map(|_| ());
    assert_eq!(refused.unwrap_err().as_wire(), "ERR weight value is not a float");
    let inf = crate::multikey::parse_zstore(&argv("inf")).expect("inf is a weight");
    assert_eq!(inf.weights, Some(vec![f64::INFINITY]));
}

#[cfg(feature = "streams-geo")]
#[test]
fn geo_refuses_in_redis_words() {
    let mut s = Store::new();
    run(&mut s, "GEOADD g 13.36 38.11 a 13.37 38.12 b");
    assert_eq!(run(&mut s, "GEOADD g NX XX 13.36 38.11 m").1, b"-ERR syntax error\r\n");
    assert_eq!(run(&mut s, "GEODIST g a b km extra").1, b"-ERR syntax error\r\n");
    assert_eq!(
        run(&mut s, "GEODIST g a").1,
        b"-ERR wrong number of arguments for 'geodist' command\r\n"
    );
}
