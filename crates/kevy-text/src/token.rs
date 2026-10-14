//! Script-aware, dictionary-free tokenization.
//!
//! Text is normalized first, the same way for documents and queries:
//! fullwidth ASCII and halfwidth kana fold to their usual forms,
//! compatibility ideographs and Kangxi radicals to the unified
//! ideograph, decomposed kana and accented letters compose, hangul jamo
//! compose into syllables, and variation selectors are ignored.
//!
//! - Runs of alphanumeric characters (`char::is_alphanumeric`, in any
//!   script) → lowercased word tokens (length ≥ 2; single characters
//!   are noise). A run does not split between scripts other than the
//!   bigram scripts: `abcабв` is one token. Combining marks stay inside
//!   the word they follow.
//! - Han (every extension), kana, hangul and bopomofo letters → adjacent
//!   BIGRAMS; a run of one character is that character. A run splits
//!   where these scripts meet any other character.
//! - Every character has its own position, a bigram sitting on its first
//!   character's. A document stores the bigrams and the last character of
//!   each longer run, so every character begins exactly one stored token
//!   and a one-character query can find it anywhere (see
//!   `segment_virtual`). A longer query uses the bigrams alone, so it is
//!   not diluted by its characters.

use crate::unicode::{Chars, Sourced, is_bigram, is_mark};

/// A text analysis: bytes in, index tokens out.
///
/// [`KevyTokenizer`] (the rules of [`tokenize`]) is the only one shipped,
/// and it is the one a [`TextSegment`](crate::TextSegment) applies itself.
/// The trait is for code that works over an analysis without fixing which
/// one — a caller's own pipeline, or a test double.
///
/// # Implementing it
///
/// The trait is open. An implementation must be a pure function of
/// `text`: the same bytes always give the same tokens, because a document
/// is found only when its text and the query tokenize alike. It must
/// accept any bytes, including invalid UTF-8, without panicking.
///
/// # Examples
///
/// ```
/// use kevy_text::{KevyTokenizer, Tokenizer};
/// fn count<T: Tokenizer>(t: &T, s: &[u8]) -> usize { t.tokens(s).len() }
/// assert_eq!(count(&KevyTokenizer, b"one two three"), 3);
///
/// struct Whitespace;
/// impl Tokenizer for Whitespace {
///     fn tokens(&self, text: &[u8]) -> Vec<Vec<u8>> {
///         text.split(u8::is_ascii_whitespace).filter(|t| !t.is_empty()).map(<[u8]>::to_vec).collect()
///     }
/// }
/// assert_eq!(count(&Whitespace, b"a b  c"), 3);
/// ```
pub trait Tokenizer {
    /// Produce tokens for `text` (UTF-8; an invalid byte reads as U+FFFD,
    /// which is not alphanumeric, so it breaks a word: `ab\xffcd` gives
    /// `ab` and `cd`).
    ///
    /// ```
    /// use kevy_text::{KevyTokenizer, Tokenizer};
    /// let toks = KevyTokenizer.tokens(b"Hello, World \xff!");
    /// assert_eq!(toks, [b"hello".to_vec(), b"world".to_vec()]);
    /// ```
    fn tokens(&self, text: &[u8]) -> Vec<Vec<u8>>;
}

/// The default dictionary-free tokenizer.
/// # Examples
///
/// ```
/// use kevy_text::{KevyTokenizer, Tokenizer, tokenize};
/// // The default analysis, and the same one the free function runs.
/// assert_eq!(KevyTokenizer.tokens(b"Hello World"), tokenize(b"Hello World"));
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct KevyTokenizer;

impl Tokenizer for KevyTokenizer {
    fn tokens(&self, text: &[u8]) -> Vec<Vec<u8>> {
        tokenize(text)
    }
}

/// Which side of the index the text is analysed for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Query terms: bigrams, and a lone character for a one-character run.
    Query,
    /// What a hot index stores, and a quoted phrase's tokens: the query
    /// terms plus the last character of each longer run. Every character
    /// then begins exactly one token on its own position, so a phrase's
    /// tokens are consecutive and a one-character query term can stand
    /// for the tokens it begins.
    Index,
    /// Every character on its own besides the bigrams: what a frozen
    /// bucket stores, and what highlighting and phrase checks re-analyse a
    /// document with.
    Full,
}

