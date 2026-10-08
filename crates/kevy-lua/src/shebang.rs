//! The `#!lua` line a script may start with, read as Redis reads it, plus
//! kevy's own `version=` option that picks the Lua dialect:
//!
//! ```lua
//! #!lua flags=no-writes version=5.3
//! local i = 10 // 3   -- 5.3+ integer divide
//! ```
//!
//! A script without the line runs under Lua 5.1 with no flags, the way
//! Redis runs an `EVAL` script that predates shebangs.

use luna_core::version::LuaVersion;

/// The flags a script's `#!lua flags=…` line declares. A script without
/// a shebang line declares none, and Redis checks it command by command
/// instead of before it runs.
///
/// ```
/// let f = kevy_lua::script_flags(b"#!lua flags=no-writes\nreturn 1").unwrap().unwrap();
/// assert!(f.no_writes() && !f.allow_oom());
/// assert_eq!(kevy_lua::script_flags(b"return 1").unwrap(), None);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ScriptFlags {
    bits: u8,
}

const NO_WRITES: u8 = 1;
const ALLOW_OOM: u8 = 2;
const ALLOW_STALE: u8 = 4;
const NO_CLUSTER: u8 = 8;
const ALLOW_CROSS_SLOT_KEYS: u8 = 16;

impl ScriptFlags {
    /// `no-writes`: the script runs read-only.
    ///
    /// ```
    /// let f = kevy_lua::script_flags(b"#!lua flags=no-writes\n").unwrap().unwrap();
    /// assert!(f.no_writes());
    /// ```
    #[must_use]
    pub fn no_writes(self) -> bool {
        self.bits & NO_WRITES != 0
    }

    /// `allow-oom`: the script runs, and writes, past `maxmemory`.
    ///
    /// ```
    /// let f = kevy_lua::script_flags(b"#!lua flags=allow-oom\n").unwrap().unwrap();
    /// assert!(f.allow_oom());
    /// ```
    #[must_use]
    pub fn allow_oom(self) -> bool {
        self.bits & ALLOW_OOM != 0
    }

    /// `allow-stale`: the script runs on a replica that is refusing reads.
    ///
    /// ```
    /// let f = kevy_lua::script_flags(b"#!lua flags=allow-stale\n").unwrap().unwrap();
    /// assert!(f.allow_stale());
    /// ```
    #[must_use]
    pub fn allow_stale(self) -> bool {
        self.bits & ALLOW_STALE != 0
    }

    /// `no-cluster`: the script refuses to run in cluster mode.
    ///
    /// ```
    /// let f = kevy_lua::script_flags(b"#!lua flags=no-cluster\n").unwrap().unwrap();
    /// assert!(f.no_cluster());
    /// ```
    #[must_use]
    pub fn no_cluster(self) -> bool {
        self.bits & NO_CLUSTER != 0
    }

    /// `allow-cross-slot-keys`: in Redis Cluster, keys of several slots of
    /// one node. kevy's shards hold their keys apart, so it changes nothing.
    ///
    /// ```
    /// let f = kevy_lua::script_flags(b"#!lua flags=allow-cross-slot-keys\n").unwrap().unwrap();
    /// assert!(f.allow_cross_slot_keys());
    /// ```
    #[must_use]
    pub fn allow_cross_slot_keys(self) -> bool {
        self.bits & ALLOW_CROSS_SLOT_KEYS != 0
    }
}

/// What a script's first line says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Shebang {
    pub version: LuaVersion,
    /// `None` without a shebang line.
    pub flags: Option<ScriptFlags>,
}

/// Read the shebang line: the directives and the body after the line.
/// `Err` is the error message, without the `ERR` code.
pub(crate) fn parse(src: &[u8]) -> Result<(Shebang, &[u8]), Vec<u8>> {
    let mut sh = Shebang { version: LuaVersion::Lua51, flags: None };
    if !src.starts_with(b"#!") {
        return Ok((sh, src));
    }
    let Some(line_end) = src.iter().position(|&b| b == b'\n') else {
        return Err(b"Invalid script shebang".to_vec());
    };
    let parts =
        split_args(&src[..line_end]).ok_or_else(|| b"Invalid engine in script shebang".to_vec())?;
    if parts[0] != b"#!lua" {
        return Err([b"Unexpected engine in script shebang: ".as_slice(), &parts[0]].concat());
    }
    let mut flags = ScriptFlags::default();
    for part in &parts[1..] {
        if let Some(list) = part.strip_prefix(b"flags=") {
            if list.is_empty() {
                continue;
            }
            for flag in list.split(|&b| b == b',') {
                flags.bits |= match flag {
                    b"no-writes" => NO_WRITES,
                    b"allow-oom" => ALLOW_OOM,
                    b"allow-stale" => ALLOW_STALE,
                    b"no-cluster" => NO_CLUSTER,
                    b"allow-cross-slot-keys" => ALLOW_CROSS_SLOT_KEYS,
                    _ => {
                        return Err(
                            [b"Unexpected flag in script shebang: ".as_slice(), flag].concat()
                        );
                    }
                };
            }
        } else if let Some(v) = part.strip_prefix(b"version=") {
            sh.version = parse_version(v)?;
        } else {
            return Err([b"Unknown lua shebang option: ".as_slice(), part].concat());
        }
    }
    sh.flags = Some(flags);
    Ok((sh, &src[line_end + 1..]))
}

