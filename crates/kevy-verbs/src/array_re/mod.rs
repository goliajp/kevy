//! The regular expressions of `ARGREP … RE`: POSIX extended syntax with
//! the extensions Redis accepts (`\w \s \d` and their negations, `\b \B
//! \< \>`, `\xHH` and `\x{H…}`, `(?:…)`, inline `(?i)` / `(?n)` / `(?U)`
//! flags, `(?#…)` comments, lazy suffixes), over bytes in the C locale,
//! with Redis's error texts. Back references are refused.
//!
//! Matching works on sets of positions: every node maps the set of
//! positions a match of it may start at to the set it may end at, one bit
//! per position. A repetition iterates to a fixed point, so a nested count
//! like `((a{255}){255}){255}` costs at most a pass per position instead
//! of a copy of the pattern per count, and no pattern can make a match
//! cost more than `nodes × positions` passes over a bitmap of the value.
//!
//! Redis's engine first tries a literal fast path (`litopt`): a pattern
//! that reduces to a set of literal byte strings, with `^` / `$` at most
//! at its ends, is answered by comparing bytes against the whole value.
//! Every other pattern goes to the full matcher, where `$` holds wherever
//! the next byte is NUL or the value ends (a NUL reads as the end of the
//! string). Both are kept, so a value holding NUL bytes is answered as
//! Redis answers it.

mod litopt;
mod matcher;
mod parse;
mod prefilter;

/// A set of bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ByteSet([u64; 4]);

impl ByteSet {
    pub(crate) const ALL: ByteSet = ByteSet([u64::MAX; 4]);

    pub(crate) fn of(bytes: impl IntoIterator<Item = u8>) -> ByteSet {
        let mut s = ByteSet::default();
        for b in bytes {
            s.add(b);
        }
        s
    }

    pub(crate) fn add(&mut self, b: u8) {
        self.0[usize::from(b >> 6)] |= 1 << (b & 63);
    }

    pub(crate) fn has(&self, b: u8) -> bool {
        self.0[usize::from(b >> 6)] & (1 << (b & 63)) != 0
    }

    pub(crate) fn without(mut self, b: u8) -> ByteSet {
        self.0[usize::from(b >> 6)] &= !(1 << (b & 63));
        self
    }

    /// The lowest byte in the set.
    pub(crate) fn first(&self) -> Option<u8> {
        (0..=255u8).find(|&b| self.has(b))
    }

    pub(crate) fn union(self, o: ByteSet) -> ByteSet {
        ByteSet([self.0[0] | o.0[0], self.0[1] | o.0[1], self.0[2] | o.0[2], self.0[3] | o.0[3]])
    }

    pub(crate) fn not(self) -> ByteSet {
        ByteSet([!self.0[0], !self.0[1], !self.0[2], !self.0[3]])
    }

    /// The set with each ASCII letter's other case added.
    pub(crate) fn folded(self) -> ByteSet {
        let mut s = self;
        for b in b'a'..=b'z' {
            if self.has(b) || self.has(b.to_ascii_uppercase()) {
                s.add(b);
                s.add(b.to_ascii_uppercase());
            }
        }
        s
    }
}

/// The bytes `\w` matches: letters, digits and `_`.
fn word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// A zero-width test at a position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Assert {
    /// `^`: the start of the value.
    Start,
    /// `$`: the end, or a NUL byte next (see the module doc).
    End,
    /// `\b`
    Boundary,
    /// `\B`
    NotBoundary,
    /// `\<`
    WordStart,
    /// `\>`
    WordEnd,
}

/// What a byte set is in the tree Redis's engine builds, which decides
/// whether a pattern can take the literal fast path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// One byte.
    Byte(u8),
    /// A letter under case folding: both cases, held as the lower one.
    Pair(u8),
    /// A bracket listing this many single bytes (both cases of a letter
    /// counting twice under folding), or a negation leaving only single
    /// bytes.
    List(u32),
    /// Anything else: `.`, a class, a range.
    Other,
}

/// A parsed pattern.
#[derive(Clone, Debug)]
pub(crate) enum Node {
    Empty,
    Set(ByteSet, Kind),
    Assert(Assert),
    Cat(Vec<Node>),
    Alt(Vec<Node>),
    /// The node repeated `min` to `max` times (`None`: no upper bound).
    Rep(Box<Node>, u32, Option<u32>),
    /// A captured group.
    Sub(Box<Node>),
}

/// A compiled `RE` predicate.
pub(crate) enum Re {
    Literal(litopt::Plan),
    /// The pattern, and a run of bytes any match must contain.
    Full(Node, Option<prefilter::Must>),
}

impl Re {
    /// Compile `pat`; the whole error reply's text when it is refused.
    pub(crate) fn compile(pat: &[u8], nocase: bool) -> Result<Re, String> {
        let parsed = parse::parse(pat, nocase)?;
        let plan = (!parsed.inline_flags).then(|| litopt::plan(&parsed.root, nocase)).flatten();
        Ok(match plan {
            Some(plan) => Re::Literal(plan),
            None => {
                let must = prefilter::Must::of(&parsed.root);
                Re::Full(parsed.root, must)
            }
        })
    }

    /// Whether the pattern matches somewhere in `s`.
    pub(crate) fn is_match(&self, s: &[u8]) -> bool {
        match self {
            Re::Literal(plan) => plan.is_match(s),
            Re::Full(root, must) => {
                must.as_ref().is_none_or(|m| m.in_value(s)) && matcher::found(root, s)
            }
        }
    }
}

#[cfg(test)]
mod tests;
