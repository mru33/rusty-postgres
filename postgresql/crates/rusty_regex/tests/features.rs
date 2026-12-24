//! Tests for possessive quantifiers, atomic groups, lookahead, exact
//! backreference selection, and performance smoke checks.

use std::time::{Duration, Instant};

use rusty_regex::Regex;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|err| panic!("pattern {pattern:?} should compile: {err}"))
}

fn matched(pattern: &str, haystack: &str) -> bool {
    re(pattern).is_match(haystack)
}

fn span(pattern: &str, haystack: &str) -> Option<(usize, usize)> {
    re(pattern).find(haystack).map(|m| (m.start, m.end))
}

// ---------------------------------------------------------------------------
// Possessive quantifiers
// ---------------------------------------------------------------------------

#[test]
fn possessive_star_never_backtracks() {
    assert!(!matched("a*+a", "aaa"));
    assert!(matched("a*a", "aaa"));
    assert!(matched("a*+", "aaa"));
    assert_eq!(span("a*+", "baaa"), Some((0, 0)));
}

#[test]
fn possessive_plus_never_backtracks() {
    assert!(!matched("a++a", "aaa"));
    assert!(matched("a+a", "aaa"));
    assert_eq!(span("a++", "baaa"), Some((1, 4)));
}

#[test]
fn possessive_question_never_backtracks() {
    assert!(!matched("a?+a", "a"));
    assert!(matched("a?a", "a"));
    assert!(matched("a?+", "a"));
}

#[test]
fn possessive_bound_never_backtracks() {
    assert!(!matched("a{2,3}+a", "aaa"));
    assert!(matched("a{2,3}a", "aaa"));
    assert!(matched("a{2,3}+a", "aaaa"));
}

#[test]
fn possessive_keeps_captures() {
    let regex = re("(a*+)");
    let caps = regex.captures("aaa").expect("match");
    assert_eq!(caps.get(1), Some("aaa"));
}

// ---------------------------------------------------------------------------
// Atomic groups
// ---------------------------------------------------------------------------

#[test]
fn atomic_group_commits_first_alternative() {
    // The group commits to "a", so the trailing "c" cannot use "ab".
    assert!(!matched("(?>a|ab)c", "abc"));
    assert!(matched("(?>a|ab)c", "ac"));
    // With the longer alternative first the group commits to "ab".
    assert!(matched("(?>ab|a)c", "abc"));
}

#[test]
fn atomic_group_optional() {
    assert!(!matched("(?>a?)a", "a"));
    assert!(matched("(a?)a", "a"));
}

#[test]
fn atomic_group_captures() {
    let regex = re("(?>(a+))b");
    let caps = regex.captures("aaab").expect("match");
    assert_eq!(caps.get(1), Some("aaa"));
}

#[test]
fn atomic_group_nested() {
    assert!(matched("(?>a(?>b|bc))c", "abc"));
    assert!(matched("(?>a(?>b|bc))c", "abcc"));
    // The inner group commits to "b", so the trailing "d" cannot use "bc".
    assert!(!matched("(?>a(?>b|bc))d", "abcd"));
    // With the longer alternative first the inner group commits to "bc".
    assert!(matched("(?>a(?>bc|b))d", "abcd"));
}

#[test]
fn atomic_group_in_loop_is_linear() {
    let regex = re("(?>a+)+$");
    let long = "a".repeat(100_000);
    assert!(regex.is_match(&long));
    assert!(!regex.is_match(&format!("{long}b")));
}

