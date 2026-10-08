//! Bracket expressions: the items in the order Redis's engine lists
//! them, the named classes, and negation as that engine computes it.

use super::super::{ByteSet, Kind, Node};
use super::{BRACKET, Fail, Parser, RANGE};

impl Parser<'_> {
    /// After `[`: a bracket expression, read item by item in this order: a
    /// range (any byte, then `-`, then any byte but `]`), `[.` / `[=`
    /// (refused), `[:name:`, a single byte. A `-` read as a single byte
    /// anywhere but first or last is refused, as a range sharing an end.
    pub(super) fn bracket(&mut self) -> Result<Node, Fail> {
        let negate = self.peek() == Some(b'^');
        if negate {
            self.at += 1;
        }
        let start = self.at;
        // the items in the order Redis's engine lists them, and whether
        // every one so far is a single byte
        let (mut items, mut listed) = (Vec::new(), true);
        loop {
            let Some(b) = self.peek() else { return Err(BRACKET) };
            if b == b']' && self.at > start {
                self.at += 1;
                break;
            }
            let (next, after) = (self.peek_at(1), self.peek_at(2));
            if next == Some(b'-') && after.is_some_and(|c| c != b']') {
                let hi = after.expect("checked");
                if b > hi {
                    return Err(RANGE);
                }
                self.at += 3;
                listed &= b == hi;
                self.item(&mut items, b, hi);
            } else if b == b'[' && matches!(next, Some(b'.' | b'=')) {
                return Err("Unknown collating element");
            } else if b == b'[' && next == Some(b':') {
                self.at += 2;
                let mut class = self.class_name()?;
                if self.icase() {
                    class = class.folded();
                }
                items.extend(runs(class));
                listed = false;
                if self.at > self.s.len() {
                    // the name ran to the end: the expression is taken as closed
                    break;
                }
            } else {
                if b == b'-' && next.is_some_and(|c| c != b']') && self.at != start {
                    return Err(RANGE);
                }
                self.at += 1;
                self.item(&mut items, b, b);
            }
        }
        Ok(if negate { negated(&items) } else { listed_set(&items, listed) })
    }

    /// List the item `lo..=hi`, then under icase each run of its letters in
    /// the other case.
    fn item(&self, items: &mut Vec<(u8, u8)>, lo: u8, hi: u8) {
        items.push((lo, hi));
        if !self.icase() {
            return;
        }
        let mut c = lo;
        loop {
            let other = |c: u8| {
                if c.is_ascii_lowercase() { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() }
            };
            if c.is_ascii_alphabetic() {
                let (first, lower) = (other(c), c.is_ascii_lowercase());
                let mut last = first;
                while c < hi
                    && (c + 1).is_ascii_alphabetic()
                    && (c + 1).is_ascii_lowercase() == lower
                {
                    c += 1;
                    last = other(c);
                }
                items.push((first, last));
            }
            if c >= hi {
                break;
            }
            c += 1;
        }
    }

    /// After `[:`: the name up to the next `:`, then two bytes skipped
    /// (`:` and, normally, `]`).
    fn class_name(&mut self) -> Result<ByteSet, Fail> {
        const UNKNOWN: Fail = "Unknown character class name";
        let rest = &self.s[self.at..];
        let len = rest.iter().position(|&c| c == b':').ok_or(UNKNOWN)?;
        // a name is looked up from at most its first 63 bytes
        let name = &rest[..len.min(63)];
        self.at += len + 2;
        let set = match name {
            b"alpha" => ByteSet::of((b'a'..=b'z').chain(b'A'..=b'Z')),
            b"digit" => ByteSet::of(b'0'..=b'9'),
            b"alnum" => ByteSet::of((b'a'..=b'z').chain(b'A'..=b'Z').chain(b'0'..=b'9')),
            b"space" => space_set(),
            b"upper" => ByteSet::of(b'A'..=b'Z'),
            b"lower" => ByteSet::of(b'a'..=b'z'),
            b"punct" => ByteSet::of((0x21..=0x7e).filter(|c: &u8| !c.is_ascii_alphanumeric())),
            b"print" => ByteSet::of(0x20..=0x7e),
            b"graph" => ByteSet::of(0x21..=0x7e),
            b"cntrl" => ByteSet::of((0..=0x1f).chain([0x7f])),
            b"xdigit" => ByteSet::of((b'0'..=b'9').chain(b'a'..=b'f').chain(b'A'..=b'F')),
            _ => return Err(UNKNOWN),
        };
        Ok(set)
    }
}

/// The set of `items`; a list of single bytes when `listed`.
fn listed_set(items: &[(u8, u8)], listed: bool) -> Node {
    let set = items.iter().fold(ByteSet::default(), |s, &(lo, hi)| s.union(ByteSet::of(lo..=hi)));
    let kind = match (listed, items.len()) {
        (true, 1) => Kind::Byte(items[0].0),
        (true, n) => Kind::List(n as u32),
        (false, _) => Kind::Other,
    };
    Node::Set(set, kind)
}

/// The runs of consecutive bytes in `set`, lowest first.
fn runs(set: ByteSet) -> Vec<(u8, u8)> {
    let mut out: Vec<(u8, u8)> = Vec::new();
    for b in (0..=255u8).filter(|&b| set.has(b)) {
        match out.last_mut() {
            Some((_, hi)) if *hi + 1 == b => *hi = b,
            _ => out.push((b, b)),
        }
    }
    out
}

/// A negated bracket: the gaps between its items, worked out the way
/// Redis's engine does. Items are taken by their low end (a stable sort),
/// and an item starting inside an earlier one only extends the overlap
/// mark, never the start of the next gap, so `[^a-cb-d]` leaves `d` in.
fn negated(items: &[(u8, u8)]) -> Node {
    let mut sorted = items.to_vec();
    sorted.sort_by_key(|&(lo, _)| lo);
    let (mut lo_mark, mut hi_mark) = (0u32, 0u32);
    let mut gaps: Vec<(u32, u32)> = Vec::new();
    for (lo, hi) in sorted.into_iter().map(|(a, b)| (u32::from(a), u32::from(b))) {
        if lo < hi_mark {
            hi_mark = hi_mark.max(hi + 1);
        } else {
            if lo > lo_mark {
                gaps.push((lo_mark, lo - 1));
            }
            lo_mark = hi + 1;
            hi_mark = hi + 1;
        }
    }
    gaps.push((lo_mark, 255));
    let mut set = ByteSet::default();
    for &(lo, hi) in &gaps {
        if lo <= hi {
            set = set.union(ByteSet::of(lo as u8..=hi as u8));
        }
    }
    let kind = match gaps.iter().all(|&(lo, hi)| lo == hi) {
        true if gaps.len() == 1 => Kind::Byte(gaps[0].0 as u8),
        true => Kind::List(gaps.len() as u32),
        false => Kind::Other,
    };
    Node::Set(set, kind)
}

pub(super) fn space_set() -> ByteSet {
    ByteSet::of([b' ', b'\t', b'\n', 0x0b, 0x0c, b'\r'])
}
