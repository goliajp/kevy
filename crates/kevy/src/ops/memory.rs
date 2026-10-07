//! `MEMORY` subcommands: `USAGE <key>`, `STATS`, `DOCTOR`, `PURGE` and
//! `MALLOC-STATS`.
//!
//! Both surface the same accounting `kevy-store` maintains for `maxmemory`
//! enforcement, so a client can read the exact numbers eviction is gating
//! against. `STATS` is the trimmed Redis shape — only the fields valkey CLI
//! clients actually parse, since we don't carry RDB/COW/replication state.

use kevy_config::Config;
use kevy_resp::{
    ArgvView, encode_array_len, encode_bulk, encode_error, encode_integer, encode_null_bulk,
};
use kevy_store::{ENTRY_OVERHEAD, Store};

use super::{eviction_str, wrong_args};

pub(crate) fn cmd_memory<A: ArgvView + ?Sized>(
    cfg: &Config,
    totals: &crate::state::Totals,
    store: &Store,
    args: &A,
    out: &mut Vec<u8>,
) {
    let Some(sub) = args.get(1) else {
        return wrong_args(out, "memory");
    };
    let sub_upper = sub.to_ascii_uppercase();
    match sub_upper.as_slice() {
        b"USAGE" => cmd_memory_usage(store, args, out),
        b"STATS" => cmd_memory_stats(cfg, totals, out),
        b"DOCTOR" => {
            // Redis returns a free-form diagnostic string. kevy answers a
            // canonical "no issues" body so clients that auto-call DOCTOR on
            // INFO don't think the server is buggy; no real findings
            // (fragmentation, high evict rate, etc.) are surfaced.
            encode_bulk(out, b"Sam, I detected a few issues in this Kevy instance memory implants:\r\n\r\n * No issues detected. Memory looks fine.\r\n");
        }
        b"PURGE" => purge(out),
        b"MALLOC-STATS" => malloc_stats(totals, out),
        _ => {
            let shown = String::from_utf8_lossy(sub);
            encode_error(
                out,
                &format!(
                    "ERR Unknown MEMORY subcommand or wrong number of arguments for '{}'",
                    shown.to_lowercase()
                ),
            );
        }
    }
}

/// `MEMORY PURGE`: kevy-alloc hands every shard's free pages back on its
/// 100 ms tick; this shard's go back now.
fn purge(out: &mut Vec<u8>) {
    #[cfg(feature = "kevy-alloc")]
    if crate::defrag_tick::active() {
        kevy_alloc::thread_reclaim();
    }
    kevy_resp::encode_simple_string(out, "OK");
}

/// `MEMORY MALLOC-STATS`: the allocator's accounting, as `INFO allocator`
/// reports it.
fn malloc_stats(totals: &crate::state::Totals, out: &mut Vec<u8>) {
    let mut text = String::new();
    super::info_sections::info_allocator(totals, &mut text);
    if text.is_empty() {
        text.push_str("kevy runs on the system allocator, which reports no statistics.\r\n");
    }
    encode_bulk(out, text.as_bytes());
}

/// `MEMORY USAGE <key> [SAMPLES count]` — the `SAMPLES` arg is accepted for
/// parity but ignored; our accounting is already exact-per-entry.
fn cmd_memory_usage<A: ArgvView + ?Sized>(store: &Store, args: &A, out: &mut Vec<u8>) {
    if args.len() < 3 {
        return wrong_args(out, "memory|usage");
    }
    let key = &args[2];
    match store.estimate_key_bytes(key) {
        Some(b) => encode_integer(out, b as i64),
        None => encode_null_bulk(out),
    }
}

