//! Behavioural tests for the regular-expression engine.

use rusty_regex::{
    Regex, RegexError, like_match, like_match_with_escape, like_to_regex, similar_match,
    similar_to_regex,
};

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|err| panic!("pattern {pattern:?} should compile: {err}"))
}

fn span(pattern: &str, haystack: &str) -> Option<(usize, usize)> {
    re(pattern).find(haystack).map(|m| (m.start, m.end))
}

fn matched(pattern: &str, haystack: &str) -> bool {
    re(pattern).is_match(haystack)
}

fn err(pattern: &str) -> RegexError {
    match Regex::new(pattern) {
        Err(error) => error,
        Ok(_) => panic!("pattern {pattern:?} should not compile"),
    }
}

// ---------------------------------------------------------------------------
// Literals, dot, anchors
// ---------------------------------------------------------------------------

#[test]
fn literal_match() {
    assert_eq!(span("abc", "xxabcxx"), Some((2, 5)));
}

#[test]
fn literal_no_match() {
    assert_eq!(span("abc", "abx"), None);
}

#[test]
fn dot_matches_any_character() {
    assert!(matched("a.b", "a b"));
    assert!(matched("a.b", "a\tb"));
}

#[test]
fn dot_matches_newline() {
    assert!(matched("a.b", "a\nb"));
    assert!(matched("a.*b", "a\nx\ny\nb"));
}

#[test]
fn dot_is_one_unicode_scalar() {
    assert_eq!(span(".", "é"), Some((0, 2)));
}

#[test]
fn anchor_start() {
    assert!(matched("^abc", "abcdef"));
    assert!(!matched("^abc", "xabc"));
}

#[test]
fn anchor_end() {
    assert!(matched("abc$", "xabc"));
    assert!(!matched("abc$", "abcx"));
}

#[test]
fn anchor_end_is_end_of_text() {
    assert!(!matched("abc$", "abc\n"));
}

#[test]
fn anchor_both() {
    assert!(matched("^abc$", "abc"));
    assert!(!matched("^abc$", "xabc"));
    assert_eq!(span("^abc$", "xxabc"), None);
}

#[test]
fn anchor_escape_forms() {
    assert!(matched(r"\Aabc\z", "abc"));
    assert!(!matched(r"\Aabc\z", "xabc"));
}

// ---------------------------------------------------------------------------
// Character classes
// ---------------------------------------------------------------------------

#[test]
fn class_range() {
    assert_eq!(span("[a-c]+", "xxbcayy"), Some((2, 5)));
}

#[test]
fn class_negated() {
    assert_eq!(span("[^0-9]+", "12ab34"), Some((2, 4)));
}

#[test]
fn class_first_bracket_is_literal() {
    assert!(matched("[]]", "]"));
    assert!(matched("[^]]", "a"));
    assert!(!matched("[^]]", "]"));
}

#[test]
fn class_dash_edge_is_literal() {
    assert!(matched("[a-]", "a"));
    assert!(matched("[a-]", "-"));
    assert!(!matched("[a-]", "b"));
}

#[test]
fn class_escape_members() {
    assert_eq!(span(r"[\d]+", "ab123"), Some((2, 5)));
    assert_eq!(span(r"[\n\t]+", "x \t"), Some((2, 3)));
}

#[test]
fn class_unicode_range() {
    assert_eq!(span("[α-ω]+", "xβγz"), Some((1, 5)));
}

#[test]
fn posix_alpha() {
    assert_eq!(span("[[:alpha:]]+", "12abc34"), Some((2, 5)));
}

#[test]
fn posix_digit() {
    assert_eq!(span("[[:digit:]]+", "ab123"), Some((2, 5)));
}

#[test]
fn posix_unicode_alpha() {
    assert!(matched("[[:alpha:]]+", "héllo"));
}

#[test]
fn posix_space_word_punct() {
    assert!(matched("[[:space:]]+", "\t\n "));
    assert!(matched("[[:word:]]+", "a_1"));
    assert!(matched("[[:punct:]]+", "!?.,"));
    assert!(matched("[[:xdigit:]]+", "deadBEEF"));
}

#[test]
fn posix_negated_class() {
    assert_eq!(span("[[:^digit:]]+", "12ab"), Some((2, 4)));
}

#[test]
fn posix_unknown_class_errors() {
    assert!(Regex::new("[[:bogus:]]").is_err());
}

// ---------------------------------------------------------------------------
// Escapes
// ---------------------------------------------------------------------------

#[test]
fn escape_digit() {
    assert_eq!(span(r"\d+", "ab123"), Some((2, 5)));
}

