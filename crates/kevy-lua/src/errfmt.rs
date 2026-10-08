//! How Redis words a failing script: the error object `redis.call`
//! raises, the text a raised value turns into, the `script: <sha>, on
//! @user_script:<line>.` tail, and the compile-error prefix.

use luna_core::frontend::error::SyntaxError;
use luna_core::numeric::{FloatFmt, Num, num_to_string_for};
use luna_core::runtime::value::Value;
use luna_core::vm::error::LuaError;
use luna_core::vm::exec::Vm;

/// Chunk name every script compiles under; errors read `user_script:N:`.
pub(crate) const CHUNK: &[u8] = b"@user_script";
/// How the chunk name reads in a traceback.
const SHORT_SRC: &str = "user_script";

/// `{err = "CODE msg"}` from a command reply or a host message: a reply
/// starting with `-` keeps the word before its first space as the code
/// (`ERR` when there is no space), anything else is given `ERR`, and the
/// message loses surrounding CR / LF.
pub(crate) fn error_object(vm: &mut Vm, raw: &[u8]) -> Value {
    let text = error_text_of(raw);
    let s = Value::Str(vm.heap.intern(&text));
    Value::Table(vm.new_table().with("err", s).build())
}

/// An error object with `ignore_error_stats_update = true` beside its
/// `err`.
pub(crate) fn marked(
    vm: &mut Vm,
    t: luna_core::runtime::heap::Gc<luna_core::runtime::Table>,
) -> Value {
    let err = t.get(Value::Str(vm.heap.intern(b"err")));
    Value::Table(vm.new_table().with("err", err).with("ignore_error_stats_update", true).build())
}

fn error_text_of(raw: &[u8]) -> Vec<u8> {
    let (code, msg): (&[u8], &[u8]) = match raw.strip_prefix(b"-") {
        Some(rest) => match rest.iter().position(|&b| b == b' ') {
            Some(sp) => (&rest[..sp], &rest[sp + 1..]),
            None => (b"ERR", rest),
        },
        None => (b"ERR", raw),
    };
    let msg = trim_crlf(msg);
    let mut out = Vec::with_capacity(code.len() + 1 + msg.len());
    out.extend_from_slice(code);
    out.push(b' ');
    out.extend_from_slice(msg);
    out
}

fn trim_crlf(mut s: &[u8]) -> &[u8] {
    while let [b'\r' | b'\n', rest @ ..] = s {
        s = rest;
    }
    while let [rest @ .., b'\r' | b'\n'] = s {
        s = rest;
    }
    s
}

/// A reply line may not carry CR or LF; Redis turns each into a space.
pub(crate) fn push_line(out: &mut Vec<u8>, text: &[u8]) {
    out.extend(text.iter().map(|&b| if b == b'\r' || b == b'\n' { b' ' } else { b }));
}

/// `-ERR <text>` with CR / LF in the text as spaces.
pub(crate) fn err_line(text: &[u8]) -> Vec<u8> {
    let mut out = b"-ERR ".to_vec();
    push_line(&mut out, text);
    out.extend_from_slice(b"\r\n");
    out
}

/// The error reply for a script that raised `e`. Text: a table's `err`
/// field (a string or a number), `ERR unknown error` for a table without
/// one, `ERR <tostring>` for anything else. Tail: the innermost Lua frame
/// at the raise, read from the traceback luna-core snapshots before unwinding.
pub(crate) fn raised(vm: &mut Vm, e: &LuaError, sha_hex: &[u8; 40], fmt: FloatFmt) -> Vec<u8> {
    let text = match e.0 {
        Value::Table(t) => {
            let key = Value::Str(vm.heap.intern(b"err"));
            match t.get(key) {
                Value::Str(s) => s.as_bytes().to_vec(),
                Value::Int(i) => i.to_string().into_bytes(),
                Value::Float(f) => num_to_string_for(Num::Float(f), fmt).into_bytes(),
                _ => b"ERR unknown error".to_vec(),
            }
        }
        v => {
            let mut t = b"ERR ".to_vec();
            t.extend_from_slice(&tostring(vm, v, fmt));
            t
        }
    };
    let mut out = Vec::with_capacity(text.len() + 96);
    out.push(b'-');
    push_line(&mut out, &text);
    if let Some((src, line)) = vm.take_error_traceback().as_deref().and_then(raise_site) {
        out.extend_from_slice(b" script: ");
        out.extend_from_slice(sha_hex);
        out.extend_from_slice(b", on @");
        out.extend_from_slice(src.as_bytes());
        out.push(b':');
        out.extend_from_slice(line.as_bytes());
        out.push(b'.');
    }
    out.extend_from_slice(b"\r\n");
    out
}

fn tostring(vm: &Vm, v: Value, fmt: FloatFmt) -> Vec<u8> {
    match v {
        Value::Nil => b"nil".to_vec(),
        Value::Bool(b) => (if b { "true" } else { "false" }).as_bytes().to_vec(),
        Value::Int(i) => i.to_string().into_bytes(),
        Value::Float(f) => num_to_string_for(Num::Float(f), fmt).into_bytes(),
        Value::Str(s) => s.as_bytes().to_vec(),
        other => vm.error_text(&LuaError(other)).into_bytes(),
    }
}

/// `(short_src, line)` of the innermost script frame in a luna-core traceback,
/// whose lines read `\t<short_src>:<line>: in …` and list Lua frames
/// only. Frames of kevy's own Lua (the `pcall` wrapper) are skipped, as
/// Redis skips the C function that raised.
fn raise_site(tb: &str) -> Option<(&str, &str)> {
    tb.lines().find_map(|l| {
        let l = l.trim_start();
        let (src, line) = l[..l.find(": in ")?].rsplit_once(':')?;
        let digits = !line.is_empty() && line.bytes().all(|b| b.is_ascii_digit());
        (src == SHORT_SRC && digits).then_some((src, line))
    })
}

/// `-ERR Error compiling script (new function): user_script:N: msg`.
pub(crate) fn compile_error(e: &SyntaxError) -> Vec<u8> {
    let mut text = b"Error compiling script (new function): user_script:".to_vec();
    text.extend_from_slice(e.line.to_string().as_bytes());
    text.extend_from_slice(b": ");
    text.extend_from_slice(&e.msg);
    err_line(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_keeps_its_code_and_plain_text_is_given_err() {
        assert_eq!(error_text_of(b"-WRONGTYPE Operation"), b"WRONGTYPE Operation");
        assert_eq!(error_text_of(b"-NOSPACE"), b"ERR NOSPACE");
        assert_eq!(error_text_of(b"-"), b"ERR ");
        assert_eq!(error_text_of(b"-my x"), b"my x");
        assert_eq!(error_text_of(b"plain text"), b"ERR plain text");
        assert_eq!(error_text_of(b"-MY x\r\n"), b"MY x");
        assert_eq!(error_text_of(b"--X y"), b"-X y");
    }

    #[test]
    fn the_raise_site_is_the_first_traceback_frame() {
        assert_eq!(
            raise_site("\n\tuser_script:2: in local 'f'\n\tuser_script:5: in main chunk"),
            Some(("user_script", "2"))
        );
        assert_eq!(
            raise_site("\n\tuser_script:1: in function <user_script:1>"),
            Some(("user_script", "1"))
        );
        assert_eq!(
            raise_site("\n\tkevy:14: in function 'pcall'\n\tuser_script:3: in main chunk"),
            Some(("user_script", "3"))
        );
        assert_eq!(raise_site(""), None);
    }
}
