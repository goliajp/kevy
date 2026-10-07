//! End-to-end integration tests: TOML source → `Config` value → schema
//! field check. Covers the full lex + parse + apply path together to
//! catch any per-module assumption that drifts.

use kevy_config::{
    AppendFsync, CliOverrides, Config, ConfigError, EvictionPolicy, LogLevel, LogOutput,
    ReplicationRole,
};
use std::path::PathBuf;

#[test]
fn full_schema_round_trip() {
    let src = r#"
# kevy.toml — every field exercised
[server]
bind     = "0.0.0.0"
port     = 7000
threads  = 4
data_dir = "/var/lib/kevy"

[persistence]
aof                          = true
appendfsync                  = "always"
auto_aof_rewrite_percentage  = 200
auto_aof_rewrite_min_size    = "128mb"

[memory]
maxmemory        = "2gb"
maxmemory_policy = "allkeys-lru"

[expiry]
hz     = 20
sample = 30

[log]
level  = "debug"
output = "stdout"
"#;
    let cfg = Config::from_toml_str(src, None).unwrap();
    assert_eq!(cfg.server.bind, [0, 0, 0, 0]);
    assert_eq!(cfg.server.port, 7000);
    assert_eq!(cfg.server.threads, 4);
    assert_eq!(cfg.server.data_dir, PathBuf::from("/var/lib/kevy"));
    assert!(cfg.persistence.aof);
    assert_eq!(cfg.persistence.appendfsync, AppendFsync::Always);
    assert_eq!(cfg.persistence.auto_aof_rewrite_percentage, 200);
    assert_eq!(cfg.persistence.auto_aof_rewrite_min_size, 128 * 1024 * 1024);
    assert_eq!(cfg.memory.maxmemory, 2 * 1024 * 1024 * 1024);
    assert_eq!(cfg.memory.maxmemory_policy, EvictionPolicy::AllKeysLru);
    assert_eq!(cfg.expiry.hz, 20);
    assert_eq!(cfg.expiry.sample, 30);
    assert_eq!(cfg.log.level, LogLevel::Debug);
    assert_eq!(cfg.log.output, LogOutput::Stdout);
}

#[test]
fn precedence_chain_cli_beats_env_beats_file_beats_default() {
    // Start with the file load (server.port = 7000).
    let mut cfg = Config::from_toml_str("[server]\nport = 7000\n", None).unwrap();
    assert_eq!(cfg.server.port, 7000); // file > default (6004)

    // Env overlay (KEVY_PORT = 7001) > file.
    cfg.merge_env([("KEVY_PORT", "7001")]).unwrap();
    assert_eq!(cfg.server.port, 7001);

    // CLI overlay (port = 7002) > env.
    let mut cli = CliOverrides::default();
    cli.port = Some(7002);
    cfg.merge_cli(cli).unwrap();
    assert_eq!(cfg.server.port, 7002);
}

#[test]
fn cluster_announce_keys_parse_and_reject_a_non_ipv4() {
    let cfg = Config::from_toml_str(
        "[cluster]\nenabled = true\nannounce_ip = \"203.0.113.7\"\nannounce_port_base = 17001\n",
        None,
    )
    .unwrap();
    assert_eq!(cfg.cluster.announce_ip, Some([203, 0, 113, 7]));
    assert_eq!(cfg.cluster.announce_port_base, 17001);
    let re = Config::from_toml_str(&cfg.to_toml_string(), None).unwrap();
    assert_eq!(re.cluster, cfg.cluster);
    assert!(Config::from_toml_str("[cluster]\nannounce_ip = \"db.example\"\n", None).is_err());
    assert!(Config::from_toml_str("[cluster]\nannounce_ip = 5\n", None).is_err());
    assert!(Config::from_toml_str("[cluster]\nannounce_port_base = \"x\"\n", None).is_err());
    assert_eq!(Config::default().cluster.announce_ip, None);
}

#[test]
fn empty_toml_yields_defaults() {
    let cfg = Config::from_toml_str("", None).unwrap();
    assert_eq!(cfg, Config::default());
}

#[test]
fn only_comments_yields_defaults() {
    let cfg = Config::from_toml_str("# just a comment\n# another\n", None).unwrap();
    assert_eq!(cfg, Config::default());
}

#[test]
fn unknown_section_errors_with_line() {
    let err = Config::from_toml_str("[bogus]\nx = 1\n", None).unwrap_err();
    match err {
        ConfigError::Schema { line, field, .. } => {
            assert_eq!(line, 2); // assignment line
            assert!(field.contains("bogus"), "field was {field:?}");
        }
        other => panic!("expected Schema, got {other:?}"),
    }
}

