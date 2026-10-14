//! CJK search end to end through a segment: what a reader of Chinese,
//! Japanese or Korean text expects a query to find.

use crate::{TextSegment, cold::highlight_fields};

fn keys(hits: &[crate::TextMatch]) -> Vec<String> {
    let mut k: Vec<String> =
        hits.iter().map(|m| String::from_utf8(m.key.clone()).unwrap()).collect();
    k.sort_unstable();
    k
}

fn corpus(positions: bool) -> TextSegment {
    let mut seg = if positions { TextSegment::with_positions() } else { TextSegment::new() };
    seg.apply(b"tokyo", Some("東京都の天気".as_bytes()));
    seg.apply(b"kyoto", Some("京都の紅葉".as_bytes()));
    seg.apply(b"rust", Some("Rust 入門 ガイド".as_bytes()));
    seg.apply(b"hangul", Some("한국어 검색 엔진".as_bytes()));
    seg
}

#[test]
fn one_character_finds_the_character_anywhere() {
    let seg = corpus(false);
    // 京 is inside 東京都 and starts 京都
    assert_eq!(keys(&seg.matches("京".as_bytes(), 10)), ["kyoto", "tokyo"]);
    // 都 ends 東京都 and is in the middle of 京都
    assert_eq!(keys(&seg.matches("都".as_bytes(), 10)), ["kyoto", "tokyo"]);
    assert_eq!(keys(&seg.matches("気".as_bytes(), 10)), ["tokyo"]);
    assert_eq!(keys(&seg.matches("국".as_bytes(), 10)), ["hangul"]);
}

#[test]
fn a_longer_query_is_matched_by_its_bigrams_alone() {
    let seg = corpus(false);
    // 京都 is a bigram of both documents; the characters 京 and 都 are not
    // query tokens, so nothing else matches
    assert_eq!(keys(&seg.matches("京都".as_bytes(), 10)), ["kyoto", "tokyo"]);
    assert_eq!(keys(&seg.matches("天気".as_bytes(), 10)), ["tokyo"]);
}

#[test]
fn indexing_the_characters_adds_no_length() {
    // the characters take no position and add no length, so a query of
    // two or more characters scores exactly as it does against bigrams
    let mut seg = TextSegment::new();
    seg.apply(b"a", Some("全文检索".as_bytes()));
    seg.apply(b"b", Some("检索 rust".as_bytes()));
    // a: 全文 文检 检索; b: 检索 rust
    assert_eq!(seg.total_len_in(&[]), 5);
    assert_eq!(seg.stats().docs, 2);
}

#[test]
fn phrases_follow_positions_through_the_characters() {
    let seg = corpus(true);
    let q = |s: &str| keys(&seg.matches_query(s.as_bytes(), 10, None));
    assert_eq!(q("\"東京都の天気\""), ["tokyo"]);
    assert_eq!(q("\"入門 ガイド\""), ["rust"]);
    // a lone character next to a word: 門 shares the position of 入門
    assert_eq!(q("\"門 ガイド\""), ["rust"]);
    assert!(q("\"入 ガイド\"").is_empty(), "入 is not next to ガイド");
}

#[test]
fn width_and_composition_variants_meet() {
    let mut seg = TextSegment::new();
    seg.apply(b"half", Some("ｶﾞｲﾄﾞ ＲＵＳＴ".as_bytes()));
    seg.apply(b"nfd", Some("か\u{3099}いと\u{3099}".as_bytes()));
    assert_eq!(keys(&seg.matches("ガイド".as_bytes(), 10)), ["half"]);
    assert_eq!(keys(&seg.matches("がいど".as_bytes(), 10)), ["nfd"]);
    assert_eq!(keys(&seg.matches(b"rust", 10)), ["half"]);
}

#[test]
fn typo_tolerance_leaves_cjk_exact() {
    let mut seg = TextSegment::new();
    seg.apply(b"a", Some("東京".as_bytes()));
    // 亰 differs from 京 in one UTF-8 byte
    seg.apply(b"b", Some("東亰".as_bytes()));
    seg.apply(b"c", Some(b"quick"));
    let typo = |s: &str| keys(&seg.matches_query_typo(s.as_bytes(), 10, None, 2));
    assert_eq!(typo("東京"), ["a"]);
    assert_eq!(typo("quack"), ["c"], "a word still tolerates typos");
}

#[test]
fn prefix_stems_holding_cjk_match_as_written() {
    let seg = corpus(true);
    let q = |s: &str| keys(&seg.matches_query(s.as_bytes(), 10, None));
    assert_eq!(q("東京都*"), ["tokyo"]);
    assert_eq!(q("京*"), ["kyoto", "tokyo"]);
    assert_eq!(q("ｒｕ*"), ["rust"]);
}

