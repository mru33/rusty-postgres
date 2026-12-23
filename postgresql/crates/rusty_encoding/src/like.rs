//! SQL `LIKE` and `ILIKE` pattern matching.
//!
//! The pattern is tokenised once and then matched against the text with a
//! dynamic program that keeps one row of state per pattern token. Matching is
//! `O(text length * pattern length)` in time and `O(pattern length)` in memory,
//! with no backtracking, so adversarial patterns cannot cause exponential
//! behaviour.
//!
//! `%` matches any sequence of characters (including none), `_` matches exactly
//! one character, and the escape character makes the next pattern character a
//! literal. A trailing escape character is matched literally.

use crate::collation::Collation;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Token {
    AnySequence,
    AnyChar,
    Literal(char),
}

fn tokenize(pattern: &str, escape: char) -> Vec<Token> {
    let mut tokens = Vec::with_capacity(pattern.chars().count());
    let mut chars = pattern.chars();
    while let Some(character) = chars.next() {
        match character {
            '%' => {
                if tokens.last() != Some(&Token::AnySequence) {
                    tokens.push(Token::AnySequence);
                }
            }
            '_' => tokens.push(Token::AnyChar),
            character if character == escape => match chars.next() {
                Some(escaped) => tokens.push(Token::Literal(escaped)),
                None => tokens.push(Token::Literal(escape)),
            },
            character => tokens.push(Token::Literal(character)),
        }
    }
    tokens
}

/// Folds a single character to lower case, keeping one character per input.
///
/// Unicode's simple lower-case mapping is one-to-one; where the full mapping
/// would expand to several characters only the first is used, so `_` keeps
/// matching exactly one character in `ILIKE`.
fn simple_lower(character: char) -> char {
    character.to_lowercase().next().unwrap_or(character)
}

fn chars_equal(left: char, right: char, collation: &dyn Collation, case_insensitive: bool) -> bool {
    let (left, right) = if case_insensitive {
        (simple_lower(left), simple_lower(right))
    } else {
        (left, right)
    };
    if left == right {
        return true;
    }
    let mut left_buffer = [0_u8; 4];
    let mut right_buffer = [0_u8; 4];
    let left = left.encode_utf8(&mut left_buffer);
    let right = right.encode_utf8(&mut right_buffer);
    collation.eq(left, right)
}

/// Matches `text` against a `LIKE` pattern using `\` as the escape character.
///
/// Equality of literal characters is decided by `collation`, and
/// `case_insensitive` selects `ILIKE` behaviour.
pub fn like(text: &str, pattern: &str, collation: &dyn Collation, case_insensitive: bool) -> bool {
    like_escape(text, pattern, '\\', collation, case_insensitive)
}

/// Matches `text` against a `LIKE` pattern with an explicit escape character.
///
/// Passing `escape` equal to `%` or `_` is allowed; the escape is consumed
/// before wildcard interpretation, so the following character is always
/// literal.
pub fn like_escape(
    text: &str,
    pattern: &str,
    escape: char,
    collation: &dyn Collation,
    case_insensitive: bool,
) -> bool {
    let tokens = tokenize(pattern, escape);
    let characters: Vec<char> = text.chars().collect();

    if let Some(result) = fast_path(&characters, &tokens, collation, case_insensitive) {
        return result;
    }

    match_tokens(&characters, &tokens, collation, case_insensitive)
}

