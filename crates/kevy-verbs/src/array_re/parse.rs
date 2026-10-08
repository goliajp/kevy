//! The pattern grammar, read left to right; the first syntax error found
//! is the one reported. Back references are checked once the whole
//! pattern has parsed, against its total count of capturing groups.
//!
//! The tree keeps the shape Redis's engine builds, because what a pattern
//! matches, and whether it takes the literal fast path (`super::litopt`),
//! depend on it. Groups nest by a depth count: `(` raises it; a branch
//! that meets `)` while it is positive lowers it and ends without taking
//! the `)`, which the enclosing alternation then takes; a missing `)` is
//! found only at the end, from the count. An inline flag group or a
//! comment raises nothing and parses the rest as one atom, so it takes the
//! `)` of the group around it, and what follows that `)` joins the
//! group's branch (`x(?i)a|b` reads `x(a|b)`; `(|(?)).` reads `(|.)`
//! with the group left open). A capturing group whose body is already a
//! captured node gets an empty node in front.

use super::{Assert, ByteSet, Kind, Node};

mod bracket;

use bracket::space_set;

/// The most a `{m,n}` count may say.
const COUNT_MAX: u32 = 255;

/// Why a pattern is refused, as the reply's text after the prefix.
type Fail = &'static str;

const PAREN: Fail = "Missing ')'";
const BRACKET: Fail = "Missing ']'";
const BRACE: Fail = "Missing '}'";
const RANGE: Fail = "Invalid character range";
const CONTENTS: Fail = "Invalid contents of {}";
const REPEAT: Fail = "Invalid use of repetition operators";
const BADPAT: Fail = "Invalid regexp";

/// Inline flag bits; `n` and `i` change what a pattern matches, `r` and
/// `U` only count as a change of flags.
const ICASE: u8 = 1;
const NEWLINE: u8 = 2;
const RIGHT: u8 = 4;
const UNGREEDY: u8 = 8;

/// A parsed pattern: the tree, and whether an inline flag group changed a
/// flag anywhere.
pub(super) struct Parsed {
    pub(super) root: Node,
    pub(super) inline_flags: bool,
}

/// Parse `pat`; the full error reply's text when it is refused.
pub(super) fn parse(pat: &[u8], nocase: bool) -> Result<Parsed, String> {
    if pat.is_empty() {
        return Err("ERR regular expression is empty".into());
    }
    let flags = if nocase { ICASE } else { 0 };
    let mut p = Parser {
        s: pat,
        at: 0,
        depth: 0,
        flags,
        changed: false,
        groups: 0,
        refs: Vec::new(),
        approx: false,
    };
    let fail = |why: Fail| format!("ERR invalid regular expression: {why}");
    let root = p.alt().map_err(fail)?;
    if p.depth > 0 {
        return Err(fail(PAREN));
    }
    // Redis's engine cannot combine back references with approximate
    // matching, and says so before checking what the references name
    if !p.refs.is_empty() && p.approx {
        return Err(fail(BADPAT));
    }
    if p.refs.iter().any(|&n| n > p.groups) {
        return Err("ERR invalid regular expression: Invalid back reference".into());
    }
    if !p.refs.is_empty() {
        return Err("ERR regular expression backreferences are not supported".into());
    }
    // the whole pattern is captured group 0
    Ok(Parsed { root: captured(root, false), inline_flags: p.changed })
}

/// `n` marked as captured; a node captured already gets an empty node in
/// front. `mark` false only wraps (the whole pattern's group 0 adds no
/// node of its own).
fn captured(n: Node, mark: bool) -> Node {
    let n = if matches!(n, Node::Sub(_)) { Node::Cat(vec![Node::Empty, n]) } else { n };
    if mark { Node::Sub(Box::new(n)) } else { n }
}