fn parse_version(bytes: &[u8]) -> Result<LuaVersion, Vec<u8>> {
    match bytes {
        b"5.1" | b"51" => Ok(LuaVersion::Lua51),
        b"5.2" | b"52" => Ok(LuaVersion::Lua52),
        b"5.3" | b"53" => Ok(LuaVersion::Lua53),
        b"5.4" | b"54" => Ok(LuaVersion::Lua54),
        b"5.5" | b"55" => Ok(LuaVersion::Lua55),
        other => Err([b"unknown lua version: ".as_slice(), other].concat()),
    }
}

/// Split a line as Redis's `sdssplitargs` does: words end at a space, tab,
/// CR or LF; double quotes take `\xHH` and C escapes, single quotes take
/// `\'`; a closing quote must be followed by white space or the end.
/// `None` is an unbalanced quote.
fn split_args(line: &[u8]) -> Option<Vec<Vec<u8>>> {
    let (mut out, mut i) = (Vec::new(), 0);
    loop {
        while line.get(i).is_some_and(|&b| is_space(b)) {
            i += 1;
        }
        if i == line.len() {
            return Some(out);
        }
        out.push(word(line, &mut i)?);
    }
}

/// C's `isspace`, which skips the white space between words (a vertical
/// tab included, though it does not end a word).
fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r')
}

/// The word at `line[*i..]`, leaving `*i` just past it.
fn word(line: &[u8], i: &mut usize) -> Option<Vec<u8>> {
    let mut w = Vec::new();
    loop {
        match line.get(*i) {
            None | Some(b' ' | b'\n' | b'\r' | b'\t') => return Some(w),
            Some(&q @ (b'"' | b'\'')) => {
                *i += 1;
                quoted(line, i, q, &mut w)?;
            }
            Some(&b) => {
                w.push(b);
                *i += 1;
            }
        }
    }
}

/// A quoted run from just past its opening quote `q`, leaving `*i` just
/// past the closing one.
fn quoted(line: &[u8], i: &mut usize, q: u8, w: &mut Vec<u8>) -> Option<()> {
    loop {
        let c = *line.get(*i)?;
        let next = line.get(*i + 1).copied();
        *i += 1;
        if c == q {
            return (!next.is_some_and(|b| !is_space(b))).then_some(());
        }
        let hex = line.get(*i + 1..*i + 3).filter(|h| h.iter().all(u8::is_ascii_hexdigit));
        match (c, q, next, hex) {
            (b'\\', b'"', Some(b'x'), Some(h)) => {
                w.push(u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()?);
                *i += 3;
            }
            (b'\\', b'"', Some(e), _) => {
                w.push(match e {
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'b' => 8,
                    b'a' => 7,
                    other => other,
                });
                *i += 1;
            }
            (b'\\', b'\'', Some(b'\''), _) => {
                w.push(b'\'');
                *i += 1;
            }
            _ => w.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(src: &[u8]) -> String {
        String::from_utf8(parse(src).unwrap_err()).unwrap()
    }

    #[test]
    fn no_shebang_is_lua_51_without_flags() {
        let (s, body) = parse(b"return 1").unwrap();
        assert_eq!((s.version, s.flags, body), (LuaVersion::Lua51, None, &b"return 1"[..]));
    }

    #[test]
    fn version_and_flags_together() {
        let (s, body) = parse(b"#!lua version=5.3 flags=no-writes,allow-oom\nreturn 1").unwrap();
        assert_eq!(s.version, LuaVersion::Lua53);
        let f = s.flags.unwrap();
        assert!(f.no_writes() && f.allow_oom() && !f.allow_stale());
        assert_eq!(body, b"return 1");
    }

    #[test]
    fn redis_words_for_every_refusal() {
        assert_eq!(err(b"#!lua"), "Invalid script shebang");
        assert_eq!(err(b"#!lua \"x\n"), "Invalid engine in script shebang");
        assert_eq!(err(b"#!lua \"a\"b\n"), "Invalid engine in script shebang");
        assert_eq!(err(b"#! lua\n"), "Unexpected engine in script shebang: #!");
        assert_eq!(
            err(b"#!lua\x0bflags=no-writes\n"),
            "Unexpected engine in script shebang: #!lua\x0bflags=no-writes"
        );
        assert_eq!(err(b"#!lua flags=,no-writes\n"), "Unexpected flag in script shebang: ");
        assert_eq!(err(b"#!lua name=x\n"), "Unknown lua shebang option: name=x");
        assert_eq!(err(b"#!lua version=5.6\n"), "unknown lua version: 5.6");
    }

    #[test]
    fn quotes_join_and_escape() {
        assert_eq!(
            split_args(b"a \"b c\" 'd e' f\"g h\""),
            Some(vec![b"a".to_vec(), b"b c".to_vec(), b"d e".to_vec(), b"fg h".to_vec()])
        );
        assert_eq!(split_args(b"\"\\x41\\n\""), Some(vec![b"A\n".to_vec()]));
        assert_eq!(split_args(b"  "), Some(vec![]));
    }
}
