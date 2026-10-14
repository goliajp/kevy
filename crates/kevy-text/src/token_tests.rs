use super::*;

fn toks(s: &str) -> Vec<String> {
    tokenize(s.as_bytes()).into_iter().map(|t| String::from_utf8(t).unwrap()).collect()
}

fn index(s: &str) -> Vec<(String, u32)> {
    index_spans(s.as_bytes())
        .into_iter()
        .map(|t| (String::from_utf8(t.token).unwrap(), t.pos))
        .collect()
}

#[test]
fn the_documented_word_breaks_hold() {
    assert_eq!(toks("abcабв"), ["abcабв"]);
    assert_eq!(tokenize(b"ab\xffcd"), [b"ab".to_vec(), b"cd".to_vec()]);
    assert_eq!(toks("東京都"), ["東京", "京都"]);
}

#[test]
fn latin_words_lowercased_min_two() {
    assert_eq!(toks("Hello, Rust world! a I"), vec!["hello", "rust", "world"]);
    assert_eq!(toks("v2.7-alpha"), vec!["v2", "alpha"]);
    assert_eq!(toks("ÉCOLE Straße"), vec!["école", "straße"]);
}

#[test]
fn cjk_bigrams_no_dictionary() {
    assert_eq!(toks("全文检索"), vec!["全文", "文检", "检索"]);
    assert_eq!(toks("猫"), vec!["猫"], "lone CJK char = unigram");
    assert_eq!(toks("ひらがな"), vec!["ひら", "らが", "がな"]);
    assert_eq!(toks("한국어"), vec!["한국", "국어"]);
    assert_eq!(toks("ㄅㄆㄇ"), vec!["ㄅㄆ", "ㄆㄇ"], "bopomofo");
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
fn every_han_extension_is_bigrammed() {
    // extension B, G and J (Unicode 17), and the iteration mark
    assert_eq!(toks("\u{20000}\u{20001}\u{20002}"), ["\u{20000}\u{20001}", "\u{20001}\u{20002}"]);
    assert_eq!(toks("𠮷野家"), ["𠮷野", "野家"]);
    assert_eq!(toks("\u{30000}\u{323B0}"), ["\u{30000}\u{323B0}"]);
    assert_eq!(toks("時々"), ["時々"]);
    assert_eq!(toks("〇〇"), ["〇〇"]);
}

#[test]
fn kana_marks_and_punctuation_are_not_letters() {
    // the middle dot and the double hyphen sit in the katakana block
    assert_eq!(toks("ジョン・スミス"), ["ジョ", "ョン", "スミ", "ミス"]);
    assert_eq!(toks("ア゠イ"), ["ア", "イ"]);
    // the prolonged sound mark is a letter
    assert_eq!(toks("コーヒー"), ["コー", "ーヒ", "ヒー"]);
}

#[test]
fn width_folds_both_ways() {
    assert_eq!(toks("ＲＵＳＴ ｒｕｓｔ"), ["rust", "rust"]);
    assert_eq!(toks("１２３"), ["123"]);
    assert_eq!(toks("ｶﾀｶﾅ"), toks("カタカナ"));
    // a halfwidth voiced mark composes with the kana before it
    assert_eq!(toks("ｶﾞｲﾄﾞ"), toks("ガイド"));
    assert_eq!(toks("ﾊﾟﾝ"), toks("パン"));
    assert_eq!(toks("ﾊﾝｸﾞﾙ ﾍﾞﾙ"), toks("ハングル ベル"));
}

#[test]
fn decomposed_text_composes() {
    // kana + combining voiced / semi-voiced mark
    assert_eq!(toks("か\u{3099}き\u{3099}"), toks("がぎ"));
    assert_eq!(toks("ハ\u{309A}ン"), toks("パン"));
    // conjoining jamo, with and without a final consonant
    assert_eq!(toks("\u{1112}\u{1161}\u{11AB}\u{1100}\u{1173}\u{11AF}"), toks("한글"));
    // Latin letter + combining accent, which used to break the word
    assert_eq!(toks("cafe\u{301} re\u{301}sume\u{301}"), toks("café résumé"));
}

#[test]
fn compatibility_ideographs_and_radicals_fold() {
    // CJK compatibility ideograph → its unified ideograph
    assert_eq!(toks("\u{F900}\u{F901}"), toks("\u{8C48}\u{66F4}"));
    assert_eq!(toks("\u{2F800}"), toks("\u{4E3D}"));
    // Kangxi radicals → ideographs
    assert_eq!(toks("\u{2F47}\u{2F49}"), toks("日月"));
    // hangul compatibility jamo fold to leading / vowel jamo (NFKC never
    // makes one a trailing consonant) and compose
    assert_eq!(toks("\u{314E}\u{314F}"), toks("하"));
}

#[test]
fn variation_selectors_do_not_split() {
    assert_eq!(toks("葛\u{E0100}城"), toks("葛城"));
    assert_eq!(toks("辻\u{FE00}本"), toks("辻本"));
}

#[test]
fn junk_and_empty() {
    assert!(toks("").is_empty());
    assert!(toks("!!! ...").is_empty());
    let bad = tokenize(&[0xFF, 0xFE, b'o', b'k', b'a', b'y']);
    assert_eq!(bad, vec![b"okay".to_vec()]);
}

#[test]
fn invalid_utf8_reads_like_from_utf8_lossy() {
    for bytes in [
        &b"\xe4\xbaab"[..],
        b"\xf0\x9f\x98",
        b"ab\xe0\x80\x80cd",
        b"\xed\xa0\x80x",
        "東\u{FFFD}京".as_bytes(),
        b"\xff\xfe\xfd",
    ] {
        let lossy = String::from_utf8_lossy(bytes).into_owned();
        assert_eq!(tokenize(bytes), tokenize(lossy.as_bytes()), "{bytes:?}");
    }
}

#[test]
fn a_document_indexes_each_character_on_its_own_position() {
    // one position per word and per character; a bigram sits on its first
    // character's position
    assert_eq!(
        index("東京都 rust"),
        [
            ("東京".into(), 0),
            ("東".into(), 0),
            ("京都".into(), 1),
            ("京".into(), 1),
            ("都".into(), 2),
            ("rust".into(), 3),
        ]
    );
    // a one-character run is one positioned token, as in a query
    assert_eq!(index("猫 rust"), [("猫".into(), 0), ("rust".into(), 1)]);
}

#[test]
fn a_phrase_ends_each_run_with_its_last_character() {
    let p = |s: &str| -> Vec<String> {
        phrase_tokens(s.as_bytes()).into_iter().map(|t| String::from_utf8(t).unwrap()).collect()
    };
    assert_eq!(p("入門 ガイド"), ["入門", "門", "ガイ", "イド", "ド"]);
    assert_eq!(p("rust 猫"), ["rust", "猫"]);
    assert!(p("東京").is_empty(), "one query term is not a phrase");
    assert!(p("rust").is_empty());
}

#[test]
fn query_tokens_are_the_documents_positioned_tokens() {
    for s in ["東京都 rust", "猫", "全文检索引擎 rust 実装", "ｶﾞｲﾄﾞ ＡＢ", "a I v2.7-alpha"]
    {
        let positioned: Vec<Vec<u8>> = {
            let mut v = Vec::new();
            analyze(s.as_bytes(), Mode::Index, |t| {
                if t.positioned {
                    v.push(t.text.to_vec());
                }
            });
            v
        };
        assert_eq!(tokenize(s.as_bytes()), positioned, "{s:?}");
    }
}

/// Spans must slice the ORIGINAL text back to the source of each token
/// — a word to its (un-lowercased) source, a CJK bigram to both
/// characters, a folded or composed character to all its bytes.
#[test]
fn spans_point_at_the_source() {
    let text = "a Quick brown 全文 fox ｶﾞ";
    let spans = tokenize_spans(text.as_bytes());
    let got: Vec<(&str, &str)> =
        spans.iter().map(|(t, s, e)| (std::str::from_utf8(t).unwrap(), &text[*s..*e])).collect();
    assert_eq!(
        got,
        vec![
            ("quick", "Quick"),
            ("brown", "brown"),
            ("全文", "全文"),
            ("全", "全"),
            ("文", "文"),
            ("fox", "fox"),
            ("ガ", "ｶﾞ"),
        ],
        "single-char 'a' dropped; every span slices its source"
    );
}

#[test]
fn spans_on_invalid_utf8_index_the_original_bytes() {
    let bytes = b"\xff\xfeok";
    assert_eq!(tokenize_spans(bytes), [(b"ok".to_vec(), 2, 4)]);
}

#[test]
fn prefix_stems_normalize() {
    assert_eq!(normalized_lower("ＲＵＳＴ".as_bytes()), b"rust");
    assert_eq!(normalized_lower("E\u{301}C".as_bytes()), "éc".as_bytes());
}
