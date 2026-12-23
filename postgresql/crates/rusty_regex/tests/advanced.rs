//! Tests for Unicode properties, class set operations, ARE extras, options,
//! the DFA fast path and input limits.

use rusty_regex::{Regex, RegexError};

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
// Unicode properties
// ---------------------------------------------------------------------------

#[test]
fn unicode_property_letter() {
    assert_eq!(spans(r"\p{L}+", "ab12αβγ-"), vec!["ab", "αβγ"]);
}

#[test]
fn unicode_property_uppercase() {
    assert_eq!(spans(r"\p{Lu}", "aAéÉ"), vec!["A", "É"]);
    assert_eq!(spans(r"\p{Ll}", "aAéÉ"), vec!["a", "é"]);
}

#[test]
fn unicode_property_scripts() {
    assert_eq!(spans(r"\p{Greek}+", "abcαβγdef"), vec!["αβγ"]);
    assert!(matched(r"\p{Han}", "漢字"));
    assert!(!matched(r"\p{Han}", "abc"));
    assert!(matched(r"\p{Cyrillic}", "Ж"));
    assert!(matched(r"\p{Script=Greek}", "α"));
    assert!(matched(r"\p{sc=Han}", "漢"));
}

#[test]
fn unicode_property_negated() {
    assert_eq!(spans(r"\P{L}+", "ab12αβγ-"), vec!["12", "-"]);
    assert_eq!(spans(r"\P{Greek}+", "abcα"), vec!["abc"]);
}

#[test]
fn unicode_property_long_names() {
    assert!(matched(r"\p{Letter}", "α"));
    assert!(matched(r"\p{General_Category=Lu}", "A"));
    assert!(!matched(r"\p{General_Category=Lu}", "a"));
    assert!(matched(r"\p{gc=Nd}", "5"));
    assert!(matched(r"\p{Number}", "5"));
}

#[test]
fn unicode_property_posix_aliases() {
    assert_eq!(
        re(r"\p{Alpha}+").find("12ab34").map(|m| (m.start, m.end)),
        re(r"[[:alpha:]]+").find("12ab34").map(|m| (m.start, m.end))
    );
    assert!(matched(r"\p{Alphabetic}", "é"));
    assert!(matched(r"\p{White_Space}", "\t"));
}

#[test]
fn unicode_property_inside_class() {
    assert_eq!(spans(r"[\p{Greek}\d]+", "12αβx"), vec!["12αβ"]);
    assert!(matched(r"[\p{Lu}\d]+", "A1"));
}

#[test]
fn unicode_property_errors() {
    assert!(Regex::new(r"\p{NotAThing}").is_err());
    assert!(matches!(Regex::new(r"\p{L"), Err(RegexError::Parse(_))));
    assert!(matches!(Regex::new(r"\p"), Err(RegexError::Parse(_))));
}

// ---------------------------------------------------------------------------
// Character-class set operations
// ---------------------------------------------------------------------------

#[test]
fn class_intersection() {
    assert_eq!(spans(r"[a-z&&[^aeiou]]+", "hello"), vec!["h", "ll"]);
}

#[test]
fn class_difference() {
    assert_eq!(spans(r"[a-z--[aeiou]]+", "hello"), vec!["h", "ll"]);
}

#[test]
fn class_symmetric_difference() {
    // [a-m] ~~ [h-z] leaves [a-g] and [n-z].
    let vowels = re(r"[a-m~~[h-z]]");
    for (c, expected) in [
        ('a', true),
        ('g', true),
        ('h', false),
        ('m', false),
        ('n', true),
        ('z', true),
    ] {
        assert_eq!(vowels.is_match(&c.to_string()), expected, "character {c:?}");
    }
}

#[test]
fn class_chained_operations() {
    let regex = re(r"[a-z&&[^m-p]&&[^aeiou]]+");
    assert_eq!(
        spans(r"[a-z&&[^m-p]&&[^aeiou]]+", "abc mno xyz"),
        vec!["bc", "xyz"]
    );
    assert!(!regex.is_match("a"));
    assert!(!regex.is_match("n"));
}

