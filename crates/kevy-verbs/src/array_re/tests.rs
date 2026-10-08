//! The engine's own properties; agreement with Redis is checked by the
//! reply tables in the crate's tests.

use super::Re;

fn hit(p: &str, s: &[u8]) -> bool {
    Re::compile(p.as_bytes(), false).expect("compiles").is_match(s)
}

#[test]
fn nested_counts_cost_passes_not_copies() {
    let re = Re::compile(b"((a{255}){255}){255}", false).expect("compiles");
    assert!(!re.is_match(&[b'a'; 1000]));
    let re = Re::compile(b"((a?){255}){255}b", false).expect("compiles");
    assert!(re.is_match(b"aaab"));
    assert!(!re.is_match(&[b'a'; 300]));
}

#[test]
fn alternation_is_not_first_match() {
    // a backtracker that commits to the first branch misses this
    assert!(hit("^(a|ab)c$", b"abc"));
    assert!(hit("^(ab|a)(bc|c)$", b"abc"));
    assert!(!hit("^(a|ab)$", b"abc"));
}

#[test]
fn counts_and_bounds() {
    assert!(hit("^a{2,3}$", b"aaa"));
    assert!(!hit("^a{2,3}$", b"aaaa"));
    assert!(hit("^(ab){2}$", b"abab"));
    assert!(hit("^a{,2}$", b""));
    assert!(hit("^x(ab)*y$", b"xababy"));
    assert!(!hit("^x(ab)*y$", b"xabay"));
}

#[test]
fn literal_patterns_compare_whole_values_and_others_stop_at_nul() {
    assert!(!hit("^ab$", b"ab\0"), "a literal pattern reads the true end");
    assert!(hit("^a.$", b"ab\0"), "the full matcher reads a NUL as the end");
    assert!(hit("^..$", b"ab\0"));
    assert!(hit("(b$)", b"ab\0"), "a captured whole pattern is not literal");
    assert!(!hit("(b)$", b"ab\0"));
}

#[test]
fn an_inline_flag_takes_the_rest_of_its_group() {
    assert!(!hit("x(?i)a|b", b"b"), "x(a|b), not (xa)|b");
    assert!(hit("x(?i)a|b", b"XB".to_ascii_lowercase().as_slice()));
    assert!(hit("(a(?i)b)c", b"aBc"));
    assert!(!hit("(a(?i)b)c", b"aBC"));
}

#[test]
fn an_optional_assertion_still_asserts() {
    assert!(!hit(r"(a|\<)*", b" "), "zero rounds go through the assertion");
    assert!(hit(r"(a|\<)*", b"b"));
    assert!(!hit(r"(\<\>)?", b"ab"));
    assert!(hit(r"(\<a|b)?", b" "), "a part that cannot match empty is skipped freely");
    assert!(hit(r"\<{0}", b" "), "a count of zero repeats nothing");
}

#[test]
fn one_word_and_many_word_positions_agree_across_the_word_edge() {
    let patterns = [
        "b$",
        "^a*b$",
        "a{61}b",
        "a{62}",
        "\\>",
        "\\b",
        "^(a|ab)*b?$",
        "(a*)*c",
        "^$",
        "x?$",
        "[^a]",
        "a{63}$",
        "\\<a",
    ];
    let mut compared = 0;
    for p in patterns {
        let super::Re::Full(root, _) = super::Re::compile(p.as_bytes(), false).expect("compiles")
        else {
            continue;
        };
        compared += 1;
        for len in 0..70 {
            for tail in [&b""[..], b"b", b"c", b" b"] {
                let mut s = vec![b'a'; len];
                s.extend_from_slice(tail);
                assert_eq!(
                    super::matcher::found(&root, &s),
                    super::matcher::found_wide(&root, &s),
                    "{p} on {len} a's then {tail:?}"
                );
            }
        }
    }
    assert!(compared >= 10, "only {compared} patterns reached the full matcher");
}
