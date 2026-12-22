//! psql-style variable interpolation.
//!
//! `:name` is replaced by the value of variable `name` when the name is not
//! inside a quoted string or identifier and is not part of a `::` cast.
//! Unknown variables are left untouched, as psql does. The `:'name'` and
//! `:"name"` quoted forms are not implemented.

use std::collections::BTreeMap;

/// Replaces known `:name` references in `input`.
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
                let start = index + 1;
                let mut end = start;
                while end < chars.len() && (chars[end].is_alphanumeric() || chars[end] == '_') {
                    end += 1;
                }
                if end > start && (chars[start].is_alphabetic() || chars[start] == '_') {
                    let name: String = chars[start..end].iter().collect();
                    match variables.get(&name) {
                        Some(value) => out.push_str(value),
                        None => {
                            out.push(':');
                            out.push_str(&name);
                        }
                    }
                    index = end;
                } else {
                    out.push(':');
                    index += 1;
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
}
