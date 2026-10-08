//! The segment's distinct terms in byte order, kept beside the postings
//! map so a prefix or typo expansion seeks to its candidates instead of
//! visiting every term.
//!
//! Writes must stay as cheap as the hash insert they sit beside, which a
//! search tree is not: its insert walks a node per level, a cache miss
//! each once the dictionary outgrows the cache. So the terms live in
//! sorted runs of contiguous bytes, the way a log-structured index keeps
//! segments. A new term is appended to a pending run; a reader sorts it
//! into a run, and two runs of similar size are merged by one sequential
//! pass, so a term is copied O(log n) times over its life and never
//! looked up on the way in. A withdrawn term stays until the dead
//! outnumber the live and the caller rebuilds from its postings; until
//! then a reader checks every candidate against the postings.

use std::sync::{Mutex, MutexGuard, PoisonError};

/// Withdrawn terms tolerated before a rebuild is worth its pass.
const DEAD_FLOOR: usize = 32;

/// Terms in one byte block; term `i` ends at `ends[i]`, and `heads[i]`
/// is its first eight bytes as a big-endian integer, zero-padded.
///
/// Zero padding keeps byte order whenever two heads differ, so most
/// comparisons in a merge or a seek are one integer compare; only equal
/// heads fall back to comparing the bytes. Merging is where a write's
/// cost goes, and a byte-slice compare is a call per step.
#[derive(Debug, Default)]
struct Run {
    bytes: Vec<u8>,
    ends: Vec<u32>,
    heads: Vec<u64>,
}

fn head(t: &[u8]) -> u64 {
    let mut b = [0u8; 8];
    let n = t.len().min(8);
    b[..n].copy_from_slice(&t[..n]);
    u64::from_be_bytes(b)
}

impl Run {
    fn len(&self) -> usize {
        self.ends.len()
    }

    fn term(&self, i: usize) -> &[u8] {
        let start = if i == 0 { 0 } else { self.ends[i - 1] as usize };
        &self.bytes[start..self.ends[i] as usize]
    }

    fn push(&mut self, t: &[u8], h: u64) {
        self.bytes.extend_from_slice(t);
        self.ends.push(self.bytes.len() as u32);
        self.heads.push(h);
    }

    fn cmp_at(&self, i: usize, h: u64, t: &[u8]) -> std::cmp::Ordering {
        self.heads[i].cmp(&h).then_with(|| self.term(i).cmp(t))
    }