/// One emitted token and the byte range of `text` it came from.
pub(crate) struct Tok<'a> {
    pub(crate) text: &'a [u8],
    pub(crate) start: usize,
    pub(crate) end: usize,
    /// Its position: one per word and one per CJK character, a bigram on
    /// the position of its first character.
    pub(crate) slot: u32,
    /// False for a character indexed beside its bigram: it adds a term
    /// but nothing to the document length.
    pub(crate) positioned: bool,
}

/// A CJK character waiting for the next one, and its position.
type Pending = (Sourced, u32);

struct State<F> {
    mode: Mode,
    emit: F,
    word: String,
    lower: String,
    word_chars: usize,
    word_span: (usize, usize),
    prev: Option<Pending>,
    run: usize,
    slot: u32,
}

impl<F: FnMut(Tok<'_>)> State<F> {
    fn emit_char(&mut self, ((c, start, end), slot): Pending, positioned: bool) {
        let mut buf = [0u8; 4];
        let text = c.encode_utf8(&mut buf).as_bytes();
        (self.emit)(Tok { text, start, end, slot, positioned });
    }

    fn bigram_char(&mut self, cur: Sourced) {
        self.flush_word();
        if let Some(p) = self.prev {
            let ((pc, start, _), slot) = p;
            let mut buf = [0u8; 8];
            let n = pc.encode_utf8(&mut buf).len();
            let m = cur.0.encode_utf8(&mut buf[n..]).len();
            let text = &buf[..n + m];
            (self.emit)(Tok { text, start, end: cur.2, slot, positioned: true });
            if self.mode == Mode::Full {
                self.emit_char(p, false);
            }
        }
        self.prev = Some((cur, self.slot));
        self.slot += 1;
        self.run += 1;
    }

    fn end_run(&mut self) {
        if let Some(p) = self.prev.take() {
            if self.run == 1 {
                self.emit_char(p, true);
            } else if self.mode != Mode::Query {
                self.emit_char(p, false);
            }
        }
        self.run = 0;
    }

    fn ascii_word(&mut self, text: &[u8], start: usize, end: usize) {
        if self.word.is_empty() {
            self.word_span.0 = start;
        }
        self.word.extend(text[start..end].iter().map(|&b| char::from(b)));
        self.word_span.1 = end;
        self.word_chars += end - start;
    }

    fn word_char(&mut self, (c, s, e): Sourced) {
        if self.word.is_empty() {
            self.word_span.0 = s;
        }
        self.word.push(c);
        self.word_span.1 = e;
        self.word_chars += 1;
    }

    fn flush_word(&mut self) {
        if self.word_chars >= 2 {
            let (start, end) = self.word_span;
            let slot = self.slot;
            self.slot += 1;
            if self.word.is_ascii() {
                self.word.make_ascii_lowercase();
                let text = self.word.as_bytes();
                (self.emit)(Tok { text, start, end, slot, positioned: true });
            } else {
                self.lower.clear();
                self.lower.push_str(&self.word.to_lowercase());
                let text = self.lower.as_bytes();
                (self.emit)(Tok { text, start, end, slot, positioned: true });
            }
        }
        self.word.clear();
        self.word_chars = 0;
    }
}