#[test]
fn class_nested_union() {
    assert_eq!(spans(r"[a-c[xyz]]+", "abcxqyz"), vec!["abcx", "yz"]);
}

#[test]
fn class_set_operations_with_properties() {
    // Letters that are not Greek.
    assert_eq!(spans(r"[\p{L}--\p{Greek}]+", "abαβcd"), vec!["ab", "cd"]);
    // Greek letters or digits.
    assert_eq!(spans(r"[\p{Greek}~~\p{Nd}]+", "12αβ3"), vec!["12αβ3"]);
}

#[test]
fn class_literal_operators() {
    // Operators without a right operand are literal characters.
    assert!(matched(r"[a&&]", "&"));
    assert!(matched(r"[a~~]", "~"));
    assert!(matched(r"[a--]", "-"));
}

// ---------------------------------------------------------------------------
// Word boundaries
// ---------------------------------------------------------------------------

#[test]
fn word_start_boundary() {
    assert_eq!(re(r"\mcat").find("a cat").map(|m| m.start), Some(2));
    assert!(!matched(r"\mcat", "scat"));
    assert!(matched(r"\mcat", "cat"));
}

#[test]
fn word_end_boundary() {
    assert_eq!(
        re(r"cat\M").find("cat!").map(|m| (m.start, m.end)),
        Some((0, 3))
    );
    assert!(!matched(r"cat\M", "cats"));
}

#[test]
fn word_boundary_shortcuts() {
    assert_eq!(spans(r"\ycat\y", "cat scatter cat"), vec!["cat", "cat"]);
    assert_eq!(re(r"\Ycat").find("scat").map(|m| m.start), Some(1));
    assert!(!matched(r"\Ycat", " cat"));
}

// ---------------------------------------------------------------------------
// Embedded options
// ---------------------------------------------------------------------------

#[test]
fn option_n_newline_sensitive() {
    assert!(!matched("(?n)a.b", "a\nb"));
    assert!(matched("(?n)a.b", "axb"));
    assert!(matched("(?n)^b$", "a\nb"));
    assert!(!matched("(?n)^b$", "ab"));
    assert!(!matched("(?n)a[^x]b", "a\nb"));
}

#[test]
fn option_m_is_newline_sensitive() {
    assert!(matched("(?m)^b$", "a\nb"));
    assert!(!matched("(?m)^b$", "ab"));
}

#[test]
fn option_s_restores_dot() {
    assert!(matched("(?n)a(?s).b", "a\nb"));
    assert!(!matched("(?n)a(?n).b", "a\nb"));
    assert!(!matched("(?n:.)x", "\nx"));
    assert!(matched("(?s:.)x", "\nx"));
    // A scoped flag does not leak past its group.
    assert!(matched("(?n:a).b", "a\nb"));
}

#[test]
fn option_x_expanded() {
    assert!(matched("(?x) a b # trailing comment\n c", "abc"));
    assert!(!matched("(?x) a b # trailing comment\n c", "a b c"));
    // Whitespace inside a bracket expression stays significant.
    assert!(matched("(?x)[ a]", " "));
    assert!(matched("(?x)[ a]", "a"));
}

#[test]
fn option_q_quoted() {
    assert!(matched(r"(?q)a.b*", "a.b*"));
    assert!(!matched(r"(?q)a.b*", "axbb"));
    assert!(matched(r"(?q)a.b\Ec+", "a.bccc"));
    assert!(!matched(r"(?q)a.b\Ec+", "axbccc"));
    assert!(matched(r"(?q)a|b", "a|b"));
    assert!(!matched(r"(?q)a|b", "ab"));
}

#[test]
fn option_c_case_sensitive() {
    assert!(matched("(?i)ab(?c)cd", "ABcd"));
    assert!(!matched("(?i)ab(?c)cd", "ABCD"));
}