/// Checks the literal prefix and suffix required by a pattern.
///
/// Returns `Some` when the answer is already known (the pattern has no
/// wildcards, or a required literal prefix or suffix is missing) and `None`
/// when the dynamic program still has to decide. This never accepts a string
/// the full matcher would reject.
fn fast_path(
    characters: &[char],
    tokens: &[Token],
    collation: &dyn Collation,
    case_insensitive: bool,
) -> Option<bool> {
    let prefix_len = tokens
        .iter()
        .take_while(|token| matches!(token, Token::Literal(_)))
        .count();
    let suffix_len = tokens
        .iter()
        .rev()
        .take_while(|token| matches!(token, Token::Literal(_)))
        .count();

    if prefix_len == tokens.len() {
        if characters.len() != tokens.len() {
            return Some(false);
        }
        return Some(literal_slice_matches(
            characters,
            tokens,
            collation,
            case_insensitive,
        ));
    }

    if prefix_len > characters.len() {
        return Some(false);
    }
    if prefix_len > 0
        && !literal_slice_matches(
            &characters[..prefix_len],
            &tokens[..prefix_len],
            collation,
            case_insensitive,
        )
    {
        return Some(false);
    }

    if suffix_len > characters.len() {
        return Some(false);
    }
    if suffix_len > 0
        && !literal_slice_matches(
            &characters[characters.len() - suffix_len..],
            &tokens[tokens.len() - suffix_len..],
            collation,
            case_insensitive,
        )
    {
        return Some(false);
    }

    None
}

fn literal_slice_matches(
    characters: &[char],
    tokens: &[Token],
    collation: &dyn Collation,
    case_insensitive: bool,
) -> bool {
    characters
        .iter()
        .zip(tokens)
        .all(|(&character, token)| match token {
            Token::Literal(literal) => {
                chars_equal(*literal, character, collation, case_insensitive)
            }
            Token::AnyChar | Token::AnySequence => false,
        })
}

