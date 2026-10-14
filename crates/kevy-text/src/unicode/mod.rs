//! Character normalization for analysis: the decoded, folded and composed
//! character stream every token is cut from.
//!
//! Each character carries the byte range it came from in the original
//! text, so a token can always point back at its source even when a fold
//! or a composition turned several source characters into one.
//!
//! The steps, in order:
//! - invalid UTF-8 reads as U+FFFD, one per maximal invalid sequence
//! - variation selectors and hangul fillers are dropped (their bytes join
//!   the previous character's range)
//! - one-character compatibility folds: fullwidth ASCII, halfwidth kana
//!   and hangul, compatibility ideographs, Kangxi radicals
//! - canonical composition of a character with the one after it (kana
//!   voiced marks, Latin accents), and the hangul syllable algorithm

#[path = "class.rs"]
mod class;
#[path = "compose.rs"]
mod compose;
#[path = "fold.rs"]
mod fold;

#[allow(
    clippy::panic,
    reason = "evaluated only while the static tables are built: a bad entry fails the build"
)]
const fn ch(u: u32) -> char {
    match char::from_u32(u) {
        Some(c) => c,
        None => panic!("generated table holds a non-scalar value"),
    }
}

const fn pairs<const N: usize>(flat: &[u32]) -> [(char, char); N] {
    assert!(flat.len() == 2 * N);
    let mut res = [('\0', '\0'); N];
    let mut i = 0;
    while i < N {
        res[i] = (ch(flat[2 * i]), ch(flat[2 * i + 1]));
        i += 1;
    }
    res
}

const fn triples<const N: usize>(flat: &[u32]) -> [(char, char, char); N] {
    assert!(flat.len() == 3 * N);
    let mut res = [('\0', '\0', '\0'); N];
    let mut i = 0;
    while i < N {
        res[i] = (ch(flat[3 * i]), ch(flat[3 * i + 1]), ch(flat[3 * i + 2]));
        i += 1;
    }
    res
}

fn in_ranges(c: char, ranges: &[(char, char)]) -> bool {
    let i = ranges.partition_point(|&(_, hi)| hi < c);
    ranges.get(i).is_some_and(|&(lo, _)| lo <= c)
}

/// Whether `c` is cut into bigrams: Han, kana, hangul and bopomofo letters.
pub(crate) fn is_bigram(c: char) -> bool {
    // the common blocks, all letters, before the table
    matches!(c, '\u{4E00}'..='\u{9FFF}' | '\u{AC00}'..='\u{D7A3}' | '\u{3041}'..='\u{3096}')
        || c >= '\u{1100}' && in_ranges(c, &class::BIGRAM)
}

/// Whether `c` is a combining mark.
pub(crate) fn is_mark(c: char) -> bool {
    c >= '\u{300}' && in_ranges(c, &class::MARK)
}

/// Whether a token is exactly one bigram-script character — a query term
/// that stands for every stored term it begins.
pub(crate) fn is_char_term(t: &[u8]) -> bool {
    // every bigram-script character takes three or four bytes
    if !(3..=4).contains(&t.len()) {
        return false;
    }
    let Ok(s) = core::str::from_utf8(t) else { return false };
    let mut it = s.chars();
    matches!((it.next(), it.next()), (Some(c), None) if is_bigram(c))
}

/// Whether a token holds a bigram-script character — what decides that a
/// query term is matched exactly rather than by edit distance or prefix.
pub(crate) fn has_bigram_char(s: &[u8]) -> bool {
    s.iter().any(|&b| b >= 0x80) && String::from_utf8_lossy(s).chars().any(is_bigram)
}

fn dropped(c: char) -> bool {
    matches!(c, '\u{FE00}'..='\u{FE0F}' | '\u{E0100}'..='\u{E01EF}' | '\u{115F}' | '\u{1160}')
}

fn fold(c: char) -> char {
    // the blocks the table covers
    if !matches!(c, '\u{2E80}'..='\u{2FDF}' | '\u{3130}'..='\u{318F}' | '\u{F900}'..='\u{FAFF}'
        | '\u{FF00}'..='\u{FFEF}' | '\u{2F800}'..='\u{2FA1F}')
    {
        return c;
    }
    match fold::FOLD.binary_search_by_key(&c, |&(from, _)| from) {
        Ok(i) => fold::FOLD[i].1,
        Err(_) => c,
    }
}