/// Run the analysis over `text`, handing each token to `emit` in order.
/// Returns how many positions the text took.
pub(crate) fn analyze(text: &[u8], mode: Mode, emit: impl FnMut(Tok<'_>)) -> u32 {
    let mut st = State {
        mode,
        emit,
        word: String::new(),
        lower: String::new(),
        word_chars: 0,
        word_span: (0, 0),
        prev: None,
        run: 0,
        slot: 0,
    };
    let mut chars = Chars::new(text);
    loop {
        if let Some((start, end)) = chars.ascii_word() {
            st.end_run();
            st.ascii_word(text, start, end);
            continue;
        }
        let Some(ch) = chars.next() else { break };
        let c = ch.0;
        if c.is_ascii() {
            st.end_run();
            if c.is_ascii_alphanumeric() {
                st.word_char(ch);
            } else {
                st.flush_word();
            }
        } else if is_bigram(c) {
            st.bigram_char(ch);
        } else if is_mark(c) {
            // a mark never breaks a run; it belongs to the word it follows
            if st.run == 0 && !st.word.is_empty() {
                st.word.push(c);
                st.word_span.1 = ch.2;
            }
        } else {
            st.end_run();
            if c.is_alphanumeric() {
                st.word_char(ch);
            } else {
                st.flush_word();
            }
        }
    }
    st.end_run();
    st.flush_word();
    st.slot
}

/// A quoted phrase's tokens, on consecutive positions; empty when the
/// phrase holds fewer than two query terms (it is then a bare term, or
/// nothing).
pub(crate) fn phrase_tokens(text: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut terms = 0usize;
    analyze(text, Mode::Index, |t| {
        terms += usize::from(t.positioned);
        out.push(t.text.to_vec());
    });
    if terms < 2 {
        out.clear();
    }
    out
}

/// Tokenize `text` as a query: the tokens a search for it looks up (see
/// the module doc).
/// # Examples
///
/// ```
/// use kevy_text::tokenize;
/// // ASCII: folded to lower case, split on non-alphanumerics.
/// assert_eq!(tokenize(b"Rust Storage-Engine"),
///            vec![b"rust".to_vec(), b"storage".to_vec(), b"engine".to_vec()]);
///
/// // CJK without a dictionary: Han runs become overlapping bigrams, so a
/// // two-character query matches the same way a word would — no word
/// // list to ship, and nothing to be missing from it.
/// let t = tokenize("全文検索".as_bytes());
/// let got: Vec<String> = t.iter().map(|x| String::from_utf8_lossy(x).into_owned()).collect();
/// assert_eq!(got, vec!["全文", "文検", "検索"]);
///
/// // A single character is a token of its own, and a document holding it
/// // anywhere matches it.
/// assert_eq!(tokenize("犬".as_bytes()), vec!["犬".as_bytes().to_vec()]);
///
/// // Fullwidth letters and halfwidth kana fold to their usual forms.
/// assert_eq!(tokenize("ＲＵＳＴ".as_bytes()), vec![b"rust".to_vec()]);
/// assert_eq!(tokenize("ｶﾞｲﾄﾞ".as_bytes()), tokenize("ガイド".as_bytes()));
/// ```
pub fn tokenize(text: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    analyze(text, Mode::Query, |t| out.push(t.text.to_vec()));
    out
}

/// A document's tokens with the byte span each came from in the ORIGINAL
/// `text`: `(token, start, end)` where `start..end` indexes `text` (a CJK
/// bigram spans both its characters, a lowercased word its source range,
/// a folded or composed character every byte it was made from). This is
/// what highlighting re-analyses a winning document's field with to point
/// `<em>` spans at the source.
///
/// Besides the query terms, a run of CJK characters yields each character
/// on its own (after the bigram it starts, and its last character after
/// the last bigram), since a one-character query matches any of them.
/// Invalid UTF-8 is read the way [`tokenize`] reads it, and the spans
/// still index the original bytes.
/// # Examples
///
/// ```
/// use kevy_text::tokenize_spans;
/// // The same tokens, each with the BYTE range it came from — what
/// // HIGHLIGHT needs to point back at the original text.
/// let spans = tokenize_spans(b"rust storage");
/// assert_eq!(spans[0].0, b"rust".to_vec());
/// assert_eq!((spans[0].1, spans[0].2), (0, 4));
/// assert_eq!((spans[1].1, spans[1].2), (5, 12));
///
/// // A CJK run: each bigram, then the character it starts; the last
/// // character closes the run.
/// let toks: Vec<String> = tokenize_spans("東京都".as_bytes())
///     .into_iter().map(|(t, _, _)| String::from_utf8(t).unwrap()).collect();
/// assert_eq!(toks, ["東京", "東", "京都", "京", "都"]);
/// ```
pub fn tokenize_spans(text: &[u8]) -> Vec<(Vec<u8>, usize, usize)> {
    let mut out = Vec::new();
    analyze(text, Mode::Full, |t| out.push((t.text.to_vec(), t.start, t.end)));
    out
}

/// A document token with its position.
pub(crate) struct Span {
    pub(crate) token: Vec<u8>,
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) pos: u32,
}

/// [`tokenize_spans`] with each token's position, for highlighting
/// phrases the way the index matches them.
pub(crate) fn index_spans(text: &[u8]) -> Vec<Span> {
    let mut out = Vec::new();
    analyze(text, Mode::Full, |t| {
        out.push(Span { token: t.text.to_vec(), start: t.start, end: t.end, pos: t.slot });
    });
    out
}

/// `text` normalized the way documents are, then lowercased: the stored
/// token form of a prefix stem.
pub(crate) fn normalized_lower(text: &[u8]) -> Vec<u8> {
    let s: String = Chars::new(text).map(|(c, _, _)| c).collect();
    s.to_lowercase().into_bytes()
}

#[cfg(test)]
#[path = "token_tests.rs"]
mod tests;
