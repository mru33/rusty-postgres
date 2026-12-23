//! Tests for replacement, splitting, capture/match iterators, `RegexSet`
//! and `escape`.

use rusty_regex::{Regex, RegexSet, escape};

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|err| panic!("pattern {pattern:?} should compile: {err}"))
}

// ---------------------------------------------------------------------------
// replace / replace_all
// ---------------------------------------------------------------------------

#[test]
fn replace_numbered_groups() {
    let regex = re(r"(\w+)\s+(\w+)");
    assert_eq!(regex.replace("hello world", "$2 $1"), "world hello");
    assert_eq!(regex.replace("hello world!", "$2 $1"), "world hello!");
}

#[test]
fn replace_all_numbered_groups() {
    let regex = re(r"\d+");
    assert_eq!(regex.replace_all("a1b22c", "<$0>"), "a<1>b<22>c");
}

#[test]
fn replace_named_groups() {
    let regex = re(r"(?<first>\w+) (?<second>\w+)");
    assert_eq!(
        regex.replace("John Doe", "${second}, ${first}"),
        "Doe, John"
    );
}

#[test]
fn replace_backslash_references() {
    let regex = re(r"(\w+)@(\w+)");
    assert_eq!(regex.replace("user@host", r"\2:\1"), "host:user");
}

#[test]
fn replace_escape_sequences() {
    let regex = re("a");
    assert_eq!(regex.replace("a", r"$$x\\y"), r"$x\y");
    assert_eq!(regex.replace("a", "$$"), "$");
    // A dollar that does not start a reference stays literal.
    assert_eq!(regex.replace("a", "$x"), "$x");
}

#[test]
fn replace_unknown_group_is_empty() {
    assert_eq!(re("(a)").replace("a", "$9-${nope}-\\9"), "--");
}

#[test]
fn replace_with_closure() {
    let regex = re(r"\d+");
    assert_eq!(
        regex.replace_all_with("a1b22", |caps| format!("[{}]", caps.get(0).unwrap())),
        "a[1]b[22]"
    );
    assert_eq!(
        regex.replace_with("a1b22", |caps| format!("[{}]", caps.get(0).unwrap())),
        "a[1]b22"
    );
}

#[test]
fn replace_single_vs_all() {
    let regex = re("a");
    assert_eq!(regex.replace("banana", "-"), "b-nana");
    assert_eq!(regex.replace_all("banana", "-"), "b-n-n-");
}

#[test]
fn replace_multibyte() {
    assert_eq!(re("é").replace("café", "e"), "cafe");
    assert_eq!(re(r"\p{Greek}+").replace_all("aαβbγ", "?"), "a?b?");
}

#[test]
fn replace_all_empty_matches() {
    // Matches of a* on "abc": "a" (0..1), empty (1..1), empty (2..2),
    // empty (3..3). Empty matches advance by one character.
    assert_eq!(re("a*").replace_all("abc", "-"), "--b-c-");
}

// ---------------------------------------------------------------------------
// split / splitn
// ---------------------------------------------------------------------------

#[test]
fn split_basic() {
    let fields: Vec<&str> = re(r"\s+").split("a b  c").collect();
    assert_eq!(fields, vec!["a", "b", "c"]);
}

#[test]
fn split_keeps_leading_and_trailing_empty_fields() {
    let fields: Vec<&str> = re(",").split(",a,b,").collect();
    assert_eq!(fields, vec!["", "a", "b", ""]);
}

#[test]
fn split_empty_pattern() {
    let fields: Vec<&str> = re("").split("abc").collect();
    assert_eq!(fields, vec!["", "a", "b", "c", ""]);
}

#[test]
fn splitn_limits_fields() {
    let two: Vec<&str> = re(",").splitn("a,b,c", 2).collect();
    assert_eq!(two, vec!["a", "b,c"]);
    let one: Vec<&str> = re(",").splitn("a,b,c", 1).collect();
    assert_eq!(one, vec!["a,b,c"]);
    let none: Vec<&str> = re(",").splitn("a,b,c", 0).collect();
    assert!(none.is_empty());
}

#[test]
fn split_empty_matches_advance() {
    // Empty matches at every position, advancing one character at a time.
    let fields: Vec<&str> = re("a*").split("ba").collect();
    assert_eq!(fields, vec!["", "b", "", ""]);
}

// ---------------------------------------------------------------------------
// captures_iter / matches_iter
// ---------------------------------------------------------------------------