const S_BASE: u32 = 0xAC00;
const L_BASE: u32 = 0x1100;
const V_BASE: u32 = 0x1161;
const T_BASE: u32 = 0x11A7;
const V_COUNT: u32 = 21;
const T_COUNT: u32 = 28;
const N_COUNT: u32 = V_COUNT * T_COUNT;
const S_COUNT: u32 = 19 * N_COUNT;

/// The canonical composite of `a` followed by `b`, if there is one.
fn compose(a: char, b: char) -> Option<char> {
    if b < '\u{300}' {
        return None;
    }
    let (au, bu) = (a as u32, b as u32);
    if (L_BASE..L_BASE + 19).contains(&au) && (V_BASE..V_BASE + V_COUNT).contains(&bu) {
        return char::from_u32(S_BASE + ((au - L_BASE) * V_COUNT + (bu - V_BASE)) * T_COUNT);
    }
    if (S_BASE..S_BASE + S_COUNT).contains(&au)
        && (au - S_BASE).is_multiple_of(T_COUNT)
        && (T_BASE + 1..T_BASE + T_COUNT).contains(&bu)
    {
        return char::from_u32(au + (bu - T_BASE));
    }
    // no composite takes a second half from the CJK blocks but the two
    // kana voiced marks
    if matches!(b, '\u{1B36}'..='\u{3098}' | '\u{309B}'..='\u{110B9}')
        || !in_ranges(b, &compose::SECOND)
    {
        return None;
    }
    let i = compose::COMPOSE.binary_search_by(|&(x, y, _)| (x, y).cmp(&(a, b))).ok()?;
    Some(compose::COMPOSE[i].2)
}

/// A normalized character and the byte range of its source.
pub(crate) type Sourced = (char, usize, usize);

/// The normalized character stream over `text`.
pub(crate) struct Chars<'a> {
    text: &'a [u8],
    /// `text` when it is valid UTF-8 (the common case), so a character
    /// decodes without validating it again.
    valid: Option<&'a str>,
    pos: usize,
}

impl<'a> Chars<'a> {
    pub(crate) fn new(text: &'a [u8]) -> Self {
        Self { text, valid: core::str::from_utf8(text).ok(), pos: 0 }
    }

    /// Consume a run of ASCII letters and digits starting here, returning
    /// its byte range: the bulk path for Latin text. The last letter of a
    /// run followed by a non-ASCII byte is left to [`Iterator::next`],
    /// since a combining mark may compose with it.
    #[inline]
    pub(crate) fn ascii_word(&mut self) -> Option<(usize, usize)> {
        let start = self.pos;
        if !self.text.get(start)?.is_ascii_alphanumeric() {
            return None;
        }
        let rest = &self.text[start..];
        let mut n = rest.iter().take_while(|b| b.is_ascii_alphanumeric()).count();
        if rest.get(n).is_some_and(|&b| b >= 0x80) {
            n = n.saturating_sub(1);
        }
        if n == 0 {
            return None;
        }
        self.pos += n;
        Some((start, start + n))
    }

    /// The next character when it is a kana, Han or hangul-syllable letter
    /// that nothing folds, drops or composes: no table fold touches these
    /// blocks, and the bytes after it cannot start a voiced mark, a jamo
    /// or a variation selector. The bulk path for CJK text.
    #[inline]
    fn plain_cjk(&mut self) -> Option<Sourced> {
        self.valid?;
        let start = self.pos;
        // these blocks are all three-byte sequences led by E3 to ED, and
        // the text is valid UTF-8
        let &[b0 @ 0xE3..=0xED, b1, b2, ..] = self.text.get(start..)? else {
            return None;
        };
        let u = (u32::from(b0 & 0x0F) << 12) | (u32::from(b1 & 0x3F) << 6) | u32::from(b2 & 0x3F);
        if !matches!(u, 0x3041..=0x3096 | 0x30A1..=0x30FA | 0x3400..=0x4DBF | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7A3)
        {
            return None;
        }
        let c = char::from_u32(u)?;
        let end = start + 3;
        if may_join(&self.text[end..]) {
            return None;
        }
        self.pos = end;
        Some((c, start, end))
    }

