//! Which node a command goes to: the write/read split, the key a writer
//! is cached under, and when a connection is pinned to the primary.

/// `true` when `verb` must run against the primary: a command the
/// server counts as a keyspace write, or one that writes no key but
/// only the primary can answer for. Otherwise a replica can serve it.
///
/// The keyspace writes come from the server's command table
/// (`kevy_resp::ops_table`), the same write column the server's own
/// classification is held to.
///
/// ```
/// use kevy_cluster_rw::is_write_verb;
///
/// assert!(is_write_verb(b"SET"));
/// assert!(is_write_verb(b"hset")); // case-insensitive
/// assert!(is_write_verb(b"BLPOP")); // a pop writes
/// assert!(!is_write_verb(b"GET"));
/// assert!(!is_write_verb(b"PING")); // keyspace-neutral goes read-side
/// ```
pub fn is_write_verb(verb: &[u8]) -> bool {
    let mut buf = [0u8; 32];
    let upper = ascii_upper(verb, &mut buf);
    is_keyspace_write(upper) || runs_on_the_primary(upper)
}

fn is_keyspace_write(upper: &[u8]) -> bool {
    use kevy_resp::ops_table::{spec, surface};
    core::str::from_utf8(upper)
        .ok()
        .and_then(spec)
        .is_some_and(|o| o.write && o.surfaces & surface::SERVER != 0)
}

/// Commands with no keyspace row that still belong on the primary: a
/// script may write any key, a transaction's `EXEC` runs its writes,
/// admin changes the node, and a publish counts the primary's
/// subscribers.
fn runs_on_the_primary(upper: &[u8]) -> bool {
    matches!(
        upper,
        b"EVAL"
            | b"EVALSHA"
            | b"MULTI"
            | b"EXEC"
            | b"DISCARD"
            | b"WATCH"
            | b"UNWATCH"
            | b"CONFIG"
            | b"SAVE"
            | b"BGSAVE"
            | b"BGREWRITEAOF"
            | b"REPLICAOF"
            | b"SLAVEOF"
            | b"PUBLISH"
    )
}

pub(crate) fn ascii_upper<'a>(s: &[u8], buf: &'a mut [u8; 32]) -> &'a [u8] {
    let n = s.len().min(32);
    for i in 0..n {
        buf[i] = s[i].to_ascii_uppercase();
    }
    &buf[..n]
}

/// Verbs whose second argument is not their first key, so their writer
/// is not cached under it (the cache is an optimisation; these just take
/// the primary first).
const NOT_KEY_FIRST: &[&[u8]] = &[
    b"XGROUP",
    b"XINFO",
    b"BITOP",
    b"EVAL",
    b"EVALSHA",
    b"EVAL_RO",
    b"EVALSHA_RO",
    b"FCALL",
    b"FCALL_RO",
    b"OBJECT",
    b"MEMORY",
    b"MIGRATE",
    b"SCRIPT",
    b"FUNCTION",
];

/// The key a write's writer is cached under: its first key, when that is
/// the second argument.
pub(crate) fn cache_key(args: &[Vec<u8>]) -> Option<&[u8]> {
    let mut buf = [0u8; 32];
    let upper = ascii_upper(args.first()?, &mut buf);
    if NOT_KEY_FIRST.contains(&upper) {
        return None;
    }
    args.get(1).map(Vec::as_slice)
}

/// How `reply` to the command `upper` changes whether the connection must
/// stay on the primary: `Some(true)` once a WATCH or MULTI took, `Some(false)`
/// once EXEC, DISCARD, UNWATCH or RESET ended it, `None` otherwise. Between
/// the two the primary's connection holds the watch or the queued
/// transaction, so every command has to go there.
pub(crate) fn pin_after(upper: &[u8], reply: &kevy_resp::Reply) -> Option<bool> {
    match upper {
        b"WATCH" | b"MULTI" => {
            matches!(reply, kevy_resp::Reply::Simple(s) if s == b"OK").then_some(true)
        }
        b"EXEC" | b"DISCARD" | b"UNWATCH" | b"RESET" => Some(false),
        _ => None,
    }
}
