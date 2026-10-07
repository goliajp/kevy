//! The role gates' slow side: what a write or a read is told once the
//! cached gate bit says it may be refused. The fast check stays inline in
//! `commands.rs`; nearly every command meets a clear gate and never comes
//! here.

use kevy_resp::ArgvView;
use kevy_rt::Commands;
use kevy_store::Store;

use crate::cmd::upper_verb;

use crate::state::KevyCommands;

impl KevyCommands {
    /// A raised write gate: the precise fence-ordering judge.
    #[cold]
    pub(crate) fn write_denied_gated(&self) -> Option<Vec<u8>> {
        self.state().write_refusal(|| {
            let max_lag_ms = self.state().config().replication.min_replicas_max_lag_ms;
            self.shard_ctx().healthy_replica_count(max_lag_ms)
        })
    }

    /// A raised write gate for one command: a script weighs the gates
    /// itself, before it runs or command by command, as Redis does.
    #[cold]
    pub(crate) fn write_denied_gated_for<A: ArgvView + ?Sized>(&self, args: &A) -> Option<Vec<u8>> {
        let script = args
            .get(0)
            .is_some_and(|v| v.eq_ignore_ascii_case(b"EVAL") || v.eq_ignore_ascii_case(b"EVALSHA"));
        if script { None } else { self.write_denied_gated() }
    }

    /// A raised read gate: a stale or still-loading replica refuses reads.
    /// The staleness deadline is a time condition and the loading flag
    /// flips mid-window, so the live values are read every time.
    #[cold]
    pub(crate) fn read_denied_gated<A: ArgvView + ?Sized>(&self, args: &A) -> Option<Vec<u8>> {
        let refusal = self.state().replication.read_denied_reply()?;
        // the commands Redis runs while it loads, or while its replica
        // serves no stale data, carry the `loading` / `stale` flag
        let flag = if refusal.starts_with(b"-LOADING") { "loading" } else { "stale" };
        if redis_runs_while(args, flag) { None } else { Some(refusal) }
    }

    /// A SET here would only write its value (see `Commands::plain_set`).
    pub(crate) fn set_is_plain(&self, store: &Store) -> bool {
        // no role, disk or scope gate, no index, view or table to feed, no
        // memory bound, no tier to spill to, no cluster to redirect to
        self.gate_bits() == 0
            && !store.precheck_needed()
            && !store.tier_enabled()
            && !self.state().config().cluster.enabled
    }

    /// The store gate a command meets before MULTI queues it.
    pub(crate) fn queue_store_refusal<A: ArgvView + ?Sized>(
        &self,
        store: &mut Store,
        args: &A,
    ) -> Option<Vec<u8>> {
        // Redis refuses a growing write over maxmemory before it queues it
        let mut buf = [0u8; 32];
        let upper = upper_verb(args.first()?, &mut buf);
        (store.precheck_needed()
            && crate::cmd::is_growing_write_verb(upper)
            && store.precheck_for_write().is_err())
        .then(|| format!("-{}\r\n", crate::dispatch::oom_reply(store)).into_bytes())
    }

    /// The verb, arity, role and disk checks a command meets before MULTI
    /// queues it.
    pub(crate) fn queue_gate_error<A: ArgvView + ?Sized>(&self, args: &A) -> Option<Vec<u8>> {
        let name = args.first()?;
        let mut buf = [0u8; 32];
        let upper = upper_verb(name, &mut buf);
        let shown = String::from_utf8_lossy(name);
        let known = std::str::from_utf8(upper).ok().and_then(crate::verb_meta::verb_meta);
        let Some(meta) = known else {
            return Some(format!("-ERR unknown command '{shown}'\r\n").into_bytes());
        };
        let min_args = i64::from(meta.arity.unsigned_abs());
        if (args.len() as i64) < min_args {
            return Some(
                format!(
                    "-ERR wrong number of arguments for '{}' command\r\n",
                    meta.name.to_lowercase()
                )
                .into_bytes(),
            );
        }
        // Redis weighs the role and disk gates before it queues a command
        if upper == b"PING" {
            return self.state().aof_faults.refusal();
        }
        if self.is_write(args) { self.write_denied_for(args) } else { self.read_denied(args) }
    }
}

/// Whether Redis flags the command in `args` (its subcommand's row, for a
/// command that has subcommands) with `flag`.
fn redis_runs_while<A: ArgvView + ?Sized>(args: &A, flag: &str) -> bool {
    let Some(row) = args.get(0).and_then(crate::command_spec::spec) else { return false };
    let row = match args.get(1) {
        Some(sub) if !row.subs.is_empty() => {
            let full = [row.name.as_bytes(), b"|", &sub.to_ascii_lowercase()].concat();
            match row.subs.iter().find(|s| s.name.as_bytes() == full) {
                Some(s) => s,
                None => return false,
            }
        }
        _ => row,
    };
    row.flags.contains(&flag)
}

#[cfg(test)]
mod tests {
    use super::redis_runs_while;

    fn argv(parts: &[&str]) -> kevy_resp::Argv {
        kevy_resp::Argv::from(parts.iter().map(|p| p.as_bytes().to_vec()).collect::<Vec<_>>())
    }

    #[test]
    fn a_gated_replica_runs_what_redis_runs_while_loading_or_stale() {
        for (cmd, loading) in [
            (&["PING"][..], false),
            (&["GET", "k"], false),
            (&["IDX.QUERY", "i"], false),
            (&["INFO"], true),
            (&["hello", "3"], true),
            (&["CLIENT", "list"], true),
            (&["CONFIG", "GET", "x"], true),
            (&["CLIENT", "nosuch"], false),
            (&["SHUTDOWN"], true),
        ] {
            assert_eq!(redis_runs_while(&argv(cmd), "loading"), loading, "{cmd:?}");
        }
        assert!(redis_runs_while(&argv(&["INFO"]), "stale"));
        assert!(!redis_runs_while(&argv(&["PING"]), "stale"));
    }
}