    /// The next source character, decoded (invalid bytes → U+FFFD).
    fn decode(&mut self) -> Option<Sourced> {
        let start = self.pos;
        if let Some(s) = self.valid {
            let c = s.get(start..)?.chars().next()?;
            self.pos += c.len_utf8();
            return Some((c, start, self.pos));
        }
        let rest = self.text.get(start..)?;
        let &b0 = rest.first()?;
        if b0 < 0x80 {
            self.pos += 1;
            return Some((char::from(b0), start, start + 1));
        }
        let len = match b0 {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => 0,
        };
        if let Some(Ok(s)) = rest.get(..len).map(core::str::from_utf8)
            && let Some(c) = s.chars().next()
        {
            self.pos += len;
            return Some((c, start, start + len));
        }
        self.pos += invalid_len(rest);
        Some((char::REPLACEMENT_CHARACTER, start, self.pos))
    }

    /// The next folded character, with dropped characters skipped.
    fn folded(&mut self) -> Option<Sourced> {
        loop {
            let (c, s, e) = self.decode()?;
            if !dropped(c) {
                let f = fold(c);
                if !dropped(f) {
                    return Some((f, s, e));
                }
            }
        }
    }
}

/// Whether the character `rest` starts with could compose with the one
/// before it or be dropped into it, read from its leading bytes: a
/// composition's second half (combining marks from U+0300, the Indic and
/// Brahmic vowel signs, jamo, the kana voiced marks, and the
/// supplementary-plane signs), a variation selector or hangul filler, or a
/// character that folds into one of those (halfwidth voiced marks and
/// hangul, compatibility jamo). False for ASCII and for the end of the
/// text. A true answer is only a "maybe": the caller still decodes and
/// asks.
fn may_join(rest: &[u8]) -> bool {
    matches!(
        rest,
        [0xCC..=0xCD | 0xD9 | 0xE0 | 0xE1, ..]
            | [0xE3, 0x82, 0x99 | 0x9A, ..]
            | [0xE3, 0x84..=0x86, ..]
            | [0xEF, 0xB8 | 0xBE | 0xBF, ..]
            | [0xF0, 0x91 | 0x96, ..]
            | [0xF3, 0xA0, ..]
    )
}

/// How many bytes of `rest` (which does not start with a valid character)
/// make one U+FFFD: the maximal prefix of a valid sequence, at least one
/// byte — the same substitution `String::from_utf8_lossy` makes.
fn invalid_len(rest: &[u8]) -> usize {
    let w = &rest[..rest.len().min(4)];
    match core::str::from_utf8(w) {
        Err(e) => e.error_len().unwrap_or(w.len()),
        Ok(_) => w.len(),
    }
}

impl Iterator for Chars<'_> {
    type Item = Sourced;

    #[inline]
    fn next(&mut self) -> Option<Sourced> {
        // an ASCII character with ASCII after it: nothing to fold or compose
        if let Some(&b) = self.text.get(self.pos)
            && b < 0x80
            && self.text.get(self.pos + 1).is_none_or(u8::is_ascii)
        {
            self.pos += 1;
            return Some((char::from(b), self.pos - 1, self.pos));
        }
        if let Some(plain) = self.plain_cjk() {
            return Some(plain);
        }
        let (mut c, s, mut e) = self.folded()?;
        if !may_join(&self.text[self.pos..]) {
            return Some((c, s, e));
        }
        // the bytes up to the next character are dropped ones, and belong
        // to this character; the next one is read again on the next call
        loop {
            let Some(n) = self.folded() else {
                e = self.pos;
                break;
            };
            match compose(c, n.0) {
                Some(k) => c = k,
                None => {
                    e = n.1;
                    self.pos = n.1;
                    break;
                }
            }
        }
        Some((c, s, e))
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
