//! What `redis.call` checks before a command runs, in Redis's order: the
//! command exists, its argument count fits, and it may run from a script.
//! Redis's own commands answer from their `COMMAND INFO` rows; kevy's
//! own from their doc rows.

use crate::command_spec::{CmdSpec, spec};
use crate::verb_meta::VERB_META;
use std::collections::HashMap;
use std::sync::OnceLock;

/// Why a script may not run a command, worded as Redis words it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    Unknown,
    Arity,
    NoScript,
}

impl Refusal {
    pub(crate) fn reply(self) -> &'static [u8] {
        match self {
            Refusal::Unknown => b"-ERR Unknown Redis command called from script\r\n",
            Refusal::Arity => b"-ERR Wrong number of args calling Redis command from script\r\n",
            Refusal::NoScript => b"-ERR This Redis command is not allowed from script\r\n",
        }
    }
}

#[derive(Clone, Copy)]
struct Rule {
    arity: i32,
    noscript: bool,
    blocking: bool,
    /// Redis's row, when the command has subcommands to look up.
    container: Option<&'static CmdSpec>,
}

impl Rule {
    fn of(s: &'static CmdSpec) -> Rule {
        Rule {
            arity: s.arity,
            noscript: s.flags.contains(&"noscript"),
            blocking: s.flags.contains(&"blocking"),
            container: (!s.subs.is_empty()).then_some(s),
        }
    }
}

/// Every command kevy serves, keyed by its upper-case name.
fn rules() -> &'static HashMap<&'static [u8], Rule> {
    static RULES: OnceLock<HashMap<&'static [u8], Rule>> = OnceLock::new();
    RULES.get_or_init(|| {
        VERB_META
            .iter()
            .map(|m| {
                let rule = spec(m.name.as_bytes()).map(Rule::of).unwrap_or(Rule {
                    arity: i32::from(m.arity),
                    noscript: m.flags.contains(&"noscript"),
                    blocking: m.flags.contains(&"blocking"),
                    container: None,
                });
                (m.name.as_bytes(), rule)
            })
            .collect()
    })
}

/// Check `argv` as `redis.call` received it. `Ok(true)` is a blocking
/// command, which a script runs without blocking.
pub(crate) fn check(argv: &[&[u8]]) -> Result<bool, Refusal> {
    let verb = argv[0];
    let mut buf = [0u8; 32];
    let Some(upper) = buf.get_mut(..verb.len()) else {
        return Err(Refusal::Unknown);
    };
    upper.copy_from_slice(verb);
    upper.make_ascii_uppercase();
    let mut rule = *rules().get(&*upper).ok_or(Refusal::Unknown)?;
    if let (Some(top), Some(sub)) = (rule.container, argv.get(1)) {
        let full = [top.name.as_bytes(), b"|", sub].concat();
        let row = top.subs.iter().find(|s| s.name.as_bytes().eq_ignore_ascii_case(&full));
        rule = Rule::of(row.ok_or(Refusal::Unknown)?);
    }
    let argc = argv.len() as i32;
    if (rule.arity > 0 && argc != rule.arity) || argc < -rule.arity {
        return Err(Refusal::Arity);
    }
    if rule.noscript {
        return Err(Refusal::NoScript);
    }
    Ok(rule.blocking)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redis_order_and_words() {
        assert_eq!(check(&[b"NOPE"]), Err(Refusal::Unknown));
        assert_eq!(check(&[b"get"]), Err(Refusal::Arity));
        assert_eq!(check(&[b"MULTI"]), Err(Refusal::NoScript));
        assert_eq!(check(&[b"CONFIG", b"NOPE"]), Err(Refusal::Unknown));
        assert_eq!(check(&[b"CONFIG", b"GET", b"x"]), Err(Refusal::NoScript));
        assert_eq!(check(&[b"XINFO"]), Err(Refusal::Arity));
        assert_eq!(check(&[b"GeT", b"k"]), Ok(false));
        assert_eq!(check(&[b"BLPOP", b"k", b"0"]), Ok(true));
    }
}
