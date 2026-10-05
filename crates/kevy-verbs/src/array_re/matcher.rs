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

/// Whether `root` matches somewhere in `s`. A value shorter than 64 bytes
/// keeps every set of positions in one word, allocating nothing.
pub(super) fn found(root: &Node, s: &[u8]) -> bool {
    if s.len() < 64 {
        Matcher::<u64> { s, n: s.len() + 1, at: core::marker::PhantomData }.found(root)
    } else {
        Matcher::<Wide> { s, n: s.len() + 1, at: core::marker::PhantomData }.found(root)
    }
}

/// [`found`] on the many-word sets whatever the length, so a test can
/// hold the one-word sets against them.
#[cfg(test)]
pub(super) fn found_wide(root: &Node, s: &[u8]) -> bool {
    Matcher::<Wide> { s, n: s.len() + 1, at: core::marker::PhantomData }.found(root)
}

struct Matcher<'a, B> {
    s: &'a [u8],
    /// Positions `0..n`, `n` being one past the last byte.
    n: usize,
    at: core::marker::PhantomData<B>,
}

impl<B: Positions> Matcher<'_, B> {
    /// Whether `root` matches somewhere.
    fn found(&self, root: &Node) -> bool {
        let all = B::full(self.n);
        !self.zero(root, &all).is_empty() || !self.reading(root, &all).is_empty()
    }

    /// Every end of `n` from `from`.
    fn ends(&self, n: &Node, from: &B) -> B {
        let mut out = self.reading(n, from);
        out.or(&self.zero(n, from));
        out
    }

    /// The positions of `from` where `n` matches empty, its canonical way.
    fn zero(&self, n: &Node, from: &B) -> B {
        let mut out = B::empty(self.n);
        if nullable(n) {
            for p in from.ones().filter(|&p| self.empty_at(n, p)) {
                out.set(p);
            }
        }
        out
    }

    /// The ends of matches of `n` from `from` that read at least one byte.
    fn reading(&self, n: &Node, from: &B) -> B {
        match n {
            Node::Empty | Node::Assert(_) => B::empty(self.n),
            Node::Set(set, _) => {
                let mut out = B::empty(self.n);
                for p in from.ones().filter(|&p| p < self.s.len() && set.has(self.s[p])) {
                    out.set(p + 1);
                }
                out
            }
            Node::Sub(inner) => self.reading(inner, from),
            Node::Alt(branches) => {
                let mut out = B::empty(self.n);
                for b in branches {
                    out.or(&self.reading(b, from));
                }
                out
            }
            Node::Cat(items) => {
                // ends so far reached without reading, and after reading
                let (mut quiet, mut read) = (from.clone(), B::empty(self.n));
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
    fn repeat(&self, inner: &Node, min: u32, max: Option<u32>, from: &B) -> B {
        if max == Some(0) {
            return B::empty(self.n);
        }
        let (mut quiet, mut read) = (from.clone(), B::empty(self.n));
        for _ in 0..min {
            let mut next = self.reading(inner, &quiet);
            next.or(&self.ends(inner, &read));
            let still = self.zero(inner, &quiet);
            // a round that changes nothing would repeat forever
            if still == quiet && next == read {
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

/// A set of positions in a value.
trait Positions: Clone + PartialEq {
    /// No position of `0..n`.
    fn empty(n: usize) -> Self;
    /// Every position of `0..n`.
    fn full(n: usize) -> Self;
    fn set(&mut self, p: usize);
    fn is_empty(&self) -> bool;
    fn or(&mut self, o: &Self);
    /// The positions in `self` and not in `o`.
    fn minus(&self, o: &Self) -> Self;
    fn ones(&self) -> impl Iterator<Item = usize>;
}

impl Positions for u64 {
    fn empty(_: usize) -> u64 {
        0
    }

    fn full(n: usize) -> u64 {
        // n is 1..=64: a value of up to 63 bytes
        u64::MAX >> (64 - n)
    }

    fn set(&mut self, p: usize) {
        *self |= 1 << p;
    }

    fn is_empty(&self) -> bool {
        *self == 0
    }

    fn or(&mut self, o: &u64) {
        *self |= o;
    }

    fn minus(&self, o: &u64) -> u64 {
        self & !o
    }

    fn ones(&self) -> impl Iterator<Item = usize> {
        bits_of(*self, 0)
    }
}

/// Positions of a value of 64 bytes or more, one bit each.
#[derive(Clone, PartialEq)]
struct Wide(Vec<u64>);

impl Positions for Wide {
    fn empty(n: usize) -> Wide {
        Wide(vec![0; n.div_ceil(64)])
    }

    fn full(n: usize) -> Wide {
        let mut w = Wide(vec![u64::MAX; n.div_ceil(64)]);
        let tail = n % 64;
        if tail != 0 {
            *w.0.last_mut().expect("at least one position") = (1 << tail) - 1;
        }
        w
    }

    fn set(&mut self, p: usize) {
        self.0[p / 64] |= 1 << (p % 64);
    }

    fn is_empty(&self) -> bool {
        self.0.iter().all(|&w| w == 0)
    }

    fn or(&mut self, o: &Wide) {
        self.0.iter_mut().zip(&o.0).for_each(|(a, b)| *a |= b);
    }

    fn minus(&self, o: &Wide) -> Wide {
        Wide(self.0.iter().zip(&o.0).map(|(a, b)| a & !b).collect())
    }

    fn ones(&self) -> impl Iterator<Item = usize> {
        self.0.iter().enumerate().flat_map(|(i, &w)| bits_of(w, i * 64))
    }
}

/// The set bits of `w`, each plus `base`, lowest first.
fn bits_of(mut w: u64, base: usize) -> impl Iterator<Item = usize> {
    core::iter::from_fn(move || {
        (w != 0).then(|| {
            let b = w.trailing_zeros() as usize;
            w &= w - 1;
            base + b
        })
    })
}