#[test]
fn possessive_and_atomic_agree() {
    for (possessive, atomic) in [
        ("a*+a", "(?>a*)a"),
        ("a++a", "(?>a+)a"),
        ("a?+a", "(?>a?)a"),
        ("a{2,3}+a", "(?>a{2,3})a"),
    ] {
        for haystack in ["", "a", "aa", "aaa", "aaaa", "baaa"] {
            assert_eq!(
                matched(possessive, haystack),
                matched(atomic, haystack),
                "{possessive} vs {atomic} on {haystack:?}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Lookahead
// ---------------------------------------------------------------------------

#[test]
fn lookahead_positive() {
    assert_eq!(span("foo(?=bar)", "xxfoobar"), Some((2, 5)));
    assert!(!matched("foo(?=bar)", "foobaz"));
    assert!(matched("foo(?=bar)", "foobar"));
}

#[test]
fn lookahead_negative() {
    assert!(matched("foo(?!bar)", "foobaz"));
    assert!(!matched("foo(?!bar)", "foobar"));
    assert!(matched("foo(?!bar)", "foo"));
}

#[test]
fn lookahead_captures() {
    let regex = re(r"(?=(\d+))\w+");
    let caps = regex.captures("123abc").expect("match");
    assert_eq!(caps.get(0), Some("123abc"));
    assert_eq!(caps.get(1), Some("123"));
}

#[test]
fn lookahead_constraints_combine() {
    let password = re(r"^(?=.*\d)(?=.*[a-z])\w+$");
    assert!(password.is_match("abc123"));
    assert!(!password.is_match("abcdef"));
    assert!(!password.is_match("123456"));
}

#[test]
fn lookahead_nested() {
    assert!(matched("(?=(?=a)a)", "a"));
    assert!(!matched("(?=(?=a)a)", "b"));
}

#[test]
fn negative_lookahead_discards_captures() {
    let regex = re(r"(?!(\d+))\w+");
    let caps = regex.captures("abc").expect("match");
    assert_eq!(caps.get(1), None);
}

#[test]
fn lookahead_is_linear() {
    // Anchoring keeps the lookahead from being re-evaluated at every
    // starting position; its body is then simulated by the Pike VM.
    let regex = re(r"^(?=(a+)+$)a*$");
    let long = "a".repeat(100_000);
    assert!(regex.is_match(&long));
    assert!(!regex.is_match(&format!("{long}b")));
}

// ---------------------------------------------------------------------------
// Backreference selection
// ---------------------------------------------------------------------------

#[test]
fn backreference_prefers_first_alternative() {
    let regex = re(r"(a|ab)\1");
    let caps = regex.captures("abab").expect("match");
    assert_eq!(caps.get(0), Some("abab"));
    assert_eq!(caps.get(1), Some("ab"));
}

#[test]
fn backreference_greedy_capture() {
    let regex = re(r"(a+)\1");
    let caps = regex.captures("aaaa").expect("match");
    assert_eq!(caps.get(0), Some("aaaa"));
    assert_eq!(caps.get(1), Some("aa"));
}

#[test]
fn backreference_alternation_exact() {
    let regex = re(r"(ab|a)\1");
    let caps = regex.captures("aa").expect("match");
    assert_eq!(caps.get(0), Some("aa"));
    assert_eq!(caps.get(1), Some("a"));
}

// ---------------------------------------------------------------------------
// Performance smoke checks
// ---------------------------------------------------------------------------

fn big_text() -> String {
    let words = ["alpha", "beta", "user@example.com", "hello", "Δέλτα", "42"];
    let mut text = String::with_capacity(1_000_050);
    let mut index = 0;
    while text.len() < 1_000_000 {
        text.push_str(words[index % words.len()]);
        text.push(' ');
        index += 1;
    }
    text
}

#[test]
fn benchmark_smoke_one_megabyte() {
    let started = Instant::now();
    let text = big_text();

    let email = re(r"\w+@\w+");
    assert!(email.is_match(&text));
    let caps = email.captures(&text).expect("email match");
    assert!(caps.get(0).is_some_and(|value| value.contains('@')));

    let alternation = re("(a|b)*c");
    let ab = format!("{}c", "ab".repeat(500_000));
    assert!(alternation.is_match(&ab));
    assert!(alternation.find(&ab).is_some());

    let hello = Regex::new_with_flags("hello", true).expect("compile");
    assert!(hello.is_match(&text));
    assert_eq!(hello.find(&text).map(|m| m.as_str(&text)), Some("hello"));

    let unicode = re(r"\p{L}+");
    assert!(unicode.is_match(&text));
    assert!(unicode.captures(&text).is_some());

    let elapsed = started.elapsed();
    eprintln!("benchmark_smoke_one_megabyte: {elapsed:?}");
    assert!(
        elapsed < Duration::from_secs(120),
        "1 MB workload took {elapsed:?}"
    );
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
fn no_panic_with_extended_syntax() {
    let tokens = [
        "a",
        "b",
        "1",
        ".",
        "*",
        "+",
        "?",
        "(",
        ")",
        "[",
        "]",
        "|",
        "^",
        "$",
        "\\",
        "\\d",
        "\\p{L}",
        "\\p{Greek}",
        "(?>",
        "(?=",
        "(?!",
        "(?:",
        "(?i)",
        "(?n)",
        "(?x)",
        "&&",
        "--",
        "~~",
        "{2}",
        "{1,3}",
        "\\1",
        "\\b",
        "\\m",
        "é",
        "\n",
        " ",
    ];
    let haystacks = ["", "abc", "aaa", "αβγ1", "a\nb", "user@example.com"];
    let mut state = 0x0bad_f00d_dead_beefu64;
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

// ---------------------------------------------------------------------------
// Collating elements and equivalence classes
// ---------------------------------------------------------------------------

#[test]
fn collating_elements_and_equivalence_classes() {
    assert!(matched("[.a.]", "a"));
    assert!(!matched("[.a.]", "b"));
    assert!(matched("[=a=]", "a"));
    assert!(!matched("[=a=]", "b"));
    assert!(matched("[a-z&&[.b.]]", "b"));
    assert!(!matched("[a-z&&[.b.]]", "c"));
    assert!(re("[.x.]").is_match("x"));
}

// ---------------------------------------------------------------------------
// Newline matching modes
// ---------------------------------------------------------------------------

#[test]
fn newline_matching_modes() {
    assert!(matched("a.b", "a\nb"));
    assert!(!matched("(?n)a.b", "a\nb"));
    assert!(!matched("(?p)a.b", "a\nb"));
    assert!(matched("(?w)a.b", "a\nb"));
    assert!(matched("(?s)a.b", "a\nb"));

    assert!(!matched("^b", "a\nb"));
    assert!(matched("(?n)^b", "a\nb"));
    assert!(matched("(?w)^b", "a\nb"));
    assert!(!matched("(?p)^b", "a\nb"));
    assert!(!matched("(?s)^b", "a\nb"));

    assert!(!matched("(?p:a.b)", "a\nb"));
    assert!(matched("(?w:^b)", "a\nb"));
}

#[test]
fn posix_word_boundary_classes() {
    assert!(matched("[[:<:]]ab", "ab cd"));
    assert!(matched("[[:<:]]cd", "ab cd"));
    assert!(!matched("[[:<:]]cd", "abcd"));
    assert!(!matched("[[:>:]]d", "ab cd"));
    assert!(!matched("[[:>:]]ab", "ab cd"));
    assert!(matched("[[:>:]]", "abc"));
    assert!(matched("[[:<:]][0-9]", "1 2"));
    assert!(!matched("[[:<:]][0-9]", "a1"));
    assert!(matched("[[:<:]]", "abc "));
}

#[test]
fn hex_unicode_and_octal_escapes() {
    assert!(matched(r"\u0041", "A"));
    assert!(matched(r"\U00000041", "A"));
    assert!(matched(r"\x41", "A"));
    assert!(matched(r"\x4", "\u{4}"));
    assert!(matched(r"\101", "A"));
    assert!(matched(r"\60", "0"));
    assert!(matched(r"[\u0041]", "A"));
    assert!(matched(r"[\x41]", "A"));
    assert!(matched(r"[\101]", "A"));
    assert!(matched(r"[\x4]", "\u{4}"));
    assert!(Regex::new(r"\u041").is_err());
    assert!(Regex::new(r"\U0000041").is_err());
    assert!(Regex::new(r"\xzz").is_err());
    assert!(Regex::new(r"[\xzz]").is_err());
    assert!(matched(r"(A)\1", "AA"));
    assert!(matched(r"(A)\101", "AA"));
    assert!(matched(r"\cA", "\u{1}"));
    assert!(matched(r"\c[", "\u{1b}"));
    assert!(matched(r"[\cA]", "\u{1}"));
}
