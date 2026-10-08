//! The chunk directory: live chunks sorted by number, held in leaves of
//! at most [`LEAF`] chunks so that adding or dropping a chunk moves at
//! most one leaf's entries, whatever the number of chunks.
//!
//! A lookup binary-searches a flat array of each leaf's first chunk
//! number, then guesses the position inside the leaf from the distance to
//! its first chunk (exact wherever the chunks are contiguous) and searches
//! only on a miss. Leaves that fill at either end of the directory start
//! a new leaf instead of splitting, so an array filled in index order is a
//! row of full leaves and the leaf follows from the chunk number too. An
//! array filled in random order ends with leaves split to between half and
//! full, so once its chunks become contiguous they are repacked into full
//! leaves; the check runs at most once per as many chunk insertions as
//! there are leaves, so a caller cannot force a repack per operation. Any
//! two neighbouring leaves are merged once one of them is under a quarter
//! full and both fit in one leaf.

use alloc::vec;
use alloc::vec::Vec;

use crate::body::Body;

/// Chunks per leaf.
const LEAF: usize = 256;

pub(crate) struct Chunk<V> {
    pub(crate) id: u64,
    pub(crate) body: Body<V>,
}

impl<V: Clone> Clone for Chunk<V> {
    fn clone(&self) -> Self {
        Self { id: self.id, body: self.body.clone() }
    }
}

/// A chunk's place: leaf, then position in the leaf.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pos(pub(crate) usize, pub(crate) usize);

pub(crate) struct Dir<V> {
    leaves: Vec<Vec<Chunk<V>>>,
    /// `leaves[i][0].id` for each leaf, searched without touching the leaves.
    firsts: Vec<u64>,
    len: usize,
    /// Chunks inserted since the last repack check.
    added: usize,
}

impl<V: Clone> Clone for Dir<V> {
    fn clone(&self) -> Self {
        Self {
            leaves: self.leaves.clone(),
            firsts: self.firsts.clone(),
            len: self.len,
            added: self.added,
        }
    }
}

impl<V> Dir<V> {
    pub(crate) const fn new() -> Self {
        Self { leaves: Vec::new(), firsts: Vec::new(), len: 0, added: 0 }
    }

