//! `cjson.decode`: JSON as a Lua value, read token by token as lua-cjson
//! reads it — a NUL byte ends the text, numbers are what C's `strtod`
//! takes (so `NaN`, `Infinity`, `0x10` and `+1` pass unless invalid
//! numbers are refused), `null` is `cjson.null`, and an error names the
//! token found and its position.

use crate::cjson::{Upvals, null};
use crate::cjson_strtod::strtod;
use luna_core::runtime::value::Value;
use luna_core::vm::exec::Vm;

/// The stack slots a C function may use in Lua 5.1 (`LUAI_MAXCSTACK`).
const MAX_SLOTS: usize = 8000;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    ObjBegin,
    ObjEnd,
    ArrBegin,
    ArrEnd,
    Str,
    Number,
    Boolean,
    Null,
    Colon,
    Comma,
    End,
    Error,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::ObjBegin => "T_OBJ_BEGIN",
            Kind::ObjEnd => "T_OBJ_END",
            Kind::ArrBegin => "T_ARR_BEGIN",
            Kind::ArrEnd => "T_ARR_END",
            Kind::Str => "T_STRING",
            Kind::Number => "T_NUMBER",
            Kind::Boolean => "T_BOOLEAN",
            Kind::Null => "T_NULL",
            Kind::Colon => "T_COLON",
            Kind::Comma => "T_COMMA",
            Kind::End => "T_END",
            Kind::Error => "T_ERROR",
        }
    }
}

struct Token {
    kind: Kind,
    /// Where it starts, from 0.
    at: usize,
    number: f64,
    boolean: bool,
    text: Vec<u8>,
    error: &'static str,
}

impl Token {
    fn new(kind: Kind, at: usize) -> Self {
        Self { kind, at, number: 0.0, boolean: false, text: Vec::new(), error: "" }
    }

    fn error(at: usize, error: &'static str) -> Self {
        Self { error, ..Self::new(Kind::Error, at) }
    }
}

/// The value `json` holds, or the message of the error lua-cjson raises.
pub(crate) fn decode(vm: &mut Vm, json: &[u8], u: &Upvals) -> Result<Value, String> {
    if json.len() >= 2 && (json[0] == 0 || json[1] == 0) {
        return Err("JSON parser does not support UTF-16 or UTF-32".into());
    }
    let cfg = u.config().expect("an instance's functions hold its settings");
    let mut p = Parser {
        json,
        at: 0,
        depth: 0,
        max_depth: cfg.decode_max_depth.get(),
        slots: 1,
        invalid_numbers: cfg.decode_invalid_numbers.get() != 0,
        array_mt: (cfg.array_mt.get() != 0).then_some(u),
    };
    let first = p.next_token();
    let v = p.value(vm, first)?;
    let last = p.next_token();
    if last.kind != Kind::End {
        return Err(parse_error("the end", &last));
    }
    Ok(v)
}

fn parse_error(expected: &str, t: &Token) -> String {
    let found = if t.kind == Kind::Error { t.error } else { t.kind.name() };
    format!("Expected {expected} but found {found} at character {}", t.at + 1)
}

struct Parser<'a> {
    json: &'a [u8],
    at: usize,
    depth: i64,
    max_depth: i64,
    /// Lua stack slots in use, as Redis's would be.
    slots: usize,
    invalid_numbers: bool,
    array_mt: Option<&'a Upvals>,
}

