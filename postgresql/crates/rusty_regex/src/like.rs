//! Translation of SQL `LIKE` and `SIMILAR TO` patterns.

use crate::error::RegexError;
use crate::regex::Regex;

/// Append one character to a regex, escaping it when it is a metacharacter.
fn push_escaped(out: &mut String, c: char) {
    if matches!(
        c,
        '.' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\'
    ) {
        out.push('\\');
    }
    out.push(c);
}

/// Translate a `LIKE` pattern into an anchored regular expression.
///
/// `%` becomes `.*`, `_` becomes `.`, and the default escape character is a
/// backslash.
///
/// # Errors
///
/// Returns [`RegexError::Parse`] when the pattern ends with an escape
/// character.
pub fn like_to_regex(pattern: &str) -> Result<String, RegexError> {
    like_to_regex_with_escape(pattern, Some('\\'))
}

/// Translate a `LIKE` pattern into an anchored regular expression using a
/// custom escape character, or none.
///
/// # Errors
///
/// Returns [`RegexError::Parse`] when the pattern ends with the escape
/// character.
pub fn like_to_regex_with_escape(
    pattern: &str,
    escape: Option<char>,
) -> Result<String, RegexError> {
    let mut out = String::from("^(?:");
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if Some(c) == escape {
            match chars.next() {
                Some(literal) => push_escaped(&mut out, literal),
                None => {
                    return Err(RegexError::Parse(
                        "LIKE pattern must not end with escape character".to_string(),
                    ));
                }
            }
        } else if c == '%' {
            out.push_str(".*");
        } else if c == '_' {
            out.push('.');
        } else {
            push_escaped(&mut out, c);
        }
    }
    out.push_str(")$");
    Ok(out)
}

/// Match a haystack against a `LIKE` pattern with the default escape.
pub fn like_match(pattern: &str, haystack: &str) -> bool {
    like_match_with_escape(pattern, haystack, Some('\\'))
}

/// Match a haystack against a `LIKE` pattern with a custom escape character,
/// or none.
///
/// An invalid pattern (one ending with the escape character) matches
/// nothing.
pub fn like_match_with_escape(pattern: &str, haystack: &str, escape: Option<char>) -> bool {
    like_to_regex_with_escape(pattern, escape)
        .and_then(|source| Regex::new(&source))
        .map(|regex| regex.is_match(haystack))
        .unwrap_or(false)
}

/// Translate a `SIMILAR TO` pattern into an anchored regular expression.
///
/// `%` and `_` keep their SQL meaning, the SQL regex metacharacters are
/// passed through, and everything else is escaped. The default escape
/// character is a backslash.
///
/// # Errors
///
/// Returns [`RegexError::Parse`] when the pattern ends with an escape
/// character.
pub fn similar_to_regex(pattern: &str) -> Result<String, RegexError> {
    similar_to_regex_with_escape(pattern, Some('\\'))
}

/// Translate a `SIMILAR TO` pattern into an anchored regular expression using
/// a custom escape character, or none.
///
/// # Errors
///
/// Returns [`RegexError::Parse`] when the pattern ends with the escape
/// character.
pub fn similar_to_regex_with_escape(
    pattern: &str,
    escape: Option<char>,
) -> Result<String, RegexError> {
    let mut out = String::from("^(?:");
    let mut chars = pattern.chars();
    let mut in_class = false;
    while let Some(c) = chars.next() {
        if Some(c) == escape {
            match chars.next() {
                Some(literal) => push_escaped(&mut out, literal),
                None => {
                    return Err(RegexError::Parse(
                        "SIMILAR TO pattern must not end with escape character".to_string(),
                    ));
                }
            }
        } else if in_class {
            if c == ']' {
                in_class = false;
            }
            out.push(c);
        } else {
            match c {
                '%' => out.push_str(".*"),
                '_' => out.push('.'),
                '[' => {
                    in_class = true;
                    out.push('[');
                }
                '|' | '*' | '+' | '?' | '(' | ')' | ']' | '{' | '}' => out.push(c),
                _ => push_escaped(&mut out, c),
            }
        }
    }
    out.push_str(")$");
    Ok(out)
}

/// Match a haystack against a `SIMILAR TO` pattern with the default escape.
pub fn similar_match(pattern: &str, haystack: &str) -> bool {
    similar_match_with_escape(pattern, haystack, Some('\\'))
}

/// Match a haystack against a `SIMILAR TO` pattern with a custom escape
/// character, or none.
///
/// An invalid pattern matches nothing.
pub fn similar_match_with_escape(pattern: &str, haystack: &str, escape: Option<char>) -> bool {
    similar_to_regex_with_escape(pattern, escape)
        .and_then(|source| Regex::new(&source))
        .map(|regex| regex.is_match(haystack))
        .unwrap_or(false)
}
