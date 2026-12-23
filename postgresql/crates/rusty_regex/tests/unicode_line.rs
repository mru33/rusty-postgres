//! Tests for the expanded Unicode tables, grapheme clusters, line breaks,
//! full case folding and block properties.

use rusty_regex::Regex;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|err| panic!("pattern {pattern:?} should compile: {err}"))
}

fn matched(pattern: &str, haystack: &str) -> bool {
    re(pattern).is_match(haystack)
}

fn spans<'h>(pattern: &str, haystack: &'h str) -> Vec<&'h str> {
    re(pattern)
        .find_iter(haystack)
        .map(|m| m.as_str(haystack))
        .collect()
}

// ---------------------------------------------------------------------------
// Scripts beyond the original 26
// ---------------------------------------------------------------------------

#[test]
fn scripts_beyond_the_original_set() {
    assert!(matched(r"\p{Cherokee}", "Ꭰ"));
    assert!(matched(r"\p{Script=Mongolian}", "ᠠ"));
    assert!(matched(r"\p{Tifinagh}", "ⴰ"));
    assert!(matched(r"\p{Osage}", "𐒰"));
    assert!(matched(r"\p{Balinese}", "ᬅ"));
    assert!(matched(r"\p{Tagalog}", "ᜀ"));
    assert!(!matched(r"\p{Cherokee}", "a"));
    assert!(!matched(r"\p{Latin}", "Ꭰ"));
}

#[test]
fn inherited_script_and_in_prefix() {
    // `Inherited` is a script, not a block, despite starting with "In".
    assert!(matched(r"\p{Inherited}", "\u{301}"));
}

// ---------------------------------------------------------------------------
// \X extended grapheme clusters
// ---------------------------------------------------------------------------

#[test]
fn grapheme_combining_marks() {
    let clusters = spans(r"\X", "e\u{301}x");
    assert_eq!(clusters, vec!["e\u{301}", "x"]);
}

#[test]
fn grapheme_emoji_zwj_sequence() {
    let family = "👨\u{200D}👩\u{200D}👧";
    assert_eq!(spans(r"\X", family), vec![family]);
    let with_modifier = "👍🏽";
    assert_eq!(spans(r"\X", with_modifier), vec![with_modifier]);
}

#[test]
fn grapheme_regional_indicator_pairs() {
    assert_eq!(spans(r"\X", "🇯🇵"), vec!["🇯🇵"]);
    let clusters = spans(r"\X", "🇯🇵🇺");
    assert_eq!(clusters.len(), 2);
    assert_eq!(clusters[0], "🇯🇵");
    assert_eq!(clusters[1], "🇺");
}

#[test]
fn grapheme_crlf_is_one_cluster() {
    assert_eq!(spans(r"\X", "\r\n"), vec!["\r\n"]);
}

#[test]
fn grapheme_mixed_text() {
    let text = "e\u{301}👍🏽🇯🇵x";
    assert_eq!(re(r"\X").find_iter(text).count(), 4);
    assert_eq!(
        re(r"\X{2}").find(text).map(|m| m.as_str(text)),
        Some("e\u{301}👍🏽")
    );
}

#[test]
fn grapheme_captures() {
    let regex = re(r"(\X)(\X)");
    let caps = regex.captures("e\u{301}x").expect("match");
    assert_eq!(caps.get(1), Some("e\u{301}"));
    assert_eq!(caps.get(2), Some("x"));
}

// ---------------------------------------------------------------------------
// \R line breaks
// ---------------------------------------------------------------------------

#[test]
fn line_break_crlf_is_one_match() {
    let haystack = "a\r\nb";
    let m = re(r"\R").find(haystack).expect("match");
    assert_eq!((m.start, m.end), (1, 3));
}

#[test]
fn line_break_matches_every_separator() {
    for separator in [
        '\n', '\u{b}', '\u{c}', '\r', '\u{85}', '\u{2028}', '\u{2029}',
    ] {
        assert!(
            matched(r"\R", &separator.to_string()),
            "separator {separator:?}"
        );
    }
    assert!(!matched(r"\R", "x"));
}

#[test]
fn line_break_iteration() {
    let haystack = "a\r\nb\nc\u{2028}d";
    let found = spans(r"\R", haystack);
    assert_eq!(found, vec!["\r\n", "\n", "\u{2028}"]);
}

// ---------------------------------------------------------------------------
// Full case folding
// ---------------------------------------------------------------------------

#[test]
fn full_case_folding_special_cases() {
    let long_s = Regex::new_with_flags("s", true).expect("compile");
    assert!(long_s.is_match("ſ"));
    let final_sigma = Regex::new_with_flags("σ", true).expect("compile");
    assert!(final_sigma.is_match("ς"));
    let micro = Regex::new_with_flags("µ", true).expect("compile");
    assert!(micro.is_match("μ"));
    let kelvin = Regex::new_with_flags("K", true).expect("compile");
    assert!(kelvin.is_match("K"));
}

#[test]
fn full_case_folding_in_classes() {
    let regex = Regex::new_with_flags("[s]", true).expect("compile");
    assert!(regex.is_match("ſ"));
    let sharp = Regex::new_with_flags("ß", true).expect("compile");
    assert!(sharp.is_match("ẞ"));
}

#[test]
fn multi_character_folds_are_not_supported() {
    // Documented limitation: ß folds to "ss", which single-character
    // matching cannot express.
    let regex = Regex::new_with_flags("ss", true).expect("compile");
    assert!(!regex.is_match("ß"));
}

// ---------------------------------------------------------------------------
// Block properties
// ---------------------------------------------------------------------------

#[test]
fn block_properties() {
    assert!(matched(r"\p{InBasicLatin}", "a"));
    assert!(!matched(r"\p{InBasicLatin}", "α"));
    assert!(matched(r"\p{InCyrillic}", "Ж"));
    assert!(matched(r"\p{Block=Greek_and_Coptic}", "α"));
    assert!(matched(r"\p{InGreek and Coptic}", "α"));
    assert!(matched(r"\p{InEmoticons}", "😀"));
    assert!(matched(r"\P{InBasicLatin}", "α"));
    assert!(matched(r"\p{blk=Basic_Latin}", "Z"));
}

// ---------------------------------------------------------------------------
// Robustness
// ---------------------------------------------------------------------------

fn next_random(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    *state
}

#[test]
fn no_panic_with_unicode_and_line_syntax() {
    let tokens = [
        "a",
        "\\X",
        "\\R",
        "\\p{L}",
        "\\p{InBasicLatin}",
        "\\p{Greek}",
        "[",
        "]",
        "(",
        ")",
        "*",
        "+",
        "?",
        "|",
        "\\",
        "\\d",
        "\u{301}",
        "👍",
        "\u{200D}",
        "\r",
        "\n",
        "é",
        "(?i)",
        "&&",
        "--",
    ];
    let haystacks = ["", "abc", "e\u{301}", "👍🏽🇯🇵", "a\r\nb\u{2028}c", "αβ"];
    let mut state = 0xfeed_face_cafe_beefu64;
    for _ in 0..2_000 {
        let len = (next_random(&mut state) % 10) as usize;
        let pattern: String = (0..len)
            .map(|_| tokens[(next_random(&mut state) as usize) % tokens.len()])
            .collect();
        if let Ok(regex) = Regex::new(&pattern) {
            for haystack in haystacks {
                let _ = regex.is_match(haystack);
                let _ = regex.find(haystack);
                let _ = regex.captures(haystack);
                let _ = regex.find_iter(haystack).count();
            }
        }
    }
}
