//! Script-aware, dictionary-free tokenization.
//!
//! - Runs of alphanumeric characters (`char::is_alphanumeric`, in any
//!   script) → lowercased word tokens (length ≥ 2; single characters
//!   are noise). A run does not split between scripts other than CJK:
//!   `abcабв` is one token.
//! - CJK (unified ideographs and extension A, hiragana, katakana,
//!   hangul syllables) → adjacent BIGRAMS; a lone CJK character emits
//!   a unigram so single-char texts remain findable. A run splits where
//!   CJK meets non-CJK.
//! - Ideographs outside those blocks (extension B onward, compatibility
//!   ideographs) and halfwidth katakana are not treated as CJK: their
//!   runs are whole word tokens, not bigrams.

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

fn is_cjk(c: char) -> bool {
    matches!(c,
        '\u{4E00}'..='\u{9FFF}'   // CJK unified ideographs
        | '\u{3400}'..='\u{4DBF}' // extension A
        | '\u{3040}'..='\u{309F}' // hiragana
        | '\u{30A0}'..='\u{30FF}' // katakana
        | '\u{AC00}'..='\u{D7AF}' // hangul syllables
    )
}

/// Tokenize per the default rules (see module doc).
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
/// // A single Han character still indexes, so it is findable alone.
/// assert_eq!(tokenize("犬".as_bytes()).len(), 1);
/// ```
pub fn tokenize(text: &[u8]) -> Vec<Vec<u8>> {
    let s = String::from_utf8_lossy(text);
    let mut out = Vec::new();
    let mut word = String::new();
    let mut prev_cjk: Option<char> = None;
    let mut cjk_run = 0usize;

    let flush_word = |word: &mut String, out: &mut Vec<Vec<u8>>| {
        if word.chars().count() >= 2 {
            out.push(word.to_lowercase().into_bytes());
        }
        word.clear();
    };

    for c in s.chars() {
        if is_cjk(c) {
            flush_word(&mut word, &mut out);
            if let Some(p) = prev_cjk {
                let mut bi = String::with_capacity(8);
                bi.push(p);
                bi.push(c);
                out.push(bi.into_bytes());
            }
            prev_cjk = Some(c);
            cjk_run += 1;
        } else {
            // end of a CJK run: a lone character still emits itself
            if cjk_run == 1
                && let Some(p) = prev_cjk
            {
                out.push(p.to_string().into_bytes());
            }
            prev_cjk = None;
            cjk_run = 0;
            if c.is_alphanumeric() {
                word.push(c);
            } else {
                flush_word(&mut word, &mut out);
            }
        }
    }
    if cjk_run == 1
        && let Some(p) = prev_cjk
    {
        out.push(p.to_string().into_bytes());
    }
    flush_word(&mut word, &mut out);
    out
}