#[test]
fn option_scoped_groups() {
    assert!(matched("(?i:ab)c", "ABc"));
    assert!(!matched("(?i:ab)c", "ABC"));
    assert!(matched("a(?i:b)c", "aBc"));
}

// ---------------------------------------------------------------------------
// DFA fast path agreement
// ---------------------------------------------------------------------------

#[test]
fn dfa_and_pike_agree_on_public_api() {
    let patterns = [
        "a",
        "a+",
        "a*b",
        "(a|b)+",
        "^abc$",
        r"\bword\b",
        r"\p{Greek}+",
        "[a-z&&[^aeiou]]+",
        "(?n)^a.b$",
        "(?i)hello",
        r"(\w+)\s+\1",
        "a{2,4}",
        "a+?b",
        "(?x) a b c",
        r"\ma\M",
    ];
    let haystacks = [
        "",
        "a",
        "ab",
        "abc",
        "hello",
        "HELLO",
        "word word",
        "αβγ",
        "a\nb",
        "aa aa",
        "abcabc",
        "x",
    ];
    for pattern in patterns {
        let regex = re(pattern);
        for haystack in haystacks {
            assert_eq!(
                regex.is_match(haystack),
                regex.find(haystack).is_some(),
                "pattern {pattern:?} haystack {haystack:?}"
            );
            assert_eq!(
                regex.is_match(haystack),
                regex.captures(haystack).is_some(),
                "captures disagree for {pattern:?} on {haystack:?}"
            );
        }
    }
}

#[test]
fn dfa_path_handles_long_input() {
    let regex = re(r"^(\p{L}+)\s+\d+$");
    let haystack = format!("{} 42", "αβγ".repeat(10_000));
    assert!(regex.is_match(&haystack));
    assert!(!regex.is_match(&format!("{haystack}x")));
}

// ---------------------------------------------------------------------------
// Limits
// ---------------------------------------------------------------------------

#[test]
fn input_length_limit() {
    let regex = re("a+").with_input_limit(3);
    assert_eq!(regex.input_limit(), Some(3));
    assert!(regex.is_match("aaa"));
    assert!(!regex.is_match("aaaa"));
    assert_eq!(regex.find("aaaa"), None);
    assert!(regex.captures("aaaa").is_none());
    assert_eq!(regex.find_iter("aaaa").count(), 0);
    assert!(re("a+").is_match("aaaa"));
}

#[test]
fn capped_repetition_expansion() {
    assert_eq!(Regex::new("a{10001}").err(), Some(RegexError::TooLarge));
    assert_eq!(
        Regex::new("(a{10000}){10000}").err(),
        Some(RegexError::TooLarge)
    );
    // The largest single bound still compiles under the program cap.
    assert!(Regex::new("a{10000}").is_ok());
    // A smaller unrolled repetition matches exactly its bound.
    let regex = re("a{300}");
    assert!(regex.is_match(&"a".repeat(300)));
    assert!(!regex.is_match(&"a".repeat(299)));
}

#[test]
fn pathological_patterns_with_unicode_classes() {
    let regex = re(r"(\p{L}+)+\p{Nd}$");
    let haystack = format!("{}1", "a".repeat(50_000));
    assert!(regex.is_match(&haystack));
    assert!(!regex.is_match(&format!("{haystack}x")));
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
fn no_panic_on_new_syntax() {
    let alphabet: Vec<char> = "ab01\\p{}LGreekHanSc=&&-~[]()?*+|^$.:,nmsxqic \né\n"
        .chars()
        .collect();
    let haystacks = ["", "abc", "αβγ12", "a\nb", "A.B*", "[a&&b]"];
    let mut state = 0xdead_beef_1234_5678u64;
    for _ in 0..2_000 {
        let len = (next_random(&mut state) % 26) as usize;
        let pattern: String = (0..len)
            .map(|_| alphabet[(next_random(&mut state) as usize) % alphabet.len()])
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