impl Parser<'_> {
    /// The byte at `i`; past the end the text reads as NUL, as a C
    /// string does.
    fn byte(&self, i: usize) -> u8 {
        self.json.get(i).copied().unwrap_or(0)
    }

    fn next_token(&mut self) -> Token {
        while matches!(self.byte(self.at), b' ' | b'\t' | b'\r' | b'\n') {
            self.at += 1;
        }
        let at = self.at;
        let single = |kind| Token::new(kind, at);
        let t = match self.byte(at) {
            0 => return single(Kind::End),
            b'{' => single(Kind::ObjBegin),
            b'}' => single(Kind::ObjEnd),
            b'[' => single(Kind::ArrBegin),
            b']' => single(Kind::ArrEnd),
            b',' => single(Kind::Comma),
            b':' => single(Kind::Colon),
            b'"' => return self.string_token(),
            b'-' | b'0'..=b'9' => {
                if !self.invalid_numbers && self.is_invalid_number() {
                    return Token::error(at, "invalid number");
                }
                return self.number_token();
            }
            b'f' | b'i' | b'I' | b'n' | b'N' | b't' | b'+' => return self.word_token(),
            _ => return Token::error(at, "invalid token"),
        };
        self.at += 1;
        t
    }

    fn word_token(&mut self) -> Token {
        let at = self.at;
        let rest = &self.json[at..];
        for (word, kind, b) in [
            (&b"true"[..], Kind::Boolean, true),
            (b"false", Kind::Boolean, false),
            (b"null", Kind::Null, false),
        ] {
            if rest.starts_with(word) {
                self.at += word.len();
                return Token { boolean: b, ..Token::new(kind, at) };
            }
        }
        if self.invalid_numbers && self.is_invalid_number() {
            return self.number_token();
        }
        Token::error(at, "invalid token")
    }

    /// What JSON forbids and C's `strtod` takes: a leading `+`, a leading
    /// zero or `0x`, `inf`, `nan`.
    fn is_invalid_number(&self) -> bool {
        let mut i = self.at;
        match self.byte(i) {
            b'+' => return true,
            b'-' => i += 1,
            _ => {}
        }
        match self.byte(i) {
            b'0' => {
                let next = self.byte(i + 1);
                (next | 0x20) == b'x' || next.is_ascii_digit()
            }
            c if c <= b'9' => false,
            _ => {
                let word = self.json.get(i..i + 3).unwrap_or(&[]);
                word.eq_ignore_ascii_case(b"inf") || word.eq_ignore_ascii_case(b"nan")
            }
        }
    }

    fn number_token(&mut self) -> Token {
        let at = self.at;
        match strtod(&self.json[at..]) {
            Some((n, used)) => {
                self.at += used;
                Token { number: n, ..Token::new(Kind::Number, at) }
            }
            None => Token::error(at, "invalid number"),
        }
    }

    fn string_token(&mut self) -> Token {
        let start = self.at;
        self.at += 1;
        let mut text = Vec::new();
        loop {
            match self.byte(self.at) {
                b'"' => break,
                0 => return Token::error(self.at, "unexpected end of string"),
                b'\\' => {
                    let c = match self.byte(self.at + 1) {
                        b'"' => b'"',
                        b'\\' => b'\\',
                        b'/' => b'/',
                        b'b' => 0x08,
                        b'f' => 0x0c,
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b't' => b'\t',
                        b'u' => match self.unicode_escape(&mut text) {
                            Some(()) => continue,
                            None => return Token::error(self.at, "invalid unicode escape code"),
                        },
                        _ => return Token::error(self.at, "invalid escape code"),
                    };
                    text.push(c);
                    self.at += 2;
                }
                c => {
                    text.push(c);
                    self.at += 1;
                }
            }
        }
        self.at += 1;
        Token { text, ..Token::new(Kind::Str, start) }
    }

    fn hex4(&self, i: usize) -> Option<u32> {
        (i..i + 4).try_fold(0u32, |acc, j| Some(acc << 4 | char::from(self.byte(j)).to_digit(16)?))
    }

    /// `\uXXXX`, or a surrogate pair of them, as UTF-8.
    fn unicode_escape(&mut self, text: &mut Vec<u8>) -> Option<()> {
        let mut cp = self.hex4(self.at + 2)?;
        let mut len = 6;
        if cp & 0xF800 == 0xD800 {
            if cp & 0x400 != 0 || self.byte(self.at + 6) != b'\\' || self.byte(self.at + 7) != b'u'
            {
                return None;
            }
            let low = self.hex4(self.at + 8)?;
            if low & 0xFC00 != 0xDC00 {
                return None;
            }
            cp = (((cp & 0x3FF) << 10) | (low & 0x3FF)) + 0x10000;
            len = 12;
        }
        utf8(cp, text);
        self.at += len;
        Some(())
    }

    /// `json_decode_descend`: one level deeper, refused past the depth
    /// setting or past what Redis's Lua stack holds.
    fn descend(&mut self, need: usize) -> Result<(), String> {
        self.depth += 1;
        if self.depth > self.max_depth || self.slots + need > MAX_SLOTS {
            let (d, at) = (self.depth, self.at);
            return Err(format!("Found too many nested data structures ({d}) at character {at}"));
        }
        Ok(())
    }

    /// The value that starts with `t`. Arrays and objects are opened on an
    /// explicit stack, so nesting costs no recursion.
    fn value(&mut self, vm: &mut Vm, mut t: Token) -> Result<Value, String> {
        let mut open: Vec<Open> = Vec::new();
        loop {
            let done = match t.kind {
                Kind::Str => Value::Str(vm.heap.intern(&t.text)),
                Kind::Number => Value::Float(t.number),
                Kind::Boolean => Value::Bool(t.boolean),
                Kind::Null => null(),
                Kind::ArrBegin => {
                    self.descend(2)?;
                    self.slots += 1;
                    open.push(Open::Array(Vec::new()));
                    t = self.next_token();
                    if t.kind != Kind::ArrEnd {
                        continue;
                    }
                    self.close(vm, &mut open)?
                }
                Kind::ObjBegin => {
                    self.descend(3)?;
                    self.slots += 1;
                    open.push(Open::Object(Vec::new(), None));
                    t = self.next_token();
                    if t.kind != Kind::ObjEnd {
                        t = self.key(vm, &mut open, t)?;
                        continue;
                    }
                    self.close(vm, &mut open)?
                }
                _ => return Err(parse_error("value", &t)),
            };
            match self.attach(vm, &mut open, done)? {
                Ok(v) => return Ok(v),
                Err(next) => t = next,
            }
        }
    }

    /// An object's key and colon; the token its value starts with.
    fn key(&mut self, vm: &mut Vm, open: &mut [Open], t: Token) -> Result<Token, String> {
        if t.kind != Kind::Str {
            return Err(parse_error("object key string", &t));
        }
        if let Some(Open::Object(_, key)) = open.last_mut() {
            *key = Some(Value::Str(vm.heap.intern(&t.text)));
        }
        self.slots += 1;
        let colon = self.next_token();
        if colon.kind != Kind::Colon {
            return Err(parse_error("colon", &colon));
        }
        Ok(self.next_token())
    }

    /// Put a finished value into the open container, closing every
    /// container its end token finishes: the value itself when nothing is
    /// open, else the token the next value starts with.
    fn attach(
        &mut self,
        vm: &mut Vm,
        open: &mut Vec<Open>,
        mut done: Value,
    ) -> Result<Result<Value, Token>, String> {
        loop {
            let t = match open.last_mut() {
                None => return Ok(Ok(done)),
                Some(Open::Array(items)) => {
                    items.push(done);
                    let t = self.next_token();
                    match t.kind {
                        Kind::ArrEnd => None,
                        Kind::Comma => Some(self.next_token()),
                        _ => return Err(parse_error("comma or array end", &t)),
                    }
                }
                Some(Open::Object(entries, key)) => {
                    entries.push((key.take().expect("a key comes before its value"), done));
                    self.slots -= 1;
                    let t = self.next_token();
                    match t.kind {
                        Kind::ObjEnd => None,
                        Kind::Comma => {
                            let first = self.next_token();
                            Some(self.key(vm, open, first)?)
                        }
                        _ => return Err(parse_error("comma or object end", &t)),
                    }
                }
            };
            match t {
                Some(t) => return Ok(Err(t)),
                None => done = self.close(vm, open)?,
            }
        }
    }

    /// The innermost container, complete, as a table.
    fn close(&mut self, vm: &mut Vm, open: &mut Vec<Open>) -> Result<Value, String> {
        self.depth -= 1;
        self.slots -= 1;
        let mut b = vm.new_table();
        let is_array = match open.pop().expect("a container is open") {
            Open::Array(items) => {
                for (i, v) in items.into_iter().enumerate() {
                    b = b.with(i as i64 + 1, v);
                }
                true
            }
            Open::Object(entries, _) => {
                for (k, v) in entries {
                    b = b.with(k, v);
                }
                false
            }
        };
        let t = Value::Table(b.build());
        if let Some(u) = self.array_mt.filter(|_| is_array) {
            vm.call_value(u.set_metatable, &[t, Value::Table(u.array_mt)])
                .map_err(|_| String::from("setmetatable failed"))?;
        }
        Ok(t)
    }
}

/// An array or object still being filled: an object's key waits for its
/// value.
enum Open {
    Array(Vec<Value>),
    Object(Vec<(Value, Value)>, Option<Value>),
}

/// A code point as lua-cjson writes it: up to four bytes of UTF-8.
fn utf8(cp: u32, out: &mut Vec<u8>) {
    match cp {
        0..=0x7F => out.push(cp as u8),
        0x80..=0x7FF => out.extend([0xC0 | (cp >> 6) as u8, 0x80 | (cp & 0x3F) as u8]),
        0x800..=0xFFFF => out.extend([
            0xE0 | (cp >> 12) as u8,
            0x80 | ((cp >> 6) & 0x3F) as u8,
            0x80 | (cp & 0x3F) as u8,
        ]),
        _ => out.extend([
            0xF0 | (cp >> 18) as u8,
            0x80 | ((cp >> 12) & 0x3F) as u8,
            0x80 | ((cp >> 6) & 0x3F) as u8,
            0x80 | (cp & 0x3F) as u8,
        ]),
    }
}
