use super::*;

fn state(threads: usize, cluster: bool) -> Arc<RuntimeState> {
    let mut cfg = kevy_config::Config::default();
    cfg.server.threads = threads;
    cfg.cluster.enabled = cluster;
    Arc::new(RuntimeState::new(Arc::new(cfg), "", threads).unwrap())
}

#[test]
fn an_inner_call_on_another_shards_key_is_refused_under_either_routing() {
    for (cluster, routing) in
        [(false, kevy_persist::Routing::KevyHash), (true, kevy_persist::Routing::Slots)]
    {
        let st = state(4, cluster);
        let home = kevy_rt::shard_of_key(b"k1", 4, routing);
        let argv: [&[u8]; 2] = [b"GET", b"k1"];
        assert_eq!(cross_shard_violation(&st, home, &argv), None, "cluster={cluster}");
        let err = String::from_utf8(cross_shard_violation(&st, (home + 1) % 4, &argv).unwrap());
        assert!(err.unwrap().starts_with("-CROSSSLOT "), "cluster={cluster}");
    }
}

#[test]
fn a_single_shard_server_never_refuses_an_inner_call() {
    let st = state(1, false);
    let argv: [&[u8]; 2] = [b"GET", b"anything"];
    assert_eq!(cross_shard_violation(&st, 0, &argv), None);
}

#[test]
fn every_key_counts_and_a_keyless_argument_does_not() {
    let st = state(4, false);
    let r = kevy_persist::Routing::KevyHash;
    let home = kevy_rt::shard_of_key(b"k1", 4, r);
    let other = (0..64)
        .map(|i| format!("o{i}"))
        .find(|k| kevy_rt::shard_of_key(k.as_bytes(), 4, r) != home)
        .unwrap();
    let mset: [&[u8]; 5] = [b"MSET", b"k1", b"v", other.as_bytes(), b"v"];
    assert!(cross_shard_violation(&st, home, &mset).is_some(), "the second key is elsewhere");
    let echo: [&[u8]; 2] = [b"ECHO", other.as_bytes()];
    assert_eq!(cross_shard_violation(&st, home, &echo), None, "ECHO names no key");
    let xread: [&[u8]; 6] = [b"XREAD", b"BLOCK", b"0", b"STREAMS", b"k1", b"$"];
    assert_eq!(cross_shard_violation(&st, home, &xread), None, "BLOCK is not a key");
}
