//! The literal fast path. The top-level concatenation is cut into
//! pieces (through captured groups), a `^` first and a `$` last are taken
//! off, and what is left must be either one piece whose every alternative
//! is a string of single bytes, or several pieces each a single byte. Such
//! a pattern is a set of literal strings compared against the whole value:
//! equal (`^…$`), a prefix (`^…`), a suffix (`…$`) or contained. Under
//! `NOCASE` every byte of it is compared folded, a letter or not.

use super::{Assert, Kind, Node};

/// How the literals are held against a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Exact,
    Prefix,
    Suffix,
    Contains,
}

/// A pattern answered by comparing literal strings.
pub(crate) struct Plan {
    mode: Mode,
    lits: Vec<Vec<u8>>,
    nocase: bool,
}

impl Plan {
    pub(super) fn is_match(&self, s: &[u8]) -> bool {
        let same =
            |a: &[u8], b: &[u8]| if self.nocase { a.eq_ignore_ascii_case(b) } else { a == b };
        self.lits.iter().any(|l| match self.mode {
            Mode::Exact => same(s, l),
            Mode::Prefix => s.len() >= l.len() && same(&s[..l.len()], l),
            Mode::Suffix => s.len() >= l.len() && same(&s[s.len() - l.len()..], l),
            Mode::Contains => s.windows(l.len()).any(|w| same(w, l)),
        })
    }
}

/// The plan for `root`, when it reduces to literals.
pub(super) fn plan(root: &Node, nocase: bool) -> Option<Plan> {
    let mut pieces = Vec::new();
    flatten(root, &mut pieces);
    let mut body = &pieces[..];
    let bol = matches!(body.first(), Some(Node::Assert(Assert::Start)));
    if bol {
        body = &body[1..];
    }
    let eol = matches!(body.last(), Some(Node::Assert(Assert::End)));
    if eol {
        body = &body[..body.len() - 1];
    }
    let lits = match body {
        [] => return None,
        [one] => {
            let mut alts = Vec::new();
            alternatives(one, nocase, &mut alts);
            let mut lits = Vec::with_capacity(alts.len());
            for alt in alts {
                let mut buf = Vec::new();
                if !literal(alt, nocase, &mut buf) || buf.is_empty() {
                    return None;
                }
                lits.push(buf);
            }
            lits
        }
        many => {
            let mut buf = Vec::new();
            for piece in many {
                if !literal(Alt::Node(piece), nocase, &mut buf) {
                    return None;
                }
            }
            vec![buf]
        }
    };
    let mode = match (bol, eol) {
        (true, true) => Mode::Exact,
        (true, false) => Mode::Prefix,
        (false, true) => Mode::Suffix,
        (false, false) => Mode::Contains,
    };
    Some(Plan { mode, lits, nocase })
}

/// The concatenated pieces of `n`, through captured groups.
pub(super) fn flatten<'a>(n: &'a Node, out: &mut Vec<&'a Node>) {
    match n {
        Node::Cat(items) => items.iter().for_each(|i| flatten(i, out)),
        Node::Sub(inner) if matches!(**inner, Node::Cat(_)) => flatten(inner, out),
        other => out.push(other),
    }
}

/// The alternatives of a piece: branches of a union, bytes of a list.
fn alternatives<'a>(n: &'a Node, nocase: bool, out: &mut Vec<Alt<'a>>) {
    match n {
        Node::Alt(branches) => branches.iter().for_each(|b| alternatives(b, nocase, out)),
        Node::Sub(inner) => alternatives(inner, nocase, out),
        Node::Set(set, Kind::List(n)) if !is_case_pair(set, *n, nocase) => {
            out.extend((0..=255u8).filter(|&b| set.has(b)).map(Alt::Byte));
        }
        other => out.push(Alt::Node(other)),
    }
}

/// One alternative: a subtree, or one byte of a bracket list.
#[derive(Clone, Copy)]
enum Alt<'a> {
    Node(&'a Node),
    Byte(u8),
}

/// Append the bytes of a literal string to `buf`; false when it is not one.
fn literal(alt: Alt<'_>, nocase: bool, buf: &mut Vec<u8>) -> bool {
    match alt {
        Alt::Byte(b) => {
            buf.push(fold(b, nocase));
            true
        }
        Alt::Node(n) => literal_node(n, nocase, buf),
    }
}

/// [`literal`] for a subtree.
fn literal_node(n: &Node, nocase: bool, buf: &mut Vec<u8>) -> bool {
    match n {
        Node::Cat(items) => items.iter().all(|i| literal_node(i, nocase, buf)),
        Node::Sub(inner) => literal_node(inner, nocase, buf),
        Node::Set(_, Kind::Byte(b)) => {
            buf.push(fold(*b, nocase));
            true
        }
        Node::Set(_, Kind::Pair(b)) if nocase => {
            buf.push(*b);
            true
        }
        Node::Set(set, Kind::List(n)) if is_case_pair(set, *n, nocase) => {
            buf.push(set.first().expect("two cases").to_ascii_lowercase());
            true
        }
        _ => false,
    }
}

/// A two-item list of one letter's two cases, which folding treats as one
/// byte.
fn is_case_pair(set: &super::ByteSet, items: u32, nocase: bool) -> bool {
    nocase
        && items == 2
        && set
            .first()
            .is_some_and(|b| b.is_ascii_alphabetic() && *set == super::ByteSet::of([b]).folded())
}

fn fold(b: u8, nocase: bool) -> u8 {
    if nocase { b.to_ascii_lowercase() } else { b }
}
