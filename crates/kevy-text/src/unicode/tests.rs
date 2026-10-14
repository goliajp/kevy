use super::*;

fn norm(s: &str) -> String {
    Chars::new(s.as_bytes()).map(|(c, _, _)| c).collect()
}

#[test]
fn tables_are_sorted_for_binary_search() {
    assert!(fold::FOLD.windows(2).all(|w| w[0].0 < w[1].0));
    assert!(compose::COMPOSE.windows(2).all(|w| (w[0].0, w[0].1) < (w[1].0, w[1].1)));
    for t in [&class::BIGRAM[..], &class::MARK[..], &compose::SECOND[..]] {
        assert!(t.iter().all(|&(lo, hi)| lo <= hi));
        assert!(t.windows(2).all(|w| w[0].1 < w[1].0));
    }
}

#[test]
fn ranges_hold_their_ends_and_nothing_between() {
    assert!(is_bigram('\u{4E00}') && is_bigram('\u{9FFF}') && is_bigram('\u{3400}'));
    assert!(is_bigram('\u{20000}') && is_bigram('\u{323B0}'), "extension B and J");
    assert!(is_bigram('あ') && is_bigram('ア') && is_bigram('ー') && is_bigram('가'));
    assert!(!is_bigram('・') && !is_bigram('゠') && !is_bigram('゛') && !is_bigram('。'));
    assert!(!is_bigram('a') && !is_bigram('é') && !is_bigram('\u{3000}'));
    assert!(is_mark('\u{301}') && is_mark('\u{3099}') && !is_mark('a') && !is_mark('あ'));
}

#[test]
fn hangul_composes_by_the_algorithm() {
    assert_eq!(compose('\u{1100}', '\u{1161}'), Some('가'));
    assert_eq!(compose('가', '\u{11A8}'), Some('각'));
    assert_eq!(compose('각', '\u{11A8}'), None, "an LVT syllable takes no second T");
    assert_eq!(compose('\u{1112}', '\u{1175}'), Some('히'));
    assert_eq!(compose('\u{D7A3}', '\u{11A8}'), None);
}

#[test]
fn table_composition_matches_nfc() {
    assert_eq!(compose('e', '\u{301}'), Some('é'));
    assert_eq!(compose('か', '\u{3099}'), Some('が'));
    assert_eq!(compose('ハ', '\u{309A}'), Some('パ'));
    assert_eq!(compose('a', 'b'), None);
    assert_eq!(compose('あ', '\u{3099}'), None, "あ has no voiced form");
}

#[test]
fn the_stream_folds_composes_and_drops() {
    assert_eq!(norm("ＡＢｃ１"), "ABc1");
    assert_eq!(norm("ｶﾞｷﾟ"), "ガキ\u{309A}");
    assert_eq!(norm("葛\u{E0100}"), "葛");
    assert_eq!(norm("\u{2F00}\u{2E9F}"), "一母");
    assert_eq!(norm("\u{FA11}\u{FA10}"), "\u{FA11}\u{585A}", "FA11 is a unified ideograph");
    assert_eq!(norm("\u{3164}"), "", "hangul filler");
}

#[test]
fn source_ranges_cover_every_byte() {
    let text = "ｶﾞx\u{E0100}y";
    let got: Vec<Sourced> = Chars::new(text.as_bytes()).collect();
    assert_eq!(got, [('ガ', 0, 6), ('x', 6, 11), ('y', 11, 12)]);
}

#[test]
fn every_joining_character_is_flagged_by_its_leading_bytes() {
    let joins = |c: char| {
        in_ranges(c, &compose::SECOND) || ('\u{1161}'..='\u{11C2}').contains(&c) || dropped(c)
    };
    let seconds = compose::SECOND.iter().flat_map(|&(lo, hi)| lo..=hi);
    let dropped_set =
        ('\u{FE00}'..='\u{FE0F}').chain('\u{E0100}'..='\u{E01EF}').chain(['\u{115F}', '\u{1160}']);
    let jamo = '\u{1161}'..='\u{11C2}';
    // a source that folds into a joining character joins too
    let folding = fold::FOLD.iter().filter(|&&(_, to)| joins(to)).map(|&(from, _)| from);
    let mut n = 0;
    for c in seconds.chain(dropped_set).chain(jamo).chain(folding) {
        let mut buf = [0u8; 4];
        assert!(may_join(c.encode_utf8(&mut buf).as_bytes()), "U+{:04X}", c as u32);
        n += 1;
    }
    assert!(n > 400, "checked {n}");
    assert!(
        !may_join(b"a")
            && !may_join(b"")
            && !may_join("京".as_bytes())
            && !may_join("，".as_bytes())
    );
}