#[test]
fn highlight_marks_each_occurrence_of_one_character() {
    let fields = vec!["東京と京都".as_bytes().to_vec()];
    let spans = highlight_fields(&fields, "京".as_bytes());
    let text = std::str::from_utf8(&fields[0]).unwrap();
    let got: Vec<&str> = spans[0].1.iter().map(|&(s, e)| &text[s..e]).collect();
    assert_eq!(got, ["京", "京"]);
    let spans = highlight_fields(&fields, "京都".as_bytes());
    let got: Vec<&str> = spans[0].1.iter().map(|&(s, e)| &text[s..e]).collect();
    assert_eq!(got, ["京都"]);
}

/// The hot index answers a one-character query by merging the stored
/// terms the character begins; a frozen bucket stores the character
/// itself. Both must score every document identically.
#[test]
fn a_merged_character_scores_as_a_stored_one() {
    use crate::{CorpusStats, cold::score_cold};
    use std::collections::HashMap;
    let docs = [
        ("a", "東京都の京都"),
        ("b", "京"),
        ("c", "東京 京都 京都府"),
        ("d", "京阪神 rust"),
        ("e", "南京"),
    ];
    let mut hot = TextSegment::new();
    for (k, t) in docs {
        hot.apply(k.as_bytes(), Some(t.as_bytes()));
    }
    let df = hot.local_df("京".as_bytes());
    assert_eq!(df, 5, "every document holds 京");
    let total: u64 = hot.total_len_in(&[]);
    let stats =
        CorpusStats::new(5.0, total as f64 / 5.0, HashMap::from([("京".as_bytes().to_vec(), df)]));
    let hot_scores: HashMap<Vec<u8>, f64> = hot
        .matches_scored("京".as_bytes(), 10, Some(&stats))
        .into_iter()
        .map(|m| (m.key, m.score))
        .collect();
    let keys: Vec<Vec<u8>> = docs.iter().map(|(k, _)| k.as_bytes().to_vec()).collect();
    let bucket = hot.freeze_docs(&keys).expect("froze");
    let mut cold = HashMap::new();
    score_cold(&bucket.terms["京".as_bytes()], "京".as_bytes(), &stats, &|_| false, &mut cold)
        .expect("decodes");
    assert_eq!(hot_scores.len(), 5);
    for (k, s) in &hot_scores {
        assert!((cold[k] - s).abs() < 1e-12, "{k:?}: hot {s} cold {}", cold[k]);
    }
    // 京 occurs three times in c and once in d, so c outscores d
    assert!(hot_scores[&b"c".to_vec()] > hot_scores[&b"d".to_vec()]);
}

#[test]
fn a_field_scope_holds_for_characters_and_phrases() {
    use crate::{QueryOpts, SegmentShape};
    let mut seg =
        TextSegment::with_shape(SegmentShape::default().with_fields(2).with_positions(true));
    let doc = |t: &str, b: &str| [(t.as_bytes().to_vec(), 1.0), (b.as_bytes().to_vec(), 1.0)];
    seg.apply_doc(b"t", Some(&doc("東京の天気", "rust")), &[]);
    seg.apply_doc(b"b", Some(&doc("rust", "東京の天気")), &[]);
    // the title of one, the body of the other: 京 inside 東京の
    let q = |s: &str, f: &[usize]| {
        keys(&seg.matches_query_with(s.as_bytes(), 10, QueryOpts::default().with_fields(f)))
    };
    assert_eq!(q("京", &[0]), ["t"]);
    assert_eq!(q("京", &[1]), ["b"]);
    assert_eq!(q("\"京 の\"", &[0]), ["t"], "京 is next to の");
    assert!(q("\"東 の\"", &[0]).is_empty(), "東 is not next to の");
    assert_eq!(q("\"の天気\"", &[0]), ["t"]);
    // a phrase may not run from one field into the next
    let mut two =
        TextSegment::with_shape(SegmentShape::default().with_fields(2).with_positions(true));
    two.apply_doc(b"x", Some(&doc("入門", "ガイド")), &[]);
    assert!(
        keys(&two.matches_query_with(
            "\"門 ガイド\"".as_bytes(),
            10,
            QueryOpts::default().with_fields(&[0, 1])
        ))
        .is_empty()
    );
}

#[test]
fn a_cross_shard_query_counts_documents_per_character() {
    let seg = corpus(false);
    let df: Vec<(Vec<u8>, u32)> =
        seg.query_df_in("京 天気".as_bytes(), crate::QueryOpts::default());
    let got: Vec<(String, u32)> =
        df.into_iter().map(|(t, n)| (String::from_utf8(t).unwrap(), n)).collect();
    assert_eq!(got, [("京".into(), 2), ("天気".into(), 1)]);
}
