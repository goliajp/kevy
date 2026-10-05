//! The full matcher, on sets of positions. Each node maps the positions a
//! match of it may start at to two sets of end positions: those reached
//! without reading a byte, and those reached after reading at least one.
//!
//! Crossing a node without reading takes one way only, its canonical
//! empty match, as Redis's engine does: an alternation goes through its
//! first branch that can match empty, a repetition through the empty
//! match of what it repeats (so `(\<)?` still asserts, and `\>|` does not
//! match an empty value). A repetition iterates to a fixed point, so a
//! nested count like `((a{255}){255}){255}` costs at most a pass per
//! position, never a copy of the pattern per count.

use super::{Assert, Node, word};

pub(super) struct Matcher<'a> {
    pub(super) s: &'a [u8],
}

impl Matcher<'_> {
    /// Whether `root` matches somewhere.
    pub(super) fn found(&self, root: &Node) -> bool {
        let mut all = Bits::empty(self.s.len() + 1);
        all.fill();
        !self.zero(root, &all).is_empty() || !self.reading(root, &all).is_empty()
    }

    /// Every end of `n` from `from`.
    fn ends(&self, n: &Node, from: &Bits) -> Bits {
        let mut out = self.reading(n, from);
        out.or(&self.zero(n, from));
        out
    }

    /// The positions of `from` where `n` matches empty, its canonical way.
    fn zero(&self, n: &Node, from: &Bits) -> Bits {
        let mut out = Bits::empty(from.1);
        if nullable(n) {
            for p in from.ones().filter(|&p| self.empty_at(n, p)) {
                out.set(p);
            }
        }
        out
    }

    /// The ends of matches of `n` from `from` that read at least one byte.
    fn reading(&self, n: &Node, from: &Bits) -> Bits {
        match n {
            Node::Empty | Node::Assert(_) => Bits::empty(from.1),
            Node::Set(set, _) => {
                let mut out = Bits::empty(from.1);
                for p in from.ones().filter(|&p| p < self.s.len() && set.has(self.s[p])) {
                    out.set(p + 1);
                }
                out
            }
            Node::Sub(inner) => self.reading(inner, from),
            Node::Alt(branches) => {
                let mut out = Bits::empty(from.1);
                for b in branches {
                    out.or(&self.reading(b, from));
                }
                out
            }
            Node::Cat(items) => {
                // ends so far reached without reading, and after reading
                let (mut quiet, mut read) = (from.clone(), Bits::empty(from.1));
                for item in items {
                    let mut next = self.reading(item, &quiet);
                    next.or(&self.ends(item, &read));
                    quiet = self.zero(item, &quiet);
                    read = next;
                }
                read
            }
            Node::Rep(inner, min, max) => self.repeat(inner, *min, *max, from),
        }
    }

    /// The reading ends of `inner` repeated `min..=max` times. Rounds that
    /// read nothing take `inner`'s canonical empty match.
    fn repeat(&self, inner: &Node, min: u32, max: Option<u32>, from: &Bits) -> Bits {
        if max == Some(0) {
            return Bits::empty(from.1);
        }
        let (mut quiet, mut read) = (from.clone(), Bits::empty(from.1));
        for _ in 0..min {
            let mut next = self.reading(inner, &quiet);
            next.or(&self.ends(inner, &read));
            let still = self.zero(inner, &quiet);
            // a round that changes nothing would repeat forever
            if still.0 == quiet.0 && next.0 == read.0 {
                break;
            }
            quiet = still;
            read = next;
            if quiet.is_empty() && read.is_empty() {
                return read;
            }
        }
        // rounds past the minimum: a position reached sooner has rounds to
        // spare, so only positions not seen yet are carried on
        let mut seen = read.clone();
        let mut fresh = self.reading(inner, &quiet);
        fresh.or(&self.ends(inner, &read));
        let mut k = min;
        while max.is_none_or(|m| k < m) {
            let new = fresh.minus(&seen);
            if new.is_empty() {
                break;
            }
            seen.or(&new);
            fresh = self.ends(inner, &new);
            k += 1;
        }
        seen
    }

    /// Whether `n`'s canonical empty match holds at `p`.
    fn empty_at(&self, n: &Node, p: usize) -> bool {
        match n {
            Node::Empty => true,
            Node::Set(..) => false,
            Node::Assert(a) => self.holds(*a, p),
            Node::Cat(items) => items.iter().all(|i| self.empty_at(i, p)),
            Node::Alt(branches) => {
                branches.iter().find(|b| nullable(b)).is_some_and(|b| self.empty_at(b, p))
            }
            Node::Sub(inner) => self.empty_at(inner, p),
            Node::Rep(_, _, Some(0)) => true,
            Node::Rep(inner, min, _) if *min == 0 && !nullable(inner) => true,
            Node::Rep(inner, ..) => self.empty_at(inner, p),
        }
    }

    /// Whether `a` holds at position `p`. The byte before the start and
    /// the byte past the end read as NUL, as C strings end.
    fn holds(&self, a: Assert, p: usize) -> bool {
        let prev = if p == 0 { 0 } else { self.s[p - 1] };
        let next = self.s.get(p).copied().unwrap_or(0);
        match a {
            Assert::Start => p == 0,
            Assert::End => next == 0,
            Assert::Boundary => p == 0 || next == 0 || word(prev) != word(next),
            Assert::NotBoundary => p != 0 && next != 0 && word(prev) == word(next),
            Assert::WordStart => !word(prev) && word(next),
            Assert::WordEnd => word(prev) && !word(next),
        }
    }
}

/// Whether `n` can match the empty string, assertions aside.
fn nullable(n: &Node) -> bool {
    match n {
        Node::Empty | Node::Assert(_) => true,
        Node::Set(..) => false,
        Node::Cat(items) => items.iter().all(nullable),
        Node::Alt(branches) => branches.iter().any(nullable),
        Node::Sub(inner) => nullable(inner),
        Node::Rep(inner, min, max) => *min == 0 || *max == Some(0) || nullable(inner),
    }
}

/// A set of positions `0..=len`, one bit each.
#[derive(Clone)]
struct Bits(Vec<u64>, usize);

impl Bits {
    fn empty(n: usize) -> Bits {
        Bits(vec![0; n.div_ceil(64)], n)
    }

    fn fill(&mut self) {
        self.0.iter_mut().for_each(|w| *w = u64::MAX);
        let tail = self.1 % 64;
        if tail != 0 {
            *self.0.last_mut().expect("at least one position") = (1 << tail) - 1;
        }
    }

    fn set(&mut self, p: usize) {
        self.0[p / 64] |= 1 << (p % 64);
    }

    fn is_empty(&self) -> bool {
        self.0.iter().all(|&w| w == 0)
    }

    fn or(&mut self, o: &Bits) {
        self.0.iter_mut().zip(&o.0).for_each(|(a, b)| *a |= b);
    }

    /// The positions in `self` and not in `o`.
    fn minus(&self, o: &Bits) -> Bits {
        Bits(self.0.iter().zip(&o.0).map(|(a, b)| a & !b).collect(), self.1)
    }

    fn ones(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().enumerate().flat_map(|(i, &w)| {
            let mut w = w;
            core::iter::from_fn(move || {
                (w != 0).then(|| {
                    let b = w.trailing_zeros() as usize;
                    w &= w - 1;
                    i * 64 + b
                })
            })
        })
    }
}