    /// How many chunks.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn last(&self) -> Option<&Chunk<V>> {
        self.leaves.last().and_then(|l| l.last())
    }

    pub(crate) fn at(&self, p: Pos) -> &Chunk<V> {
        &self.leaves[p.0][p.1]
    }

    pub(crate) fn at_mut(&mut self, p: Pos) -> &mut Chunk<V> {
        &mut self.leaves[p.0][p.1]
    }

    /// Chunk `id`, or where it would go: the last leaf starting at or
    /// below `id` (the first leaf when none does).
    pub(crate) fn find(&self, id: u64) -> Result<Pos, Pos> {
        let Some(&first) = self.firsts.first() else { return Err(Pos(0, 0)) };
        if let Some(d) = id.checked_sub(first).and_then(|d| usize::try_from(d).ok())
            && let Some(c) = self.leaves.get(d / LEAF).and_then(|l| l.get(d % LEAF))
            && c.id == id
        {
            return Ok(Pos(d / LEAF, d % LEAF));
        }
        let li = self.leaf_of(id);
        let leaf = &self.leaves[li];
        if let Some(d) = id.checked_sub(self.firsts[li]).and_then(|d| usize::try_from(d).ok())
            && leaf.get(d).is_some_and(|c| c.id == id)
        {
            return Ok(Pos(li, d));
        }
        match leaf.binary_search_by_key(&id, |c| c.id) {
            Ok(at) => Ok(Pos(li, at)),
            Err(at) => Err(Pos(li, at)),
        }
    }

    /// The last leaf starting at or below `id`; 0 when none does.
    fn leaf_of(&self, id: u64) -> usize {
        self.firsts.partition_point(|&f| f <= id).saturating_sub(1)
    }

    /// The leaf where chunks numbered `lo` or more start.
    fn leaf_from(&self, lo: u64) -> usize {
        let li = self.leaf_of(lo);
        match self.leaves.get(li) {
            Some(l) if l[l.len() - 1].id < lo => li + 1,
            _ => li,
        }
    }

    /// Put `c` at `p`, a place [`find`](Self::find) returned for its id;
    /// where it ended up.
    pub(crate) fn insert(&mut self, p: Pos, c: Chunk<V>) -> Pos {
        let id = c.id;
        let p = self.place(p, c);
        self.added += 1;
        if self.added >= self.leaves.len() && self.repack_if_contiguous() {
            let d = (id - self.firsts[0]) as usize;
            return Pos(d / LEAF, d % LEAF);
        }
        p
    }

    /// Repack into full leaves when the chunk numbers have no gap and the
    /// leaves are not already full; whether it repacked.
    fn repack_if_contiguous(&mut self) -> bool {
        let span = self.last().expect("an insert just happened").id - self.firsts[0];
        if span != self.len as u64 - 1 {
            return false;
        }
        self.added = 0;
        let n = self.leaves.len();
        if self.leaves[..n - 1].iter().all(|l| l.len() == LEAF) {
            return false;
        }
        let mut all = core::mem::take(&mut self.leaves).into_iter().flatten();
        while let Some(head) = all.next() {
            let mut leaf = Vec::with_capacity(LEAF);
            leaf.push(head);
            leaf.extend(all.by_ref().take(LEAF - 1));
            self.leaves.push(leaf);
        }
        self.firsts = self.leaves.iter().map(|l| l[0].id).collect();
        true
    }

    fn place(&mut self, p: Pos, c: Chunk<V>) -> Pos {
        self.len += 1;
        let Pos(li, at) = p;
        let id = c.id;
        if self.leaves.is_empty() {
            // exactly one of each: most arrays never grow past one leaf
            self.leaves = vec![vec![c]];
            self.firsts = vec![id];
            return Pos(0, 0);
        }
        let n = self.leaves.len();
        let leaf = &mut self.leaves[li];
        if leaf.len() < LEAF {
            leaf.insert(at, c);
            if at == 0 {
                self.firsts[li] = id;
            }
            return p;
        }
        if li == n - 1 && at == LEAF {
            self.leaves.push(vec![c]);
            self.firsts.push(id);
            return Pos(n, 0);
        }
        // find puts an id below every leaf at the front of the first one
        if at == 0 {
            self.leaves.insert(0, vec![c]);
            self.firsts.insert(0, id);
            return Pos(0, 0);
        }
        let right = leaf.split_off(LEAF / 2);
        self.firsts.insert(li + 1, right[0].id);
        self.leaves.insert(li + 1, right);
        let p = if at <= LEAF / 2 { Pos(li, at) } else { Pos(li + 1, at - LEAF / 2) };
        // at is at least 1 here (0 went to a new front leaf), so neither half
        // gains a new first chunk
        self.leaves[p.0].insert(p.1, c);
        p
    }

    pub(crate) fn remove(&mut self, p: Pos) {
        self.len -= 1;
        let leaf = &mut self.leaves[p.0];
        leaf.remove(p.1);
        if leaf.is_empty() {
            self.leaves.remove(p.0);
            self.firsts.remove(p.0);
        } else if p.1 == 0 {
            self.firsts[p.0] = leaf[0].id;
        }
        self.merge_around(p.0.saturating_sub(1), p.0);
    }

    /// Visit every chunk numbered `lo..=hi`; drop those `keep` refuses.
    pub(crate) fn retain_span(
        &mut self,
        lo: u64,
        hi: u64,
        mut keep: impl FnMut(&mut Chunk<V>) -> bool,
    ) {
        let from = self.leaf_from(lo);
        let mut to = from;
        while to < self.leaves.len() && self.leaves[to][0].id <= hi {
            let leaf = &mut self.leaves[to];
            let before = leaf.len();
            leaf.retain_mut(|c| c.id < lo || c.id > hi || keep(c));
            self.len -= before - leaf.len();
            to += 1;
        }
        let kept: Vec<Vec<Chunk<V>>> =
            self.leaves.drain(from..to).filter(|l| !l.is_empty()).collect();
        let edges = kept.len();
        let firsts: Vec<u64> = kept.iter().map(|l| l[0].id).collect();
        self.firsts.splice(from..to, firsts);
        self.leaves.splice(from..from, kept);
        self.merge_around(from.saturating_sub(1), from + edges);
    }

    /// Merge neighbouring pairs starting in `from..=to` where one leaf is
    /// under a quarter full and both fit in one.
    fn merge_around(&mut self, from: usize, mut to: usize) {
        let mut j = from;
        while j <= to && j + 1 < self.leaves.len() {
            let (a, b) = (self.leaves[j].len(), self.leaves[j + 1].len());
            if a.min(b) < LEAF / 4 && a + b <= LEAF {
                let right = self.leaves.remove(j + 1);
                self.firsts.remove(j + 1);
                self.leaves[j].extend(right);
                to = to.saturating_sub(1);
            } else {
                j += 1;
            }
        }
    }

    /// The chunks numbered `lo..=hi`.
    pub(crate) fn span(&self, lo: u64, hi: u64) -> Span<'_, V> {
        let empty = Span { leaves: &[], head: 0, tail: 0 };
        let lf = self.leaf_from(lo);
        let lb = self.firsts.partition_point(|&f| f <= hi);
        if lf >= lb {
            return empty;
        }
        let head = self.leaves[lf].partition_point(|c| c.id < lo);
        let tail = self.leaves[lb - 1].partition_point(|c| c.id <= hi);
        let s = Span { leaves: &self.leaves[lf..lb], head, tail };
        if s.is_spent() { empty } else { s }
    }
}