/// Tokens with the byte span each came from in the ORIGINAL `text`:
/// `(token, start, end)` where `start..end` indexes `text` (a CJK bigram
/// spans both its characters, a lowercased word its source range). This
/// is what highlighting re-analyses a winning document's field with to
/// point `<em>` spans at the source.
///
/// Requires valid UTF-8 — invalid input yields no spans rather than
/// offsets that would be wrong once `from_utf8_lossy` shifted them. The
/// tokens themselves match [`tokenize`] on valid input (a test pins it).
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
/// ```
pub fn tokenize_spans(text: &[u8]) -> Vec<(Vec<u8>, usize, usize)> {
    let Ok(s) = core::str::from_utf8(text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut word = String::new();
    let mut word_start = 0usize;
    let mut prev_cjk: Option<(char, usize)> = None;
    let mut cjk_run = 0usize;
    let flush = |w: &mut String, ws: usize, we: usize, out: &mut Vec<(Vec<u8>, usize, usize)>| {
        if w.chars().count() >= 2 {
            out.push((w.to_lowercase().into_bytes(), ws, we));
        }
        w.clear();
    };
    for (idx, c) in s.char_indices() {
        if is_cjk(c) {
            flush(&mut word, word_start, idx, &mut out);
            if let Some((p, ps)) = prev_cjk {
                out.push((format!("{p}{c}").into_bytes(), ps, idx + c.len_utf8()));
            }
            prev_cjk = Some((c, idx));
            cjk_run += 1;
        } else {
            if cjk_run == 1
                && let Some((p, ps)) = prev_cjk
            {
                out.push((p.to_string().into_bytes(), ps, ps + p.len_utf8()));
            }
            prev_cjk = None;
            cjk_run = 0;
            if c.is_alphanumeric() {
                if word.is_empty() {
                    word_start = idx;
                }
                word.push(c);
            } else {
                flush(&mut word, word_start, idx, &mut out);
            }
        }
    }
    if cjk_run == 1
        && let Some((p, ps)) = prev_cjk
    {
        out.push((p.to_string().into_bytes(), ps, ps + p.len_utf8()));
    }
    flush(&mut word, word_start, s.len(), &mut out);
    out
}

#[cfg(test)]
mod tests {

    #[test]
    fn the_documented_word_breaks_hold() {
        let toks = |b: &[u8]| {
            tokenize(b).into_iter().map(|t| String::from_utf8(t).unwrap()).collect::<Vec<_>>()
        };
        assert_eq!(toks("abcабв".as_bytes()), ["abcабв"]);
        assert_eq!(toks(b"ab\xffcd"), ["ab", "cd"]);
        assert_eq!(toks("東京都".as_bytes()), ["東京", "京都"]);
        // extension B is not bigrammed
        assert_eq!(toks("\u{20000}\u{20001}\u{20002}".as_bytes()), ["\u{20000}\u{20001}\u{20002}"]);
    }

    use super::*;

    fn toks(s: &str) -> Vec<String> {
        tokenize(s.as_bytes()).into_iter().map(|t| String::from_utf8(t).unwrap()).collect()
    }

    #[test]
    fn latin_words_lowercased_min_two() {
        assert_eq!(toks("Hello, Rust world! a I"), vec!["hello", "rust", "world"]);
        assert_eq!(toks("v2.7-alpha"), vec!["v2", "alpha"]);
    }

    #[test]
    fn cjk_bigrams_no_dictionary() {
        assert_eq!(toks("全文检索"), vec!["全文", "文检", "检索"]);
        assert_eq!(toks("猫"), vec!["猫"], "lone CJK char = unigram");
        assert_eq!(toks("ひらがな"), vec!["ひら", "らが", "がな"]);
        assert_eq!(toks("한국어"), vec!["한국", "국어"]);
    }

    #[test]
    fn mixed_scripts_never_cross() {
        assert_eq!(
            toks("Rust搜索engine引擎x"),
            vec!["rust", "搜索", "engine", "引擎"],
            "boundaries split; trailing single latin char dropped"
        );
        assert_eq!(toks("日本語abc漢字"), vec!["日本", "本語", "abc", "漢字"]);
    }

    #[test]
    fn junk_and_empty() {
        assert!(toks("").is_empty());
        assert!(toks("!!! ...").is_empty());
        let bad = tokenize(&[0xFF, 0xFE, b'o', b'k', b'a', b'y']);
        assert_eq!(bad, vec![b"okay".to_vec()]);
    }

    // ---- tokenize_spans (highlighting) ------------------------------

    /// Spans must slice the ORIGINAL text back to the source of each
    /// token — a word to its (un-lowercased) source, a CJK bigram to both
    /// characters.
    #[test]
    fn spans_point_at_the_source() {
        let text = "a Quick brown 全文 fox";
        let spans = tokenize_spans(text.as_bytes());
        let got: Vec<(&str, &str)> = spans
            .iter()
            .map(|(t, s, e)| (std::str::from_utf8(t).unwrap(), &text[*s..*e]))
            .collect();
        assert_eq!(
            got,
            vec![
                ("quick", "Quick"), // token lowercased, span is the source
                ("brown", "brown"),
                ("全文", "全文"), // a two-char run is one bigram, no unigram
                ("fox", "fox"),
            ],
            "single-char 'a' dropped; every span slices its source"
        );
    }

    /// On valid UTF-8 the tokens must match `tokenize` exactly — the span
    /// variant is a superset, never a different tokenizer.
    #[test]
    fn spans_tokens_match_tokenize() {
        for s in [
            "rust full text search",
            "全文检索引擎 rust 実装",
            "Rust搜索engine引擎x",
            "a I v2.7-alpha",
        ] {
            let plain = tokenize(s.as_bytes());
            let with_spans: Vec<Vec<u8>> =
                tokenize_spans(s.as_bytes()).into_iter().map(|(t, _, _)| t).collect();
            assert_eq!(plain, with_spans, "token stream diverged for {s:?}");
        }
    }

    #[test]
    fn spans_invalid_utf8_is_empty() {
        assert!(tokenize_spans(&[0xFF, 0xFE, b'o', b'k']).is_empty());
    }
}
