//! Boot-time wiring of `[tiering]`: the configured budget resolved to
//! bytes and handed to the runtime.

use crate::KevyCommands;

/// Tiering: resolve the `[tiering]` budget to bytes — auto/percent
/// probe the OS bound via kevy-sys — and hand the runtime the
/// process-level number (it splits per shard). A spec that cannot
/// resolve is a named boot refusal, never a silent off.
pub(crate) fn wire_tiering(
    runtime: kevy_rt::Runtime<KevyCommands>,
    cfg: &kevy_config::Config,
) -> kevy_rt::Runtime<KevyCommands> {
    match resolve_tier_budget(cfg) {
        Ok(budget) => {
            runtime.with_tier_budget(budget).with_tier_spill_dir(cfg.tiering.spill_dir.clone())
        }
        Err(msg) => {
            eprintln!("kevy: {msg}");
            std::process::exit(1);
        }
    }
}

/// Resolve the configured `[tiering] budget` to bytes. `Ok(None)` =
/// tiering off; `Err` = an auto/percent form with no detectable memory
/// bound (named refusal at boot; on the tick the caller keeps the last
/// resolved value instead).
pub(crate) fn resolve_tier_budget(cfg: &kevy_config::Config) -> Result<Option<u64>, String> {
    match cfg.tiering.budget {
        None => Ok(None),
        Some(spec) => resolve_spec(spec, kevy_sys::detected_memory_bound()).map(Some),
    }
}

/// `spec` in bytes against the host's memory bound, or the refusal that
/// names the setting when an auto/percent form has no bound to take from.
fn resolve_spec(spec: kevy_config::TierBudgetSpec, bound: Option<u64>) -> Result<u64, String> {
    spec.resolve_with(bound).ok_or_else(|| {
        format!(
            "[tiering] budget = \"{}\": no memory bound detected on this host \
             (cgroup v2 memory.max / /proc/meminfo MemAvailable / hw.memsize all \
             unavailable) — use an absolute budget (\"4gb\")",
            spec.to_config_string()
        )
    })
}

/// The share of a tiering budget the shards' write backlogs may take
/// together (replication and the CDC feed share one ring per shard).
const BACKLOG_SHARE: u64 = 8;
/// The smallest per-shard backlog: room for a run of ordinary frames.
const BACKLOG_FLOOR: u64 = 64 << 10;

/// The per-shard backlog a server can keep: `configured`, or on a tiered
/// server at most an eighth of the budget across all `nshards`.
///
/// The backlog holds a copy of every applied write and cannot be demoted.
/// Left at its default (256 MB a shard) under a smaller budget it grew
/// past the budget on its own: demotion then pushed every hot value to
/// disk to make room, and once nothing was left to demote every growing
/// write was refused for good. A replica that falls behind a smaller
/// backlog catches up through a snapshot instead.
pub(crate) fn backlog_cap(cfg: &kevy_config::Config, nshards: usize, configured: u64) -> u64 {
    let Ok(Some(budget)) = resolve_tier_budget(cfg) else { return configured };
    let cap = (budget / BACKLOG_SHARE / nshards.max(1) as u64).max(BACKLOG_FLOOR);
    if configured > cap {
        eprintln!(
            "kevy: write backlog {configured} B a shard capped at {cap} B, an eighth of \
             the tiering budget across {nshards} shard(s)"
        );
    }
    configured.min(cap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kevy_config::TierBudgetSpec;

    #[test]
    fn an_absolute_budget_needs_no_bound_and_a_relative_one_refuses_without_it() {
        assert_eq!(resolve_spec(TierBudgetSpec::parse("4mb").unwrap(), None), Ok(4 << 20));
        assert_eq!(resolve_spec(TierBudgetSpec::parse("50%").unwrap(), Some(1000)), Ok(500));
        let err = resolve_spec(TierBudgetSpec::parse("50%").unwrap(), None).unwrap_err();
        assert!(err.starts_with("[tiering] budget = \"50%\": no memory bound detected"), "{err}");
        assert!(err.ends_with("use an absolute budget (\"4gb\")"), "{err}");
    }

    #[test]
    fn a_tiered_server_keeps_its_backlogs_to_an_eighth_of_the_budget() {
        let mut cfg = kevy_config::Config::default();
        assert_eq!(backlog_cap(&cfg, 2, 256 << 20), 256 << 20, "untiered: as configured");
        cfg.tiering.budget = Some(TierBudgetSpec::parse("64mb").unwrap());
        assert_eq!(backlog_cap(&cfg, 2, 256 << 20), 4 << 20, "64 MB / 8 / 2 shards");
        assert_eq!(backlog_cap(&cfg, 2, 1 << 20), 1 << 20, "a smaller setting stands");
        cfg.tiering.budget = Some(TierBudgetSpec::parse("2mb").unwrap());
        assert_eq!(backlog_cap(&cfg, 4, 256 << 20), 64 << 10, "never under the floor");
    }

    #[test]
    fn an_untiered_config_resolves_to_no_budget() {
        let mut cfg = kevy_config::Config::default();
        assert_eq!(resolve_tier_budget(&cfg), Ok(None));
        cfg.tiering.budget = Some(TierBudgetSpec::parse("1mb").unwrap());
        assert_eq!(resolve_tier_budget(&cfg), Ok(Some(1 << 20)));
    }
}