    /// The first index at or after `from` whose term is not below `key`.
    fn seek(&self, from: usize, key: &[u8]) -> usize {
        let h = head(key);
        let (mut lo, mut hi) = (from, self.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.cmp_at(mid, h, key).is_lt() {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// `terms` sorted by head first, so most comparisons are one integer
    /// compare, each once.
    fn sorted(terms: &[&[u8]]) -> Run {
        let mut keyed: Vec<(u64, &[u8])> = terms.iter().map(|&t| (head(t), t)).collect();
        keyed.sort_unstable();
        let mut run = Run {
            bytes: Vec::with_capacity(terms.iter().map(|t| t.len()).sum()),
            ends: Vec::with_capacity(terms.len()),
            heads: Vec::with_capacity(terms.len()),
        };
        let mut last: Option<&[u8]> = None;
        for (h, t) in keyed {
            if last != Some(t) {
                run.push(t, h);
                last = Some(t);
            }
        }
        run
    }

    /// This run's term at `start..end` moved to end at `wb`; its length.
    fn move_own(&mut self, start: usize, end: usize, wb: usize) -> usize {
        let len = end - start;
        if len <= 16 && end >= 16 && start + 16 <= wb {
            let step: [u8; 16] = self.bytes[end - 16..end].try_into().expect("16 bytes");
            self.bytes[wb - 16..wb].copy_from_slice(&step);
        } else {
            self.bytes.copy_within(start..end, wb - len);
        }
        len
    }

    /// `b`'s term `j` copied to end at `wb`; its length. Below `wb` lie
    /// this run's unread bytes and then at least `b`'s bytes up to and
    /// including term `j`, so when those reach 16 the 16-byte step stays
    /// clear of what is unread.
    fn move_from(&mut self, b: &Run, j: usize, wb: usize) -> usize {
        let (end, len) = (b.ends[j] as usize, b.term(j).len());
        if len <= 16 && end >= 16 {
            self.bytes[wb - 16..wb].copy_from_slice(&b.bytes[end - 16..end]);
        } else {
            self.bytes[wb - len..wb].copy_from_slice(&b.bytes[end - len..end]);
        }
        len
    }

    /// `b` merged into this run's own buffers, from the back, so nothing
    /// is allocated beyond the buffers' growth; a term in both is kept
    /// once. A short term is moved as the 16 bytes ending where it ends:
    /// the extra bytes land below it, where a later step writes, so a
    /// fixed-size copy replaces a call per term wherever those 16 bytes
    /// stay clear of what is still unread.
    fn absorb(&mut self, b: &Run) {
        let (na, nb) = (self.len(), b.len());
        self.bytes.extend_from_slice(&b.bytes);
        self.ends.resize(na + nb, 0);
        self.heads.resize(na + nb, 0);
        let (mut i, mut j, mut w, mut wb) = (na, nb, na + nb, self.bytes.len());
        while j > 0 {
            let ord = (i > 0).then(|| self.cmp_at(i - 1, b.heads[j - 1], b.term(j - 1)));
            let (h, len) = if ord.is_some_and(|o| o.is_ge()) {
                let start = if i == 1 { 0 } else { self.ends[i - 2] as usize };
                let len = self.move_own(start, self.ends[i - 1] as usize, wb);
                j -= usize::from(ord.is_some_and(|o| o.is_eq()));
                i -= 1;
                (self.heads[i], len)
            } else {
                j -= 1;
                (b.heads[j], self.move_from(b, j, wb))
            };
            w -= 1;
            self.ends[w] = wb as u32;
            self.heads[w] = h;
            wb -= len;
        }
        // a shared term left a gap between the untouched front and the
        // merged back
        let front = if i == 0 { 0 } else { self.ends[i - 1] as usize };
        let gap = wb - front;
        if w > i {
            self.bytes.copy_within(wb.., front);
            self.bytes.truncate(self.bytes.len() - gap);
            self.ends.copy_within(w.., i);
            self.heads.copy_within(w.., i);
            self.ends.truncate(self.ends.len() - (w - i));
            self.heads.truncate(self.heads.len() - (w - i));
            self.ends[i..].iter_mut().for_each(|e| *e -= gap as u32);
        }
    }
}

/// The terms' runs, settled into order by a reader rather than by the
/// writer that appended them.
///
/// The merges are what an ordered dictionary costs, and a term goes
/// through O(log n) of them however they are scheduled. Done on insert,
/// they added a fifth to indexing a document whose terms were mostly new;
/// so a write only appends, and the first prefix or typo expansion after
/// writes sorts what was appended and merges it in. A bulk load that
/// never expands pays nothing for the order.
#[derive(Debug, Default)]
pub(crate) struct Dict(Mutex<Runs>);

impl Dict {
    fn runs(&mut self) -> &mut Runs {
        self.0.get_mut().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn insert(&mut self, t: &[u8]) {
        let runs = self.runs();
        // heads are worked out when the pending run is sorted
        runs.pending.bytes.extend_from_slice(t);
        runs.pending.ends.push(runs.pending.bytes.len() as u32);
        runs.stored += 1;
    }

    /// A term lost its last posting. It stays stored until a rebuild.
    pub(crate) fn remove(&mut self) {
        self.runs().dead += 1;
    }

    /// Whether withdrawn terms are most of what is stored.
    pub(crate) fn wants_rebuild(&mut self) -> bool {
        self.runs().wants_rebuild()
    }

    /// Exactly `terms`, as one run.
    pub(crate) fn rebuild<'a>(&mut self, terms: impl Iterator<Item = &'a [u8]>) {
        self.runs().rebuild(terms);
    }

    fn settled(&self) -> MutexGuard<'_, Runs> {
        let mut runs = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        runs.settle();
        runs
    }

    /// The terms that begin with `pfx` and pass `keep`, sorted, each once.
    pub(crate) fn prefixed(&self, pfx: &[u8], keep: impl Fn(&[u8]) -> bool) -> Terms {
        Terms::of(self.settled().prefixed(pfx), keep)
    }

    /// The terms within `budget` edits of `q` that pass `keep`, sorted,
    /// each once; see [`Runs::within`].
    pub(crate) fn within(&self, q: &[u8], budget: u32, keep: impl Fn(&[u8]) -> bool) -> Terms {
        Terms::of(self.settled().within(q, budget), keep)
    }
}

/// Terms copied out of the dictionary, so a caller holds no lock while it
/// scores them.
#[derive(Debug)]
pub(crate) struct Terms {
    bytes: Vec<u8>,
    ends: Vec<u32>,
}

impl Terms {
    fn of(found: Vec<&[u8]>, keep: impl Fn(&[u8]) -> bool) -> Terms {
        let mut out = Terms { bytes: Vec::new(), ends: Vec::with_capacity(found.len()) };
        for t in found.into_iter().filter(|t| keep(t)) {
            out.bytes.extend_from_slice(t);
            out.ends.push(out.bytes.len() as u32);
        }
        out
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &[u8]> {
        let starts = std::iter::once(0).chain(self.ends.iter().copied());
        starts.zip(&self.ends).map(|(s, &e)| &self.bytes[s as usize..e as usize])
    }
}

#[derive(Debug, Default)]
struct Runs {
    /// Sorted runs, each more than twice the size of the next.
    runs: Vec<Run>,
    /// Appended terms, unsorted, without heads.
    pending: Run,
    stored: usize,
    dead: usize,
}

impl Runs {
    /// The pending terms sorted into a run and merged in.
    fn settle(&mut self) {
        if self.pending.len() == 0 {
            return;
        }
        let terms: Vec<&[u8]> = (0..self.pending.len()).map(|i| self.pending.term(i)).collect();
        let run = Run::sorted(&terms);
        self.pending = Run::default();
        self.runs.push(run);
        while let [.., big, small] = &self.runs[..] {
            if small.len() * 2 < big.len() {
                break;
            }
            let small = self.runs.pop().expect("two runs");
            self.runs.last_mut().expect("two runs").absorb(&small);
        }
    }

    fn wants_rebuild(&self) -> bool {
        self.dead > DEAD_FLOOR && self.dead * 2 > self.stored
    }

    fn rebuild<'a>(&mut self, terms: impl Iterator<Item = &'a [u8]>) {
        let all: Vec<&[u8]> = terms.collect();
        *self = Runs { stored: all.len(), runs: vec![Run::sorted(&all)], ..Runs::default() };
    }

    /// The settled terms that begin with `pfx`, sorted, each once. May
    /// include withdrawn terms.
    fn prefixed(&self, pfx: &[u8]) -> Vec<&[u8]> {
        let mut out = Vec::new();
        for run in &self.runs {
            let from = run.seek(0, pfx);
            out.extend((from..run.len()).map(|i| run.term(i)).take_while(|t| t.starts_with(pfx)));
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// The settled terms within `budget` edits (Levenshtein) of `q`,
    /// sorted, each once. May include withdrawn terms.
    ///
    /// Distance is measured in bytes, which equals characters for the
    /// ASCII and Latin text typo tolerance is for. A multi-byte character
    /// counts as its byte length — substituting one CJK ideograph is three
    /// byte-edits — so a typo budget is a Latin-text affordance.
    fn within(&self, q: &[u8], budget: u32) -> Vec<&[u8]> {
        let mut rows = Rows::new(q);
        let mut out = Vec::new();
        for run in &self.runs {
            walk(run, q, budget, &mut rows, &mut out);
        }
        out.sort_unstable();
        out.dedup();
        out
    }
}

/// The terms of one sorted run within `budget` of `q`, in order.
///
/// One DP row per byte of the current term. A term reuses the rows of
/// the prefix it shares with the one before it; a row whose every cell is
/// over budget rules out every term with that prefix. The walk steps over
/// a few of those and seeks past the rest, since most ruled-out prefixes
/// hold only a term or two and a seek is a binary search.
fn walk<'a>(run: &'a Run, q: &[u8], budget: u32, rows: &mut Rows, out: &mut Vec<&'a [u8]>) {
    const STEPS: u32 = 16;
    let (mut prev, mut dead): (&[u8], Option<&[u8]>) = (&[], None);
    let (mut i, mut stepped) = (0, 0);
    while i < run.len() {
        let t = run.term(i);
        i += 1;
        if let Some(p) = dead.filter(|p| t.starts_with(p)) {
            stepped += 1;
            if stepped == STEPS {
                let Some(next) = successor(p) else { return };
                i = run.seek(i, &next);
                dead = None;
            }
            continue;
        }
        match rows.extend(q, t, common_prefix(prev, t), budget) {
            Ok(()) => {
                if rows.last_cell(t.len()) <= budget {
                    out.push(t);
                }
                prev = t;
            }
            Err(d) => {
                (dead, stepped) = (Some(&t[..d]), 0);
                prev = &t[..d];
            }
        }
    }
}

/// DP rows of edit distance from `q`: row `d` is for the first `d` bytes
/// of the current term.
struct Rows {
    cells: Vec<u32>,
    width: usize,
}

impl Rows {
    fn new(q: &[u8]) -> Rows {
        let width = q.len() + 1;
        Rows { cells: (0..width as u32).collect(), width }
    }

    fn last_cell(&self, depth: usize) -> u32 {
        self.cells[depth * self.width + self.width - 1]
    }

    /// Rows for `t` past the `shared` already computed; `Err(d)` names
    /// the first depth whose row is over budget everywhere, which is
    /// computed too.
    fn extend(&mut self, q: &[u8], t: &[u8], shared: usize, budget: u32) -> Result<(), usize> {
        let w = self.width;
        self.cells.resize((t.len() + 1) * w, 0);
        for d in shared + 1..=t.len() {
            let (done, row) = self.cells.split_at_mut(d * w);
            let up = &done[(d - 1) * w..];
            row[0] = d as u32;
            let mut least = row[0];
            for j in 1..w {
                let cost = u32::from(q[j - 1] != t[d - 1]);
                row[j] = (up[j] + 1).min(row[j - 1] + 1).min(up[j - 1] + cost);
                least = least.min(row[j]);
            }
            if least > budget {
                return Err(d);
            }
        }
        Ok(())
    }
}

fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

/// The least byte string greater than every string that begins with `p`,
/// or `None` when there is none (`p` is all 0xFF bytes).
fn successor(p: &[u8]) -> Option<Vec<u8>> {
    let keep = p.iter().rposition(|&b| b != 0xff)?;
    let mut next = p[..=keep].to_vec();
    next[keep] += 1;
    Some(next)
}

#[cfg(test)]
mod tests;
