//! psql-style variable interpolation.
//!
//! Outside quoted strings and identifiers the following forms are recognised:
//!
//! * `:name` is replaced by the variable's value;
//! * `:'name'` is replaced by the value as a quoted SQL string literal;
//! * `:"name"` is replaced by the value as a quoted SQL identifier;
//! * `:{?name}` expands to `TRUE` or `FALSE` depending on whether the
//!   variable is defined.
//!
//! A reference to an undefined variable is left exactly as written. A colon
//! that is part of a `::` cast is never treated as a variable reference.

use std::collections::BTreeMap;

/// Replaces variable references in `input`.
#[must_use]
pub fn substitute(input: &str, variables: &BTreeMap<String, String>) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut index = 0;
    let mut in_single = false;
    let mut in_double = false;
    while index < chars.len() {
        let ch = chars[index];
        match ch {
            '\'' if !in_double => {
                if in_single && chars.get(index + 1) == Some(&'\'') {
                    out.push_str("''");
                    index += 2;
                    continue;
                }
                in_single = !in_single;
                out.push(ch);
                index += 1;
            }
            '"' if !in_single => {
                if in_double && chars.get(index + 1) == Some(&'"') {
                    out.push_str("\"\"");
                    index += 2;
                    continue;
                }
                in_double = !in_double;
                out.push(ch);
                index += 1;
            }
            ':' if !in_single && !in_double => {
                let previous_is_colon = index > 0 && chars[index - 1] == ':';
                let next_is_colon = chars.get(index + 1) == Some(&':');
                if previous_is_colon || next_is_colon {
                    out.push(':');
                    index += 1;
                    continue;
                }
                match substitute_one(&chars, index, variables) {
                    Some((replacement, next)) => {
                        out.push_str(&replacement);
                        index = next;
                    }
                    None => {
                        out.push(':');
                        index += 1;
                    }
                }
            }
            other => {
                out.push(other);
                index += 1;
            }
        }
    }
    out
}

/// Tries to expand the reference starting at the colon at `colon`.
///
/// Returns the replacement and the index just past the consumed text, or
/// `None` when the reference is malformed or the variable is undefined.
fn substitute_one(
    chars: &[char],
    colon: usize,
    variables: &BTreeMap<String, String>,
) -> Option<(String, usize)> {
    let next = colon + 1;
    match chars.get(next)? {
        '\'' => {
            let (name, end) = quoted_name(chars, next, '\'')?;
            let value = variables.get(&name)?;
            Some((format!("'{}'", value.replace('\'', "''")), end))
        }
        '"' => {
            let (name, end) = quoted_name(chars, next, '"')?;
            let value = variables.get(&name)?;
            Some((format!("\"{}\"", value.replace('"', "\"\"")), end))
        }
        '{' if chars.get(next + 1) == Some(&'?') => {
            let start = next + 2;
            let mut end = start;
            while end < chars.len() && chars[end] != '}' {
                end += 1;
            }
            if end == start || chars.get(end) != Some(&'}') {
                return None;
            }
            let name: String = chars[start..end].iter().collect();
            let value = if variables.contains_key(&name) {
                "TRUE"
            } else {
                "FALSE"
            };
            Some((value.to_owned(), end + 1))
        }
        _ => {
            let start = next;
            let mut end = start;
            while end < chars.len() && (chars[end].is_alphanumeric() || chars[end] == '_') {
                end += 1;
            }
            if end == start || !(chars[start].is_alphabetic() || chars[start] == '_') {
                return None;
            }
            let name: String = chars[start..end].iter().collect();
            let value = variables.get(&name)?;
            Some((value.clone(), end))
        }
    }
}

/// Reads a name delimited by `quote` starting at `open` (the quote itself).
fn quoted_name(chars: &[char], open: usize, quote: char) -> Option<(String, usize)> {
    let start = open + 1;
    let mut end = start;
    while end < chars.len() && chars[end] != quote {
        end += 1;
    }
    if end == start || chars.get(end) != Some(&quote) {
        return None;
    }
    Some((chars[start..end].iter().collect(), end + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn variables(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn replaces_known_variable() {
        let vars = variables(&[("table", "users")]);
        assert_eq!(
            substitute("SELECT * FROM :table;", &vars),
            "SELECT * FROM users;"
        );
    }

    #[test]
    fn leaves_unknown_variable_alone() {
        let vars = variables(&[]);
        assert_eq!(substitute("SELECT :missing;", &vars), "SELECT :missing;");
    }

    #[test]
    fn does_not_touch_casts() {
        let vars = variables(&[("x", "1")]);
        assert_eq!(substitute("SELECT 1::int, :x;", &vars), "SELECT 1::int, 1;");
    }

    #[test]
    fn does_not_substitute_inside_quotes() {
        let vars = variables(&[("x", "1")]);
        assert_eq!(
            substitute("SELECT ':x', \"a:x\", :x;", &vars),
            "SELECT ':x', \"a:x\", 1;"
        );
    }

    #[test]
    fn handles_doubled_quotes() {
        let vars = variables(&[("x", "1")]);
        assert_eq!(
            substitute("SELECT 'it''s :x', :x;", &vars),
            "SELECT 'it''s :x', 1;"
        );
    }

    #[test]
    fn variable_names_need_a_leading_letter_or_underscore() {
        let vars = variables(&[("x1", "ok"), ("_y", "why")]);
        assert_eq!(substitute(":x1 :_y :1", &vars), "ok why :1");
    }

    #[test]
    fn empty_variable_value_removes_the_reference() {
        let vars = variables(&[("empty", "")]);
        assert_eq!(substitute("a:empty;", &vars), "a;");
    }

    #[test]
    fn quoted_literal_form_escapes_quotes() {
        let vars = variables(&[("name", "O'Brien")]);
        assert_eq!(substitute("SELECT :'name';", &vars), "SELECT 'O''Brien';");
    }

    #[test]
    fn quoted_identifier_form_escapes_quotes() {
        let vars = variables(&[("name", "a\"b")]);
        assert_eq!(
            substitute("SELECT 1 AS :\"name\";", &vars),
            "SELECT 1 AS \"a\"\"b\";"
        );
    }

    #[test]
    fn existence_test_expands_to_boolean() {
        let vars = variables(&[("here", "x")]);
        assert_eq!(substitute(":{?here} :{?gone}", &vars), "TRUE FALSE");
    }

    #[test]
    fn undefined_quoted_forms_are_left_alone() {
        let vars = variables(&[]);
        assert_eq!(substitute(":'a' :\"b\" :{?c}", &vars), ":'a' :\"b\" FALSE");
    }

    #[test]
    fn malformed_existence_test_is_left_alone() {
        let vars = variables(&[("a", "1")]);
        assert_eq!(substitute(":{?a", &vars), ":{?a");
        assert_eq!(substitute(":{}", &vars), ":{}");
    }
}