#[test]
fn unknown_key_errors_with_line() {
    let err = Config::from_toml_str("[server]\nbogus_setting = 1\n", None).unwrap_err();
    assert!(matches!(err, ConfigError::Schema { .. }));
}

#[test]
fn invalid_enum_value_errors() {
    let err = Config::from_toml_str("[memory]\nmaxmemory_policy = \"random-everywhere\"\n", None)
        .unwrap_err();
    match err {
        ConfigError::Schema { field, msg, .. } => {
            assert!(field.contains("maxmemory_policy"));
            assert!(msg.contains("must be one of"));
        }
        other => panic!("expected Schema, got {other:?}"),
    }
}

#[test]
fn size_literal_or_bare_int_both_accepted() {
    let cfg = Config::from_toml_str("[memory]\nmaxmemory = 1024\n", None).unwrap();
    assert_eq!(cfg.memory.maxmemory, 1024);
    let cfg2 = Config::from_toml_str("[memory]\nmaxmemory = \"1kb\"\n", None).unwrap();
    assert_eq!(cfg2.memory.maxmemory, 1024);
}

#[test]
fn log_output_file_path_round_trips() {
    let cfg = Config::from_toml_str("[log]\noutput = \"/var/log/kevy.log\"\n", None).unwrap();
    assert_eq!(cfg.log.output, LogOutput::File(PathBuf::from("/var/log/kevy.log")));
}

#[test]
fn cli_no_aof_overrides_file_aof_true() {
    let mut cfg = Config::from_toml_str("[persistence]\naof = true\n", None).unwrap();
    let mut cli = CliOverrides::default();
    cli.aof = Some(false);
    cfg.merge_cli(cli).unwrap();
    assert!(!cfg.persistence.aof);
}

#[test]
fn source_path_recorded_when_provided() {
    let p = std::path::Path::new("/tmp/fake-kevy.toml");
    let cfg = Config::from_toml_str("", Some(p)).unwrap();
    assert_eq!(cfg.source_path.as_deref(), Some(p));
}

#[test]
fn replication_section_parses_primary_role() {
    let src = r#"
[replication]
role                    = "primary"
listen_port_base        = 16004
replication_buffer_size = "128mb"
reconnect_window_ms     = 30000
"#;
    let cfg = Config::from_toml_str(src, None).unwrap();
    assert_eq!(cfg.replication.role, ReplicationRole::Primary);
    assert!(cfg.replication.upstream.is_none());
    assert_eq!(cfg.replication.listen_port_base, 16004);
    assert_eq!(cfg.replication.replication_buffer_size, 128 * 1024 * 1024);
    assert_eq!(cfg.replication.reconnect_window_ms, 30_000);
}

#[test]
fn replication_section_parses_replica_role() {
    let src = "[replication]\nrole = \"replica\"\nupstream = \"10.0.0.1:6004\"\n";
    let cfg = Config::from_toml_str(src, None).unwrap();
    assert_eq!(cfg.replication.role, ReplicationRole::Replica);
    assert_eq!(cfg.replication.upstream.as_deref(), Some("10.0.0.1:6004"));
}

#[test]
fn replication_role_defaults_to_standalone() {
    let cfg = Config::default();
    assert_eq!(cfg.replication.role, ReplicationRole::Standalone);
    assert!(cfg.replication.upstream.is_none());
    assert_eq!(cfg.replication.listen_port_base, 0);
}

#[test]
fn replication_unknown_role_errors() {
    let err = Config::from_toml_str("[replication]\nrole = \"witness\"\n", None).unwrap_err();
    match err {
        ConfigError::Schema { field, msg, .. } => {
            assert!(field.contains("role"));
            assert!(msg.contains("standalone"));
        }
        other => panic!("expected Schema, got {other:?}"),
    }
}

