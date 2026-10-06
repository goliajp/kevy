//! Env-var and enum parsing for the config schema.

use super::*;

#[test]
fn ipv4_parser() {
    assert_eq!(parse_ipv4("127.0.0.1"), Some([127, 0, 0, 1]));
    assert_eq!(parse_ipv4("0.0.0.0"), Some([0, 0, 0, 0]));
    assert_eq!(parse_ipv4("192.168.1.255"), Some([192, 168, 1, 255]));
    assert_eq!(parse_ipv4("256.0.0.1"), None); // octet overflow
    assert_eq!(parse_ipv4("1.2.3"), None); // too few
    assert_eq!(parse_ipv4("1.2.3.4.5"), None); // too many
}

#[test]
fn a_boolean_env_var_takes_on_and_off_words_and_refuses_the_rest() {
    let mut cfg = Config::default();
    for (v, on) in [("1", true), ("ON", true), ("yes", true), ("0", false), ("False", false)] {
        cfg.apply_env_var("KEVY_PACKED_ROWS", v).unwrap();
        assert_eq!(cfg.server.packed_rows, on, "KEVY_PACKED_ROWS={v}");
        cfg.apply_env_var("KEVY_AOF", v).unwrap();
        assert_eq!(cfg.persistence.aof, on, "KEVY_AOF={v}");
    }
    for name in ["KEVY_PACKED_ROWS", "KEVY_AOF"] {
        assert!(cfg.apply_env_var(name, "of").is_err(), "{name}=of");
        assert!(cfg.apply_env_var(name, "").is_err(), "{name} empty");
    }
}

#[test]
fn enum_parsers_are_case_insensitive() {
    assert_eq!(parse_appendfsync("EVERYSEC"), Some(AppendFsync::EverySec));
    assert_eq!(parse_appendfsync("Always"), Some(AppendFsync::Always));
    assert_eq!(parse_appendfsync("garbage"), None);

    assert_eq!(parse_eviction("ALLKEYS-LRU"), Some(EvictionPolicy::AllKeysLru));
    assert_eq!(parse_eviction("Volatile-Ttl"), Some(EvictionPolicy::VolatileTtl));
    assert_eq!(parse_eviction("garbage"), None);

    assert_eq!(parse_log_level("INFO"), Some(LogLevel::Info));
    assert_eq!(parse_log_level("warning"), Some(LogLevel::Warn));
    assert_eq!(parse_log_level("garbage"), None);
}

#[test]
fn allow_dialects_refuses_a_dialect_that_does_not_exist() {
    let ok = Config::from_toml_str("[lua]\nallow_dialects = [\"5.1\", \"54\"]\n", None).unwrap();
    assert_eq!(ok.lua.allow_dialects, ["5.1", "54"]);
    for bad in ["[\"5.6\"]", "[\"5.1\", \"lua5.4\"]", "\"5.1,jit\""] {
        let e = Config::from_toml_str(&format!("[lua]\nallow_dialects = {bad}\n"), None);
        assert!(e.is_err(), "allow_dialects = {bad} was accepted");
    }
}