fn match_tokens(
    characters: &[char],
    tokens: &[Token],
    collation: &dyn Collation,
    case_insensitive: bool,
) -> bool {
    // previous[j] is true when the first j tokens match the text prefix
    // processed so far.
    let mut previous = vec![false; tokens.len() + 1];
    previous[0] = true;
    for (index, token) in tokens.iter().enumerate() {
        previous[index + 1] = previous[index] && *token == Token::AnySequence;
    }

    for &character in characters {
        let mut current = vec![false; tokens.len() + 1];
        for (index, token) in tokens.iter().enumerate() {
            let position = index + 1;
            current[position] = match *token {
                Token::AnySequence => previous[position] || current[position - 1],
                Token::AnyChar => previous[position - 1],
                Token::Literal(literal) => {
                    previous[position - 1]
                        && chars_equal(literal, character, collation, case_insensitive)
                }
            };
        }
        if !current.iter().any(|&matched| matched) {
            return false;
        }
        previous = current;
    }

    previous[tokens.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collation::{C, CaseInsensitive, DefaultCollation};

    fn like_c(text: &str, pattern: &str) -> bool {
        like(text, pattern, &C, false)
    }

    fn ilike_c(text: &str, pattern: &str) -> bool {
        like(text, pattern, &C, true)
    }

    #[test]
    fn percent_matches_any_sequence() {
        assert!(like_c("foobar", "foo%"));
        assert!(like_c("foobar", "%bar"));
        assert!(like_c("foobar", "%oob%"));
        assert!(like_c("foobar", "%"));
        assert!(like_c("", "%"));
        assert!(like_c("foobar", "foobar%"));
        assert!(!like_c("foobar", "foo%bar%x"));
        assert!(!like_c("", "a%"));
    }

    #[test]
    fn underscore_matches_exactly_one_character() {
        assert!(like_c("abc", "a_c"));
        assert!(like_c("abc", "___"));
        assert!(!like_c("abc", "__"));
        assert!(!like_c("abc", "____"));
        assert!(!like_c("", "_"));
        assert!(like_c("中", "_"));
        assert!(like_c("😀x", "_x"));
    }

    #[test]
    fn escapes_make_wildcards_literal() {
        assert!(like_c("100%", "100\\%"));
        assert!(!like_c("1000", "100\\%"));
        assert!(like_c("a_b", "a\\_b"));
        assert!(!like_c("axb", "a\\_b"));
        assert!(like_c("a\\b", "a\\\\b"));
    }

    #[test]
    fn custom_escape_character() {
        assert!(like_escape("50%", "50#%", '#', &C, false));
        assert!(like_escape("a_b", "a#_b", '#', &C, false));
        assert!(!like_escape("a#b", "a#b", '#', &C, false));
    }

    #[test]
    fn trailing_escape_is_literal() {
        assert!(like_c("abc\\", "abc\\"));
        assert!(!like_c("abc", "abc\\"));
    }

    #[test]
    fn multibyte_text_matches_by_character() {
        assert!(like_c("café", "caf_"));
        assert!(like_c("中文", "__"));
        assert!(like_c("中文字", "中%"));
        assert!(like_c("a😀b", "a_b"));
        assert!(!like_c("a😀b", "a__b"));
    }

    #[test]
    fn ilike_folds_case() {
        assert!(ilike_c("FoObAr", "foo%"));
        assert!(ilike_c("FoObAr", "%BAR"));
        assert!(ilike_c("Éclair", "éCLAIR"));
        assert!(!ilike_c("Éclair", "eCLAIR"));
        assert!(!like_c("FoObAr", "foo%"));
    }

    #[test]
    fn case_insensitive_collation_affects_literals() {
        assert!(like("ABC", "abc", &CaseInsensitive, false));
        assert!(!like("ABC", "abc", &C, false));
        assert!(like("ABC", "abc", &DefaultCollation, true));
    }

    #[test]
    fn empty_pattern_matches_only_empty_text() {
        assert!(like_c("", ""));
        assert!(!like_c("a", ""));
        assert!(like_c("", "%%%"));
    }

    #[test]
    fn prefix_and_suffix_fast_paths() {
        assert!(!like_c("xyz", "abc%"));
        assert!(!like_c("abcxyz", "%xyzq"));
        assert!(like_c("abcdef", "abc%def"));
        assert!(!like_c("abcde", "abc%def"));
        assert!(like_c("abcdef", "abc%"));
        assert!(like_c("abcdef", "%def"));
        assert!(like_c("abc", "abc"));
        assert!(!like_c("abc", "abcd"));
        assert!(!like_c("abcd", "abc"));
        assert!(!like_c("ab", "abc"));
    }

    #[test]
    fn fast_paths_handle_multibyte() {
        assert!(!like_c("中文字", "日本語%"));
        assert!(like_c("中文字", "中%字"));
        assert!(!like_c("中文字", "中%日"));
        assert!(!ilike_c("Éclair", "éclai%x"));
        assert!(ilike_c("Éclair", "écl%r"));
    }

    #[test]
    fn fast_paths_agree_with_dynamic_program() {
        let mut state = 0x0BAD_F00D_1234_5678_u64;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state
        };
        let alphabet = ['a', 'b', 'É', '中', '%', '_', '\\'];
        for _ in 0..2_000 {
            let text: String = (0..(next() % 9))
                .map(|_| alphabet[(next() as usize) % alphabet.len()])
                .collect();
            let pattern: String = (0..(next() % 7))
                .map(|_| alphabet[(next() as usize) % alphabet.len()])
                .collect();
            let characters: Vec<char> = text.chars().collect();
            let tokens = tokenize(&pattern, '\\');
            for case_insensitive in [false, true] {
                let expected = match_tokens(&characters, &tokens, &C, case_insensitive);
                assert_eq!(
                    like(&text, &pattern, &C, case_insensitive),
                    expected,
                    "text={text:?} pattern={pattern:?} ci={case_insensitive}"
                );
            }
        }
    }

    #[test]
    fn pathological_patterns_complete_quickly() {
        let text = "a".repeat(20_000);
        let pattern = format!("%{}%b", "a%".repeat(200));
        assert!(!like_c(&text, &pattern));

        let text = "a".repeat(5_000);
        let pattern = format!("%{}%", "a_".repeat(500));
        assert!(like_c(&text, &pattern));

        let nested = format!("{}%", "%a".repeat(1_000));
        assert!(like_c(&"a".repeat(1_000), &nested));
        assert!(!like_c(&"a".repeat(999), &nested));
    }
}