/// `MEMORY STATS` — flat `[k1, v1, k2, v2, ...]` array of the fields valkey
/// clients actually consult. Strings as bulk, numbers as integers.
///
/// The figures are INSTANCE-wide, taken from the same aggregated gauges
/// `INFO memory` reads. Reading them off the answering shard's own `Store`
/// would report one core's slice of the keyspace as though it were the
/// server's — which is what this did before, and it is the kind of number
/// an operator sizes a box from.
fn cmd_memory_stats(cfg: &Config, totals: &crate::state::Totals, out: &mut Vec<u8>) {
    let bytes_per_key = totals.used_memory.checked_div(totals.keys).unwrap_or(0) as i64;
    let pairs: [(&[u8], StatValue<'_>); 8] = [
        (b"peak.allocated", StatValue::Int(totals.used_memory_peak as i64)),
        (b"total.allocated", StatValue::Int(totals.used_memory as i64)),
        (b"keys.count", StatValue::Int(totals.keys as i64)),
        (b"keys.bytes-per-key", StatValue::Int(bytes_per_key)),
        (b"maxmemory", StatValue::Int(cfg.memory.maxmemory as i64)),
        (
            b"maxmemory.policy",
            StatValue::Bulk(eviction_str(cfg.memory.maxmemory_policy).as_bytes()),
        ),
        (b"evicted.keys", StatValue::Int(totals.evicted_keys as i64)),
        (b"entry.overhead", StatValue::Int(ENTRY_OVERHEAD as i64)),
    ];
    encode_array_len(out, (pairs.len() * 2) as i64);
    for (k, v) in &pairs {
        encode_bulk(out, k);
        match v {
            StatValue::Int(n) => encode_integer(out, *n),
            StatValue::Bulk(b) => encode_bulk(out, b),
        }
    }
}

enum StatValue<'a> {
    Int(i64),
    Bulk(&'a [u8]),
}

/// Pretty-print a byte count using IEC suffixes (matches Redis output, e.g.
/// `used_memory_human:1.50M`). Single decimal place; rounds half-to-even.
pub(crate) fn format_bytes_human(bytes: u64) -> String {
    const UNITS: [(&str, u64); 4] =
        [("G", 1024 * 1024 * 1024), ("M", 1024 * 1024), ("K", 1024), ("B", 1)];
    for (suffix, scale) in UNITS {
        if bytes >= scale {
            if suffix == "B" {
                return format!("{bytes}B");
            }
            let scaled = bytes as f64 / scale as f64;
            return format!("{scaled:.2}{suffix}");
        }
    }
    format!("{bytes}B")
}

#[cfg(test)]
mod tests {
    use super::*;
    use kevy_resp::Argv;

    #[test]
    fn human_format_matches_redis_style() {
        assert_eq!(format_bytes_human(0), "0B");
        assert_eq!(format_bytes_human(512), "512B");
        assert_eq!(format_bytes_human(1024), "1.00K");
        assert_eq!(format_bytes_human(1536), "1.50K");
        assert_eq!(format_bytes_human(1024 * 1024), "1.00M");
        assert_eq!(format_bytes_human(2 * 1024 * 1024 * 1024), "2.00G");
    }

    #[test]
    fn memory_usage_returns_nil_for_absent_key() {
        let store = Store::new();
        let mut a = Argv::default();
        a.push(b"MEMORY");
        a.push(b"USAGE");
        a.push(b"missing");
        let mut out = Vec::new();
        cmd_memory_usage(&store, &a, &mut out);
        assert_eq!(out, b"$-1\r\n");
    }

    fn argv(parts: &[&[u8]]) -> Argv {
        let mut a = Argv::default();
        for p in parts {
            a.push(p);
        }
        a
    }

    #[test]
    fn memory_usage_returns_integer_for_present_key() {
        let mut store = Store::new();
        store.set(b"k", b"v".to_vec(), None, kevy_store::SetCondition::Always);
        let a = argv(&[b"MEMORY", b"USAGE", b"k"]);
        let mut out = Vec::new();
        cmd_memory_usage(&store, &a, &mut out);
        assert!(out.starts_with(b":"), "expected integer reply, got {out:?}");
        assert!(out.ends_with(b"\r\n"));
    }

    #[test]
    fn memory_usage_wrong_arity() {
        let store = Store::new();
        let a = argv(&[b"MEMORY", b"USAGE"]);
        let mut out = Vec::new();
        cmd_memory_usage(&store, &a, &mut out);
        assert!(out.starts_with(b"-ERR wrong number of arguments"));
    }

    #[test]
    fn memory_top_level_dispatches_each_subcommand() {
        let cfg = Config::default();
        let store = Store::new();
        // One call shape, five subcommands: the closure is what keeps the
        // five assertions readable next to each other.
        let run = |args: &[&[u8]], out: &mut Vec<u8>| {
            cmd_memory(&cfg, &crate::state::Totals::default(), &store, &argv(args), out);
        };
        // DOCTOR — canonical no-issues body
        let mut out = Vec::new();
        run(&[b"MEMORY", b"DOCTOR"], &mut out);
        assert!(
            out.starts_with(b"$") && out.windows(5).any(|w| w == b"issue"),
            "DOCTOR should return a bulk diagnostic; got {out:?}"
        );
        // PURGE — +OK
        out.clear();
        run(&[b"MEMORY", b"PURGE"], &mut out);
        assert_eq!(out, b"+OK\r\n");
        // MALLOC-STATS — bulk note
        out.clear();
        run(&[b"MEMORY", b"MALLOC-STATS"], &mut out);
        assert!(out.starts_with(b"$"));
        // missing subcommand
        out.clear();
        run(&[b"MEMORY"], &mut out);
        assert!(out.starts_with(b"-ERR wrong number of arguments"));
        // unknown subcommand
        out.clear();
        run(&[b"MEMORY", b"NOPE"], &mut out);
        assert!(out.starts_with(b"-ERR Unknown MEMORY subcommand"));
    }

    #[test]
    fn memory_stats_encodes_all_eight_fields() {
        let cfg = Config::default();
        // MEMORY STATS reports the INSTANCE, not the answering shard's store —
        // so the fixture is the aggregated gauge set, not a Store.
        let totals = crate::state::Totals {
            used_memory: 4096,
            used_memory_peak: 8192,
            keys: 2,
            ..Default::default()
        };
        let mut out = Vec::new();
        cmd_memory_stats(&cfg, &totals, &mut out);
        // 8 pairs × 2 → *16
        assert!(out.starts_with(b"*16\r\n"));
        // Spot-check the key labels are present.
        for label in [
            b"peak.allocated".as_slice(),
            b"total.allocated".as_slice(),
            b"keys.count".as_slice(),
            b"keys.bytes-per-key".as_slice(),
            b"maxmemory".as_slice(),
            b"maxmemory.policy".as_slice(),
            b"evicted.keys".as_slice(),
            b"entry.overhead".as_slice(),
        ] {
            assert!(
                out.windows(label.len()).any(|w| w == label),
                "missing label {:?} in stats output",
                std::str::from_utf8(label).unwrap()
            );
        }
    }
}