/// A run of chunks across leaves, consumed from either end: the first
/// leaf from `head`, the last up to `tail` (exclusive).
pub(crate) struct Span<'a, V> {
    leaves: &'a [Vec<Chunk<V>>],
    head: usize,
    tail: usize,
}

impl<'a, V> Span<'a, V> {
    pub(crate) fn empty() -> Self {
        Span { leaves: &[], head: 0, tail: 0 }
    }

    fn is_spent(&self) -> bool {
        self.leaves.len() == 1 && self.head >= self.tail
    }

    pub(crate) fn first(&self) -> Option<&'a Chunk<V>> {
        self.leaves.first().map(|l| &l[self.head])
    }

    pub(crate) fn last(&self) -> Option<&'a Chunk<V>> {
        self.leaves.last().map(|l| &l[self.tail - 1])
    }

    pub(crate) fn pop_first(&mut self) {
        self.head += 1;
        if self.leaves.len() > 1 && self.head == self.leaves[0].len() {
            self.leaves = &self.leaves[1..];
            self.head = 0;
        }
        if self.is_spent() {
            self.leaves = &[];
        }
    }

    pub(crate) fn pop_last(&mut self) {
        self.tail -= 1;
        if self.leaves.len() > 1 && self.tail == 0 {
            self.leaves = &self.leaves[..self.leaves.len() - 1];
            self.tail = self.leaves[self.leaves.len() - 1].len();
        }
        if self.is_spent() {
            self.leaves = &[];
        }
    }
}

#[cfg(test)]
impl<V> Dir<V> {
    /// Every chunk in order, after checking the directory's invariants.
    pub(crate) fn checked(&self) -> Vec<&Chunk<V>> {
        for (i, l) in self.leaves.iter().enumerate() {
            assert!(!l.is_empty() && l.len() <= LEAF, "leaf {i} holds {}", l.len());
            if let Some(r) = self.leaves.get(i + 1) {
                let (a, b) = (l.len(), r.len());
                assert!(
                    a.min(b) >= LEAF / 4 || a + b > LEAF,
                    "leaves {i}, {} should merge: {a} + {b}",
                    i + 1
                );
            }
        }
        assert_eq!(self.firsts, self.leaves.iter().map(|l| l[0].id).collect::<Vec<_>>(), "firsts");
        let all: Vec<&Chunk<V>> = self.leaves.iter().flatten().collect();
        assert_eq!(all.len(), self.len);
        assert!(all.windows(2).all(|w| w[0].id < w[1].id), "chunks sorted");
        assert!(all.iter().all(|c| c.body.len() > 0), "no empty chunk");
        all
    }

    pub(crate) fn leaves(&self) -> usize {
        self.leaves.len()
    }

    /// Where leaf `i`'s entries live: changes only when the leaf is rebuilt.
    pub(crate) fn leaf_addr(&self, i: usize) -> *const Chunk<V> {
        self.leaves[i].as_ptr()
    }

    pub(crate) fn leaf_sizes(&self) -> Vec<usize> {
        self.leaves.iter().map(Vec::len).collect()
    }
}
