//! Scripts against the replies x86-64 Redis 8.10.2 gave to the same
//! scripts. Each blank-line-separated group starts on an empty store and
//! an empty script cache; arguments and replies escape a byte as `\xNN`,
//! `\r`, `\n`, `\t` or `\\`.

use kevy_resp::Argv;
use kevy_store::Store;

fn dispatch(store: &mut Store, args: &Argv, resp3: bool) -> Vec<u8> {
    use kevy_rt::Commands;
    thread_local! {
        static KEVY: kevy::KevyCommands = kevy::KevyCommands::new();
    }
    KEVY.with(|k| {
        if !resp3 {
            return k.dispatch(store, args);
        }
        let mut out = Vec::new();
        k.dispatch_into_resp3(store, args, &mut out);
        out
    })
}

fn unescape(s: &str) -> Vec<u8> {
    let (mut out, b) = (Vec::new(), s.as_bytes());
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' {
            out.push(b[i]);
            i += 1;
            continue;
        }
        let (byte, width) = match b[i + 1] {
            b'r' => Some((b'\r', 2)),
            b'n' => Some((b'\n', 2)),
            b't' => Some((b'\t', 2)),
            b'\\' => Some((b'\\', 2)),
            b'x' => u8::from_str_radix(&s[i + 2..i + 4], 16).ok().map(|b| (b, 4)),
            _ => None,
        }
        .expect("a known escape");
        out.push(byte);
        i += width;
    }
    out
}

fn run_table(table: &str) -> usize {
    run_table_in(table, false)
}

/// [`run_table`] for a client that speaks RESP3 when `resp3`.
fn run_table_in(table: &str, resp3: bool) -> usize {
    let _g = crate::lua_eval::script_cache_gate();
    let (mut checked, mut wrong) = (0, Vec::new());
    for group in table.split("\n\n") {
        let mut store = Store::new();
        dispatch(&mut store, &Argv::from(vec![b"SCRIPT".to_vec(), b"FLUSH".to_vec()]), resp3);
        for line in group.lines() {
            let (cmd, want) = line.split_once("\t=>\t").expect("a command, then its reply");
            let argv: Vec<Vec<u8>> = cmd.split('\t').map(unescape).collect();
            let out = dispatch(&mut store, &Argv::from(argv), resp3);
            if out != unescape(want) {
                wrong.push(format!(
                    "{cmd}\n  kevy:  {}\n  redis: {want}",
                    String::from_utf8_lossy(&out).escape_debug()
                ));
            }
            checked += 1;
        }
    }
    assert!(wrong.is_empty(), "{} of {checked} differ:\n{}", wrong.len(), wrong.join("\n"));
    checked
}

/// Errors a script raises or returns, `redis.call` / `redis.pcall`
/// argument checks, number arguments, reply conversion, the commands a
/// script may not run, and blocking commands that do not block.
#[test]
fn script_errors_and_replies_match_redis() {
    assert_eq!(run_table(include_str!("data/redis_lua_errors.txt")), 274);
}

/// The `#!lua` line as Redis reads it, its flags, and `EVAL_RO` against
/// a script that declares it may write.
#[test]
fn shebang_lines_match_redis() {
    assert_eq!(run_table(include_str!("data/redis_lua_shebang.txt")), 60);
}

/// The globals a script sees, and a script refused a new global or a
/// read of a missing one, so nothing it leaves reaches the next script.
#[test]
fn globals_match_redis() {
    assert_eq!(run_table(include_str!("data/redis_lua_globals.txt")), 77);
}

/// The `bit` and `struct` libraries.
#[test]
fn bit_and_struct_match_redis() {
    assert_eq!(run_table(include_str!("data/redis_lua_bit_struct.txt")), 337);
}

/// The `redis` table's members beyond the calls, and the full list of the
/// globals and libraries a script sees.
#[test]
fn redis_table_matches_redis() {
    assert_eq!(run_table(include_str!("data/redis_lua_redis_table.txt")), 62);
}

/// `cjson` and `cmsgpack`: their members, encoding and decoding, the
/// errors, and `cjson`'s settings, which last until `SCRIPT FLUSH`.
#[test]
fn cjson_and_cmsgpack_match_redis() {
    assert_eq!(run_table(include_str!("data/redis_lua_cjson_cmsgpack.txt")), 440);
}

/// `redis.setresp`: what `redis.call` gives the script in each protocol,
/// and what a script's result becomes for a RESP2 client.
#[test]
fn replies_to_a_resp2_client_match_redis() {
    assert_eq!(run_table_in(include_str!("data/redis_lua_resp_client2.txt"), false), 157);
}

/// The same scripts for a client that has switched to RESP3: maps, sets,
/// doubles, big numbers, verbatim strings and nulls in their own types.
#[test]
fn replies_to_a_resp3_client_match_redis() {
    assert_eq!(run_table_in(include_str!("data/redis_lua_resp_client3.txt"), true), 157);
}
