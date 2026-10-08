use crate::KevyCommands;
use kevy_resp::Argv;
use kevy_store::{EvictionPolicy, Store};

fn run(k: &KevyCommands, store: &mut Store, parts: &[&[u8]]) -> String {
    let argv = Argv::from(parts.iter().map(|p| p.to_vec()).collect::<Vec<_>>());
    String::from_utf8(k.dispatch(store, &argv)).unwrap()
}

#[test]
fn a_read_only_replica_runs_scripts_and_refuses_their_writes() {
    let k = KevyCommands::new();
    let mut store = Store::new();
    run(&k, &mut store, &[b"SET", b"k", b"v"]);
    k.state().replication.force_replica_flag();
    k.state().replication.set_read_only(true);
    {
        use kevy_rt::Commands;
        let eval = Argv::from(vec![b"EVAL".to_vec(), b"return 1".to_vec(), b"0".to_vec()]);
        assert_eq!(k.write_denied_for(&eval), None, "a script weighs the gate itself");
    }
    let read = run(&k, &mut store, &[b"EVAL", b"return redis.call('GET', 'k')", b"0"]);
    assert_eq!(read, "$1\r\nv\r\n");
    let write = run(&k, &mut store, &[b"EVAL", b"\nreturn redis.call('SET', 'k', 'w')", b"0"]);
    assert!(
        write.starts_with("-READONLY You can't write against a read only replica. script: "),
        "{write}"
    );
    assert!(write.ends_with(", on @user_script:2.\r\n"), "{write}");
    let declared = run(&k, &mut store, &[b"EVAL", b"#!lua\nreturn 1", b"0"]);
    assert_eq!(declared, "-READONLY You can't write against a read only replica.\r\n");
    let no_writes = run(
        &k,
        &mut store,
        &[b"EVAL", b"#!lua flags=no-writes\nreturn redis.call('GET', 'k')", b"0"],
    );
    assert_eq!(no_writes, "$1\r\nv\r\n");
    assert_eq!(run(&k, &mut store, &[b"GET", b"k"]), "$1\r\nv\r\n", "nothing was written");
}

#[test]
fn past_maxmemory_only_allow_oom_scripts_write() {
    let k = KevyCommands::new();
    let mut store = Store::new();
    run(&k, &mut store, &[b"SET", b"filler", b"some bytes to hold"]);
    store.set_max_memory(1, EvictionPolicy::NoEviction);
    let oom = "-OOM command not allowed when used memory > 'maxmemory'.";
    let plain = run(&k, &mut store, &[b"EVAL", b"return redis.call('SET', 'a', 'b')", b"0"]);
    assert!(plain.starts_with(&format!("{oom} script: ")), "{plain}");
    assert_eq!(
        run(&k, &mut store, &[b"EVAL", b"return redis.call('GET', 'filler')", b"0"]),
        "$18\r\nsome bytes to hold\r\n"
    );
    assert_eq!(run(&k, &mut store, &[b"EVAL", b"#!lua\nreturn 1", b"0"]), format!("{oom}\r\n"));
    assert_eq!(run(&k, &mut store, &[b"EVAL", b"#!lua flags=no-writes\nreturn 1", b"0"]), ":1\r\n");
    let allowed = run(
        &k,
        &mut store,
        &[b"EVAL", b"#!lua flags=allow-oom\nreturn redis.call('SET', 'a', 'b')", b"0"],
    );
    assert_eq!(allowed, "+OK\r\n");
    let after = run(&k, &mut store, &[b"EVAL", b"return redis.call('SET', 'c', 'd')", b"0"]);
    assert!(after.starts_with(oom), "allow-oom ends with its script: {after}");
}

#[test]
fn no_cluster_scripts_refuse_cluster_mode() {
    let mut cfg = kevy_config::Config::default();
    cfg.cluster.enabled = true;
    let k = KevyCommands::with_state(std::sync::Arc::new(
        crate::RuntimeState::new(std::sync::Arc::new(cfg), std::path::PathBuf::new(), 1).unwrap(),
    ));
    let mut store = Store::new();
    let r = run(&k, &mut store, &[b"EVAL", b"#!lua flags=no-cluster\nreturn 1", b"0"]);
    assert_eq!(r, "-ERR Can not run script on cluster, 'no-cluster' flag is set.\r\n");
    assert_eq!(run(&k, &mut store, &[b"EVAL", b"#!lua\nreturn 1", b"0"]), ":1\r\n");
}

#[test]
fn a_stale_replica_lets_scripts_run_only_stale_safe_commands() {
    let k = KevyCommands::new();
    let mut store = Store::new();
    run(&k, &mut store, &[b"SET", b"k", b"v"]);
    let repl = &k.state().replication;
    repl.force_replica_flag();
    repl.set_read_only(true);
    // a bound and no ping from the primary yet: the replica refuses reads
    repl.set_max_staleness_ms(1);
    let stale = "-STALE replica is stale; read the primary or raise replica_max_staleness_ms";
    let get = run(&k, &mut store, &[b"EVAL", b"return redis.call('GET', 'k')", b"0"]);
    assert!(get.starts_with(&format!("{stale} script: ")), "{get}");
    assert_eq!(
        run(&k, &mut store, &[b"EVAL", b"return redis.call('ECHO', 'e')", b"0"]),
        "$1\r\ne\r\n"
    );
    let declared = run(&k, &mut store, &[b"EVAL", b"#!lua flags=no-writes\nreturn 1", b"0"]);
    assert_eq!(declared, format!("{stale}\r\n"));
    let allowed = "#!lua flags=no-writes,allow-stale\nreturn redis.call('ECHO', 'e')";
    assert_eq!(run(&k, &mut store, &[b"EVAL", allowed.as_bytes(), b"0"]), "$1\r\ne\r\n");
}