#[test]
fn captures_iter_multiple() {
    let regex = re(r"(\w)(\d)");
    let pairs: Vec<(Option<&str>, Option<&str>)> = regex
        .captures_iter("a1 b2")
        .map(|caps| (caps.get(1), caps.get(2)))
        .collect();
    assert_eq!(pairs, vec![(Some("a"), Some("1")), (Some("b"), Some("2"))]);
}

#[test]
fn captures_iter_empty_matches() {
    let regex = re("a*");
    let whole: Vec<&str> = regex
        .captures_iter("ba")
        .map(|caps| caps.get(0).unwrap())
        .collect();
    assert_eq!(whole, vec!["", "a", ""]);
}

#[test]
fn matches_iter_over_multibyte() {
    let haystack = "héllo wörld";
    let regex = re(r"\w+");
    let found: Vec<(&str, usize, usize)> = regex
        .matches_iter(haystack)
        .map(|m| (m.as_str(haystack), m.start, m.end))
        .collect();
    assert_eq!(found, vec![("héllo", 0, 6), ("wörld", 7, 13)]);
}

#[test]
fn matches_iter_empty_multibyte() {
    // Empty matches advance by one character, not one byte.
    let spans: Vec<(usize, usize)> = re("").matches_iter("é").map(|m| (m.start, m.end)).collect();
    assert_eq!(spans, vec![(0, 0), (2, 2)]);
}

// ---------------------------------------------------------------------------
// RegexSet
// ---------------------------------------------------------------------------

#[test]
fn regex_set_membership() {
    let set = RegexSet::new(["foo", "bar", "baz"]).expect("compile");
    assert_eq!(set.len(), 3);
    assert!(set.is_match("xxbar"));
    assert!(!set.is_match("qux"));
    assert_eq!(set.matches("foo baz"), vec![0, 2]);
    assert_eq!(set.matches("qux"), Vec::<usize>::new());
}

#[test]
fn regex_set_multiple_and_fallback_patterns() {
    // The backreference and lookahead patterns use the per-pattern fallback.
    let set = RegexSet::new([r"\d+", r"(a)\1", r"foo(?=bar)"]).expect("compile");
    assert_eq!(set.matches("aa foobar 12"), vec![0, 1, 2]);
    assert_eq!(set.matches("aa 12"), vec![0, 1]);
}

#[test]
fn regex_set_empty() {
    let set = RegexSet::new(Vec::<&str>::new()).expect("compile");
    assert_eq!(set.len(), 0);
    assert!(set.is_empty());
    assert!(!set.is_match("anything"));
    assert!(set.matches("anything").is_empty());
}

#[test]
fn regex_set_empty_pattern() {
    let set = RegexSet::new(["", "x"]).expect("compile");
    assert_eq!(set.matches("y"), vec![0]);
    assert_eq!(set.matches("x"), vec![0, 1]);
}

#[test]
fn regex_set_unicode_and_anchors() {
    let set = RegexSet::new([r"\p{Greek}+", r"\d+", "^a"]).expect("compile");
    assert_eq!(set.matches("αβ12"), vec![0, 1]);
    assert_eq!(set.matches("abc 3"), vec![1, 2]);
    assert_eq!(set.matches("abc"), vec![2]);
    assert_eq!(set.matches("xbc"), Vec::<usize>::new());
}

// ---------------------------------------------------------------------------
// escape / as_str
// ---------------------------------------------------------------------------

#[test]
fn escape_roundtrip() {
    let literals = [
        "a.b*c",
        "[x]{2}",
        r"a\b",
        "$5 ^ 10",
        "héllo (world)",
        "a-b&c~d#e",
        "x|y?z+",
    ];
    for literal in literals {
        let anchored = format!("^(?:{})$", escape(literal));
        let regex = Regex::new(&anchored)
            .unwrap_or_else(|err| panic!("escaped pattern {anchored:?} should compile: {err}"));
        assert!(regex.is_match(literal), "escape of {literal:?}");
        assert!(
            !regex.is_match(&format!("{literal}x")),
            "escape of {literal:?}"
        );
    }
}

#[test]
fn as_str_returns_source() {
    assert_eq!(re(r"a+\d").as_str(), r"a+\d");
    let regex = Regex::new_with_flags("hello", true).expect("compile");
    assert_eq!(regex.as_str(), "hello");
}