#[test]
fn secure_links_config_round_trips_and_refuses_malformed_keys() {
    let (a, b) = ("ab".repeat(32), "cd".repeat(32));
    let src = format!(
        "[secure]\nprivate_key_file = \"/etc/kevy/node.key\"\nlisten_port = 6404\nclient_keys = [\"{b}\"]\ncluster_port_base = 6410\nannounce_cluster_port_base = 7410\n\
         [cluster]\nsecure = true\npeer_keys = [\"n2={a}\", \"n3={b}\"]\n\
         [replication]\nsecure = true\nupstream_key = \"{a}\"\nreplica_keys = [\"{b}\"]\n"
    );
    let cfg = Config::from_toml_str(&src, None).unwrap();
    assert!(cfg.cluster.secure && cfg.replication.secure);
    assert_eq!(cfg.cluster.peer_keys, vec![("n2".into(), [0xab; 32]), ("n3".into(), [0xcd; 32])]);
    assert_eq!(cfg.replication.upstream_key, Some([0xab; 32]));
    assert_eq!(cfg.replication.replica_keys, vec![[0xcd; 32]]);
    assert_eq!((cfg.secure.listen_port, cfg.secure.client_keys.clone()), (6404, vec![[0xcd; 32]]));
    assert_eq!((cfg.secure.cluster_port_base, cfg.secure.announce_cluster_port_base), (6410, 7410));
    let again = Config::from_toml_str(&cfg.to_toml_string(), None).unwrap();
    assert_eq!(
        (again.cluster, again.replication, again.secure),
        (cfg.cluster, cfg.replication, cfg.secure)
    );

    for bad in [
        "[cluster]\npeer_keys = [\"n2=abc\"]\n".to_string(),
        format!("[cluster]\npeer_keys = [\"{a}\"]\n"),
        "[replication]\nupstream_key = \"zz\"\n".to_string(),
        "[secure]\nkey_file = \"x\"\n".to_string(),
    ] {
        assert!(Config::from_toml_str(&bad, None).is_err(), "accepted: {bad}");
    }
    let off = Config::default();
    assert!(
        !off.cluster.secure && !off.replication.secure && off.secure.private_key_file.is_none()
    );
}

#[test]
fn non_ascii_string_values_survive_parsing() {
    let src = "[secure]\nprivate_key_file = \"/srv/データ/鍵\\t.key\"\n";
    let cfg = Config::from_toml_str(src, None).unwrap();
    assert_eq!(cfg.secure.private_key_file, Some(PathBuf::from("/srv/データ/鍵\t.key")));
}

#[test]
fn secure_keys_of_the_wrong_shape_are_schema_errors() {
    let good = "ab".repeat(32);
    for (src, names) in [
        ("[secure]\nprivate_key_file = 5\n".to_string(), "private_key_file"),
        ("[cluster]\nsecure = \"yes\"\n".to_string(), "secure"),
        ("[cluster]\npeer_keys = 5\n".to_string(), "peer_keys"),
        ("[replication]\nsecure = 1\n".to_string(), "secure"),
        ("[replication]\nupstream_key = 5\n".to_string(), "upstream_key"),
        (format!("[replication]\nreplica_keys = [\"{good}\", \"zz\"]\n"), "replica_keys"),
        ("[replication]\nreplica_keys = \"x\"\n".to_string(), "replica_keys"),
        ("[secure]\nlisten_port = \"x\"\n".to_string(), "listen_port"),
        ("[secure]\nclient_keys = [\"ab\"]\n".to_string(), "client_keys"),
        ("[secure]\ncluster_port_base = \"x\"\n".to_string(), "cluster_port_base"),
        ("[secure]\nannounce_cluster_port_base = -1\n".to_string(), "announce_cluster_port_base"),
    ] {
        let err = Config::from_toml_str(&src, None).unwrap_err();
        assert!(matches!(err, ConfigError::Schema { .. }), "{src}: {err:?}");
        assert!(err.to_string().contains(names), "{src}: {err}");
    }
    let ok = format!("[replication]\nreplica_keys = [\"{good}\"]\n");
    assert_eq!(
        Config::from_toml_str(&ok, None).unwrap().replication.replica_keys,
        vec![[0xab; 32]]
    );
}

#[test]
fn a_written_config_reads_back_with_control_characters_in_its_strings() {
    let mut cfg = Config::default();
    let dir = "/data/a\"b\\c\nd\re\u{1}f\u{7f}g\th\u{8}i\u{c}j日本";
    cfg.server.data_dir = PathBuf::from(dir);
    let text = cfg.to_toml_string();
    // TOML allows no raw control character but tab, which other readers enforce
    let raw = text.lines().flat_map(str::chars).find(|c| c.is_ascii_control() && *c != '\t');
    assert_eq!(raw, None, "{text}");
    let back = Config::from_toml_str(&text, None).unwrap();
    assert_eq!(back.server.data_dir, PathBuf::from(dir), "{text}");
}

#[test]
fn toml_string_escapes_read_as_toml_defines_them() {
    let src = "[server]\ndata_dir = \"\\b\\f\\u00e9\\U0001F600\\u0041\"\n";
    let cfg = Config::from_toml_str(src, None).unwrap();
    assert_eq!(cfg.server.data_dir, PathBuf::from("\u{8}\u{c}é😀A"));
    for bad in ["\\u00e", "\\u00zz", "\\UFFFFFFFF", "\\ud800"] {
        let src = format!("[server]\ndata_dir = \"{bad}\"\n");
        assert!(Config::from_toml_str(&src, None).is_err(), "{bad}");
    }
}