#[test]
fn escape_word_is_unicode() {
    assert_eq!(span(r"\w+", "héllo"), Some((0, 6)));
}

#[test]
fn escape_space() {
    assert!(matched(r"\s+", " \t\n"));
}

#[test]
fn escape_complements() {
    assert_eq!(span(r"\D+", "12ab34"), Some((2, 4)));
    assert_eq!(span(r"\W+", "ab! ?"), Some((2, 5)));
    assert_eq!(span(r"\S+", "  abc"), Some((2, 5)));
}

#[test]
fn escape_literal_metacharacters() {
    assert!(matched(r"a\.b", "a.b"));
    assert!(!matched(r"a\.b", "axb"));
    assert!(matched(r"a\\b", r"a\b"));
}

#[test]
fn escape_control_characters() {
    assert!(matched(r"a\nb", "a\nb"));
    assert!(matched(r"a\tb", "a\tb"));
}

#[test]
fn trailing_backslash_errors() {
    assert!(matches!(Regex::new(r"abc\"), Err(RegexError::Parse(_))));
}

// ---------------------------------------------------------------------------
// Alternation and groups
// ---------------------------------------------------------------------------

#[test]
fn alternation() {
    assert_eq!(span("cat|dog", "hotdog"), Some((3, 6)));
    assert!(matched("ab|cd", "cd"));
    assert_eq!(span("cat|dog", "cow"), None);
}

#[test]
fn empty_alternative() {
    assert_eq!(span("a|", "zzz"), Some((0, 0)));
}

#[test]
fn group_capture() {
    let regex = re("(a)(b)");
    let caps = regex.captures("ab").expect("match");
    assert_eq!(caps.get(0), Some("ab"));
    assert_eq!(caps.get(1), Some("a"));
    assert_eq!(caps.get(2), Some("b"));
    assert_eq!(caps.get(3), None);
}

#[test]
fn noncapturing_group() {
    let regex = re("(?:ab)+");
    assert_eq!(regex.captures_len(), 1);
    assert_eq!(span("(?:ab)+", "xababy"), Some((1, 5)));
}

#[test]
fn named_capture() {
    let regex = re(r"(?<year>\d{4})-(?P<month>\d{2})");
    let caps = regex.captures("on 2026-12!").expect("match");
    assert_eq!(caps.name("year"), Some("2026"));
    assert_eq!(caps.name("month"), Some("12"));
    assert_eq!(regex.group_index("month"), Some(2));
    assert_eq!(regex.group_index("nope"), None);
}

#[test]
fn duplicate_group_name_errors() {
    assert!(Regex::new(r"(?<x>a)(?<x>b)").is_err());
}

#[test]
fn captures_missing_group_is_none() {
    let regex = re("(a)|(b)");
    let caps = regex.captures("b").expect("match");
    assert_eq!(caps.get(1), None);
    assert_eq!(caps.get(2), Some("b"));
}

#[test]
fn captures_iter() {
    let regex = re("(a)(b)?");
    let caps = regex.captures("a").expect("match");
    let all: Vec<_> = caps.iter().collect();
    assert_eq!(all, vec![Some("a"), Some("a"), None]);
}

#[test]
fn comment_group() {
    assert!(matched("a(?# a comment)b", "ab"));
}

// ---------------------------------------------------------------------------
// Quantifiers
// ---------------------------------------------------------------------------

#[test]
fn quantifier_star() {
    assert_eq!(span("ab*", "abbbc"), Some((0, 4)));
    assert_eq!(span("ab*", "ac"), Some((0, 1)));
}

#[test]
fn quantifier_plus() {
    assert_eq!(span("ab+", "abbb"), Some((0, 4)));
    assert_eq!(span("ab+", "ac"), None);
}

#[test]
fn quantifier_question() {
    assert!(matched("ab?c", "ac"));
    assert!(matched("ab?c", "abc"));
    assert!(!matched("ab?c", "abbc"));
}

#[test]
fn quantifier_exact_bound() {
    assert_eq!(span("a{3}", "aaaa"), Some((0, 3)));
    assert_eq!(span("a{3}", "aa"), None);
}

#[test]
fn quantifier_open_bound() {
    assert_eq!(span("a{2,}", "aaaa"), Some((0, 4)));
    assert_eq!(span("a{2,}", "a"), None);
}

#[test]
fn quantifier_range_bound() {
    assert_eq!(span("a{2,3}", "aaaaa"), Some((0, 3)));
}

#[test]
fn quantifier_zero_is_empty() {
    assert_eq!(span("a{0}", "aaa"), Some((0, 0)));
}

#[test]
fn invalid_repetition_range_errors() {
    assert!(matches!(Regex::new("a{3,2}"), Err(RegexError::Parse(_))));
}

#[test]
fn lazy_plus() {
    assert_eq!(span("a+?", "aaa"), Some((0, 1)));
}

#[test]
fn lazy_star() {
    assert_eq!(span("a*?b", "aaab"), Some((0, 4)));
}

#[test]
fn lazy_question() {
    assert_eq!(span("ab??", "ab"), Some((0, 1)));
}

#[test]
fn lazy_range_bound() {
    assert_eq!(span("a{2,3}?", "aaaa"), Some((0, 2)));
}

#[test]
fn greedy_prefers_leftmost_alternative() {
    assert_eq!(span("(a|ab)", "ab"), Some((0, 1)));
}

// ---------------------------------------------------------------------------
// Backreferences and boundaries
// ---------------------------------------------------------------------------

#[test]
fn backreference_basic() {
    let regex = re(r"(\w+)-\1");
    let caps = regex.captures("abc-abc").expect("match");
    assert_eq!(caps.get(0), Some("abc-abc"));
    assert_eq!(caps.get(1), Some("abc"));
}

#[test]
fn backreference_no_match() {
    assert!(!matched(r"(\w+)-\1", "abc-abd"));
}

#[test]
fn backreference_repeated() {
    assert_eq!(span(r"(ab)\1+", "ababab"), Some((0, 6)));
}

#[test]
fn backreference_optional_group() {
    assert_eq!(span(r"(a)?\1", "aa"), Some((0, 2)));
    assert_eq!(span(r"(a)?\1", "a"), None);
}

#[test]
fn word_boundary() {
    assert_eq!(span(r"\bcat\b", "a cat!"), Some((2, 5)));
    assert_eq!(span(r"\bcat\b", "scatter"), None);
}

#[test]
fn non_word_boundary() {
    assert_eq!(span(r"\Bcat", "scat"), Some((1, 4)));
    assert_eq!(span(r"\Bcat", " cat"), None);
}

// ---------------------------------------------------------------------------
// Case insensitivity and Unicode
// ---------------------------------------------------------------------------

#[test]
fn case_insensitive_flag() {
    let regex = Regex::new_with_flags("abc", true).expect("compile");
    assert!(regex.is_match("ABC"));
    assert!(regex.is_match("AbC"));
    assert!(!Regex::new("abc").expect("compile").is_match("ABC"));
}

#[test]
fn case_insensitive_class() {
    let regex = Regex::new_with_flags("[a-z]+", true).expect("compile");
    assert_eq!(
        regex.find("ABc"),
        Some(rusty_regex::Match { start: 0, end: 3 })
    );
}

#[test]
fn inline_case_flag() {
    assert!(matched("(?i)abc", "ABC"));
    assert!(matched("(?i:ab)c", "ABc"));
    assert!(!matched("(?i:ab)c", "ABC"));
    assert!(matched("(?i)a(?-i:b)", "Ab"));
    assert!(!matched("(?i)a(?-i:b)", "AB"));
}

#[test]
fn unicode_case_insensitive() {
    let regex = Regex::new_with_flags("ä", true).expect("compile");
    assert!(regex.is_match("Ä"));
}

#[test]
fn unicode_text_iteration() {
    let haystack = "héllo wörld";
    let regex = re(r"\w+");
    let words: Vec<&str> = regex
        .find_iter(haystack)
        .map(|m| m.as_str(haystack))
        .collect();
    assert_eq!(words, vec!["héllo", "wörld"]);
}

// ---------------------------------------------------------------------------
// Empty patterns, iteration
// ---------------------------------------------------------------------------

#[test]
fn empty_pattern() {
    assert_eq!(span("", "abc"), Some((0, 0)));
}

#[test]
fn empty_input() {
    assert!(matched("a*", ""));
    assert_eq!(span("a*", ""), Some((0, 0)));
}

#[test]
fn no_match_on_empty_input() {
    assert_eq!(span("a+", ""), None);
}

#[test]
fn find_iter_collects() {
    let regex = re(r"\d+");
    let found: Vec<&str> = regex
        .find_iter("a1b22c333")
        .map(|m| m.as_str("a1b22c333"))
        .collect();
    assert_eq!(found, vec!["1", "22", "333"]);
}

#[test]
fn find_iter_empty_matches() {
    let regex = re("a*");
    let count = regex.find_iter("ba").count();
    assert_eq!(count, 3);
}

#[test]
fn find_match_as_str() {
    let haystack = "hello world";
    let m = re("world").find(haystack).expect("match");
    assert_eq!(m.as_str(haystack), "world");
    assert_eq!(m.start, 6);
    assert_eq!(m.end, 11);
}

// ---------------------------------------------------------------------------
// LIKE
// ---------------------------------------------------------------------------

#[test]
fn like_percent() {
    assert!(like_match("foo%", "foobar"));
    assert!(like_match("%bar", "foobar"));
    assert!(like_match("%o%b%", "foobar"));
    assert!(like_match("%", ""));
}

#[test]
fn like_underscore() {
    assert!(like_match("a_c", "abc"));
    assert!(!like_match("a_c", "abbc"));
    assert!(!like_match("a_c", "ac"));
}

#[test]
fn like_escape() {
    assert!(like_match(r"100\%", "100%"));
    assert!(!like_match(r"100\%", "100x"));
    assert!(like_match(r"a\\b", r"a\b"));
}

#[test]
fn like_trailing_escape_is_invalid() {
    assert!(like_to_regex("abc\\").is_err());
    assert!(!like_match("abc\\", "abc\\"));
}

#[test]
fn like_case_sensitive() {
    assert!(!like_match("A%", "abc"));
}

#[test]
fn like_without_escape() {
    assert!(like_match_with_escape("50%", "50% off", None));
    assert!(like_match_with_escape(r"a\%", r"a\xyz", None));
}

#[test]
fn like_regex_is_anchored() {
    let source = like_to_regex("%bc%").expect("valid");
    let regex = Regex::new(&source).expect("compiles");
    assert!(regex.is_match("abcd"));
    assert!(!regex.is_match("ab"));
}

// ---------------------------------------------------------------------------
// SIMILAR TO
// ---------------------------------------------------------------------------

#[test]
fn similar_to_is_anchored() {
    assert!(similar_match("abc", "abc"));
    assert!(!similar_match("abc", "xabc"));
}

#[test]
fn similar_to_alternation() {
    assert!(similar_match("(ab|cd)+", "abcd"));
    assert!(!similar_match("(ab|cd)+", "abce"));
}

#[test]
fn similar_to_percent_and_underscore() {
    assert!(similar_match("%abc%", "xxabcxx"));
    assert!(similar_match("a_c", "abc"));
    assert!(!similar_match("a_c", "abbc"));
}

#[test]
fn similar_to_quantifiers() {
    assert!(similar_match("ab*c", "ac"));
    assert!(similar_match("ab*c", "abbbc"));
    assert!(similar_match("ab+c", "abc"));
    assert!(!similar_match("ab+c", "ac"));
}

#[test]
fn similar_to_escape() {
    assert!(similar_match(r"a\%b", "a%b"));
    assert!(!similar_match(r"a\%b", "axb"));
}

#[test]
fn similar_to_class() {
    assert!(similar_match("[a-c]+", "abc"));
    assert!(!similar_match("[a-c]+", "abd"));
}

#[test]
fn similar_to_regex_helper() {
    let source = similar_to_regex("a|b").expect("valid");
    let regex = Regex::new(&source).expect("compiles");
    assert!(regex.is_match("b"));
    assert!(!regex.is_match("c"));
}

// ---------------------------------------------------------------------------
// Pathological patterns stay linear
// ---------------------------------------------------------------------------

#[test]
fn pathological_nested_plus() {
    let regex = re("(a+)+$");
    let long = "a".repeat(100_000);
    assert!(regex.is_match(&long));
    assert!(!regex.is_match(&format!("{long}b")));
}

#[test]
fn pathological_nested_alternation() {
    let regex = re("(a|aa)+$");
    let long = "a".repeat(100_000);
    assert!(regex.is_match(&long));
    assert!(!regex.is_match(&format!("{long}b")));
}

#[test]
fn pathological_star_with_empty_body() {
    let regex = re("^(a*)*$");
    let long = "a".repeat(50_000);
    assert!(regex.is_match(&long));
    assert!(!regex.is_match(&format!("{long}b")));
}

// ---------------------------------------------------------------------------
// Errors and limits
// ---------------------------------------------------------------------------

#[test]
fn error_unclosed_group() {
    match Regex::new("(abc") {
        Err(RegexError::Parse(message)) => {
            assert!(message.contains("character"), "message: {message}");
        }
        other => panic!("expected parse error, got {other:?}"),
    }
}

#[test]
fn error_unclosed_class() {
    assert!(matches!(Regex::new("[abc"), Err(RegexError::Parse(_))));
}

#[test]
fn error_nothing_to_repeat() {
    assert!(matches!(Regex::new("*a"), Err(RegexError::Parse(_))));
}

#[test]
fn error_multiple_repeat() {
    assert!(matches!(Regex::new("a**"), Err(RegexError::Parse(_))));
}

#[test]
fn error_unmatched_close() {
    assert!(matches!(Regex::new("abc)"), Err(RegexError::Parse(_))));
}

#[test]
fn error_invalid_backreference() {
    assert_eq!(err(r"(a)\2"), RegexError::InvalidBackreference(2));
}

#[test]
fn error_repeat_too_large() {
    assert_eq!(err("a{100000}"), RegexError::TooLarge);
}

#[test]
fn error_program_too_large() {
    assert_eq!(err("(abcdefghij){10000}"), RegexError::TooLarge);
}

#[test]
fn error_nesting_too_deep() {
    let pattern = format!("{}a{}", "(".repeat(500), ")".repeat(500));
    assert_eq!(err(&pattern), RegexError::TooLarge);
}

#[test]
fn error_display_mentions_problem() {
    let message = RegexError::Parse("bad thing at character 1".to_string()).to_string();
    assert!(message.contains("invalid regular expression"));
    assert!(message.contains("bad thing"));
    assert_eq!(
        RegexError::TooLarge.to_string(),
        "regular expression is too large"
    );
    assert!(
        RegexError::InvalidBackreference(4)
            .to_string()
            .contains('4')
    );
}

#[test]
fn lookbehind_constraints() {
    assert!(matched("(?<=ab)c", "abc"));
    assert!(!matched("(?<=ab)c", "xbc"));
    assert!(matched("(?<!ab)c", "xbc"));
    assert!(!matched("(?<!ab)c", "abc"));

    // Variable-length lookbehind, like PostgreSQL.
    assert!(matched("(?<=ab+)cd", "abbbcd"));
    assert!(matched("(?<=ab+)cd", "xabbbcd"));
    assert!(!matched("(?<=ab+)cd", "acd"));
    assert!(matched("(?<!ab+)cd", "acd"));
    assert!(!matched("(?<!ab+)cd", "abbbcd"));

    // Anchors and word boundaries keep their meaning relative to the whole
    // subject string inside the constraint.
    assert!(matched("(?<=^abc)def", "abcdef"));
    assert!(!matched("(?<=^abc)def", "xabcdef"));
    assert!(matched(r"(?<=\bfoo)bar", "foobar"));
    assert!(!matched(r"(?<=\bfoo)bar", "xfoobar"));

    assert_eq!(span("(?<=ab)c", "zabc"), Some((3, 4)));

    // Groups inside a lookbehind are not capture groups, as in PostgreSQL.
    let regex = re("(?<=(a))(b)c");
    let caps = regex.captures("abc").expect("should match");
    assert_eq!(caps.len(), 2);
    assert_eq!(caps.get(1), Some("b"));
    let only = re("(?<=(a))bc");
    assert_eq!(only.captures("abc").expect("should match").len(), 1);
}

// ---------------------------------------------------------------------------
// Random patterns never panic
// ---------------------------------------------------------------------------

fn next_random(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    *state
}

#[test]
fn no_panic_on_random_patterns() {
    let alphabet: Vec<char> = "abcABC012.*+?()[]{}|\\^$-,:<=!dwsDWSbnrt_%é "
        .chars()
        .collect();
    let haystacks = ["", "abc", "a1_b", "héllo\n", "aaaa", "[]{}()"];
    let mut state = 0x1234_5678_9abc_def0u64;
    for _ in 0..2_000 {
        let len = (next_random(&mut state) % 25) as usize;
        let pattern: String = (0..len)
            .map(|_| alphabet[(next_random(&mut state) as usize) % alphabet.len()])
            .collect();
        if let Ok(regex) = Regex::new(&pattern) {
            for haystack in haystacks {
                let _ = regex.is_match(haystack);
                let _ = regex.find(haystack);
                let _ = regex.captures(haystack);
            }
        }
        let _ = like_match(&pattern, "abc");
        let _ = similar_match(&pattern, "abc");
    }
}

#[test]
fn no_panic_on_long_random_input() {
    let regex = re(r"(\w+)\s+\1");
    let mut state = 42u64;
    let haystack: String = (0..10_000)
        .map(|_| {
            let index = (next_random(&mut state) % 26) as u8;
            char::from(b'a' + index)
        })
        .collect();
    let _ = regex.find(&haystack);
    let _ = regex.find_iter(&haystack).count();
}