struct Parser<'a> {
    s: &'a [u8],
    at: usize,
    /// Groups open and not yet ended.
    depth: u32,
    flags: u8,
    /// Whether an inline flag group set flags to something new.
    changed: bool,
    /// Capturing groups opened so far.
    groups: u32,
    /// The digit of every back reference met (`\0` counts as one).
    refs: Vec<u32>,
    /// Whether a bound other than `{0}` carried approximate-matching
    /// settings.
    approx: bool,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.at).copied()
    }

    fn peek_at(&self, k: usize) -> Option<u8> {
        self.s.get(self.at + k).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.at += 1;
        Some(b)
    }

    fn icase(&self) -> bool {
        self.flags & ICASE != 0
    }

    /// Branches separated by `|`, up to the end or a `)` that ended a
    /// branch, which this takes.
    fn alt(&mut self) -> Result<Node, Fail> {
        let mut branches = vec![self.branch()?];
        loop {
            match self.peek() {
                Some(b'|') => {
                    self.at += 1;
                    branches.push(self.branch()?);
                }
                Some(b')') => {
                    self.at += 1;
                    break;
                }
                _ => break,
            }
        }
        Ok(if branches.len() == 1 { branches.pop().expect("one") } else { Node::Alt(branches) })
    }

    /// Pieces up to `|`, the end, or a `)` while a group is open (which
    /// ends the group's count of depth here and is left for [`Self::alt`]).
    fn branch(&mut self) -> Result<Node, Fail> {
        let mut items = Vec::new();
        loop {
            match self.peek() {
                None | Some(b'|') => break,
                Some(b')') if self.depth > 0 => {
                    self.depth -= 1;
                    break;
                }
                _ => {}
            }
            let atom = if matches!(self.peek(), Some(b'*' | b'+' | b'?' | b'{')) && items.is_empty()
            {
                // a count with nothing before it repeats the empty string
                Node::Empty
            } else {
                self.atom()?
            };
            items.push(self.counted(atom)?);
        }
        Ok(match items.len() {
            0 => Node::Empty,
            1 => items.pop().expect("one"),
            _ => Node::Cat(items),
        })
    }

    /// `atom` with the counts after it. Counts stack: a `{…}` may follow
    /// any count, and after a lazy mark (`?`, dropped: it changes which
    /// match is found, never whether one is) any count may; a `*` or `+`
    /// straight after a count is refused.
    fn counted(&mut self, atom: Node) -> Result<Node, Fail> {
        let mut node = atom;
        loop {
            let (min, max) = match self.peek() {
                Some(b'*') => (0, None),
                Some(b'+') => (1, None),
                Some(b'?') => (0, Some(1)),
                Some(b'{') => {
                    self.at += 1;
                    node = self.brace(node)?;
                    if !self.after_count()? {
                        return Ok(node);
                    }
                    continue;
                }
                _ => return Ok(node),
            };
            self.at += 1;
            node = Node::Rep(Box::new(node), min, max);
            if !self.after_count()? {
                return Ok(node);
            }
        }
    }

    /// After a count: whether another count follows.
    fn after_count(&mut self) -> Result<bool, Fail> {
        if self.peek() == Some(b'?') {
            self.at += 1;
            return Ok(matches!(self.peek(), Some(b'*' | b'+' | b'?' | b'{')));
        }
        match self.peek() {
            Some(b'{') => Ok(true),
            Some(b'*' | b'+') => Err(REPEAT),
            _ => Ok(false),
        }
    }

    /// `{m}`, `{m,}`, `{,n}`, `{m,n}`, the `{` already read. Redis's engine
    /// also reads approximate-matching settings here (`+n -n #n ~n`, spaces,
    /// `<n`, `Ni Nd Ns`) and then ignores them, so they parse and mean
    /// nothing; a bound of settings alone repeats once.
    fn brace(&mut self, atom: Node) -> Result<Node, Fail> {
        let open = self.at;
        let mut min = self.number();
        let mut max = min;
        if self.peek() == Some(b',') {
            min = Some(min.unwrap_or(0));
            self.at += 1;
            max = self.number();
        }
        if max.is_some_and(|m| min.is_some_and(|n| n > m)) {
            return Err(CONTENTS);
        }
        if min.is_some_and(|m| m > COUNT_MAX) || max.is_some_and(|m| m > COUNT_MAX) {
            return Err("Maximum repetition in {} larger than 255");
        }
        let approx = self.approx_settings()?;
        if self.at >= self.s.len() {
            return Err(BRACE);
        }
        if self.at == open || self.peek() != Some(b'}') {
            return Err(CONTENTS);
        }
        self.at += 1;
        self.approx |= approx && (min, max) != (Some(0), Some(0));
        Ok(match (min, max) {
            (Some(0), Some(0)) => Node::Empty,
            (None, None) => Node::Rep(Box::new(atom), 1, Some(1)),
            (min, max) => Node::Rep(Box::new(atom), min.unwrap_or(0), max),
        })
    }

    /// The approximate-matching settings after a bound's counts, read and
    /// dropped; whether there was one. Each part is read while at least two
    /// bytes are left.
    fn approx_settings(&mut self) -> Result<bool, Fail> {
        let (mut counts, mut costs, mut any) = (false, false, false);
        loop {
            let start = self.at;
            if !counts {
                counts = self.approx_counts(&mut any);
            }
            if !costs {
                costs = self.approx_costs(&mut any)?;
            }
            if self.at == start {
                return Ok(any || counts || costs);
            }
        }
    }

    /// The edit counts (`+n -n #n ~n`); whether one of `+ - #` was read.
    /// `any` is set by `~` too.
    fn approx_counts(&mut self, any: &mut bool) -> bool {
        let mut counts = false;
        while self.at + 1 < self.s.len() {
            match self.s[self.at] {
                b'+' | b'-' | b'#' => {
                    self.at += 1;
                    self.number();
                    counts = true;
                }
                b'~' => {
                    self.at += 1;
                    self.number();
                    *any = true;
                }
                b',' | b' ' => self.at += 1,
                _ => break,
            }
        }
        counts
    }

    /// The edit costs (`ni nd ns`, `<n`); whether a cost was read. `any`
    /// is set by `<` too.
    fn approx_costs(&mut self, any: &mut bool) -> Result<bool, Fail> {
        let mut costs = false;
        while self.at + 1 < self.s.len() {
            match self.s[self.at] {
                b'+' | b' ' => self.at += 1,
                b'<' => {
                    self.at += 1;
                    while self.peek() == Some(b' ') {
                        self.at += 1;
                    }
                    self.number();
                    *any = true;
                }
                b',' => {
                    self.at += 1;
                    break;
                }
                b'0'..=b'9' => {
                    self.number();
                    match self.peek() {
                        Some(b'i' | b'd' | b's') => {
                            self.at += 1;
                            costs = true;
                        }
                        _ => return Err(CONTENTS),
                    }
                }
                _ => break,
            }
        }
        Ok(costs)
    }

    /// Decimal digits, saturating; `None` when there are none.
    fn number(&mut self) -> Option<u32> {
        let start = self.at;
        let mut n: u32 = 0;
        while let Some(d @ b'0'..=b'9') = self.peek() {
            n = n.saturating_mul(10).saturating_add(u32::from(d - b'0'));
            self.at += 1;
        }
        (self.at > start).then_some(n)
    }

    fn atom(&mut self) -> Result<Node, Fail> {
        let b = self.bump().expect("the caller peeked");
        Ok(match b {
            b'(' => return self.group(),
            b'[' => self.bracket()?,
            b'.' => {
                let mut all = ByteSet::ALL;
                if self.flags & NEWLINE != 0 {
                    all = all.without(b'\n');
                }
                Node::Set(all, Kind::Other)
            }
            b'^' => Node::Assert(Assert::Start),
            b'$' => Node::Assert(Assert::End),
            b'\\' => self.escape()?,
            b => self.literal(b),
        })
    }

    /// One byte; under `icase` a letter stands for both its cases.
    fn literal(&self, b: u8) -> Node {
        if self.icase() && b.is_ascii_alphabetic() {
            Node::Set(ByteSet::of([b]).folded(), Kind::Pair(b.to_ascii_lowercase()))
        } else {
            Node::Set(ByteSet::of([b]), Kind::Byte(b))
        }
    }

    /// After `(`: a group, `(?:…)`, `(?flags:…)`, or `(?flags)` / `(?#…)`,
    /// which parse the rest as their atom without opening a group.
    fn group(&mut self) -> Result<Node, Fail> {
        if self.peek() != Some(b'?') {
            self.depth += 1;
            self.groups += 1;
            let inner = self.alt()?;
            return Ok(captured(inner, true));
        }
        self.at += 1;
        let (outer, mut flags, mut on) = (self.flags, self.flags, true);
        if self.peek() == Some(b':') {
            self.at += 1;
            self.depth += 1;
            return self.alt();
        }
        loop {
            let bit = match self.bump() {
                Some(b'i') => ICASE,
                Some(b'n') => NEWLINE,
                Some(b'r') => RIGHT,
                Some(b'U') => UNGREEDY,
                Some(b'-') => {
                    on = false;
                    continue;
                }
                Some(b'#') => {
                    let close = self.s[self.at..].iter().position(|&c| c == b')').ok_or(BADPAT)?;
                    self.at += close + 1;
                    break;
                }
                Some(b')') => break,
                Some(b':') => {
                    self.depth += 1;
                    break;
                }
                _ => return Err(BADPAT),
            };
            flags = if on { flags | bit } else { flags & !bit };
        }
        self.changed |= flags != outer;
        self.flags = flags;
        let rest = self.alt();
        self.flags = outer;
        rest
    }

    /// After `\`.
    fn escape(&mut self) -> Result<Node, Fail> {
        let b = self.bump().ok_or("Trailing backslash")?;
        let class = |set: ByteSet| Node::Set(set, Kind::Other);
        Ok(match b {
            b'0'..=b'9' => {
                self.refs.push(u32::from(b - b'0'));
                Node::Empty
            }
            b'w' => class(word_set()),
            b'W' => class(word_set().not()),
            b's' => class(space_set()),
            b'S' => class(space_set().not()),
            b'd' => class(ByteSet::of(b'0'..=b'9')),
            b'D' => class(ByteSet::of(b'0'..=b'9').not()),
            b'b' => Node::Assert(Assert::Boundary),
            b'B' => Node::Assert(Assert::NotBoundary),
            b'<' => Node::Assert(Assert::WordStart),
            b'>' => Node::Assert(Assert::WordEnd),
            b'x' => return self.hex(),
            b'n' => self.literal(b'\n'),
            b't' => self.literal(b'\t'),
            b'r' => self.literal(b'\r'),
            b'f' => self.literal(0x0c),
            b'e' => self.literal(0x1b),
            b'a' => self.literal(0x07),
            other => self.literal(other),
        })
    }

    /// After `\x`: up to two hex digits, or any number in braces. A value
    /// past one byte matches no byte.
    fn hex(&mut self) -> Result<Node, Fail> {
        let digit = |c: u8| (c as char).to_digit(16);
        let mut v: u32 = 0;
        if self.peek() == Some(b'{') {
            self.at += 1;
            loop {
                match self.bump() {
                    Some(b'}') => break,
                    Some(c) => v = v.saturating_mul(16).saturating_add(digit(c).ok_or(BRACE)?),
                    None => return Err(BRACE),
                }
            }
        } else {
            for _ in 0..2 {
                let Some(d) = self.peek().and_then(digit) else { break };
                v = v * 16 + d;
                self.at += 1;
            }
        }
        // a byte given in hex is that byte: case folding leaves it alone
        // (though the literal fast path still compares it folded)
        Ok(match u8::try_from(v) {
            Ok(b) => Node::Set(ByteSet::of([b]), Kind::Byte(b)),
            Err(_) => Node::Set(ByteSet::default(), Kind::Other),
        })
    }
}

fn word_set() -> ByteSet {
    ByteSet::of((b'a'..=b'z').chain(b'A'..=b'Z').chain(b'0'..=b'9').chain(*b"_"))
}
