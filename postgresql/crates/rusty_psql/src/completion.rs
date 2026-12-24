//! Completion candidate sources for the line editor.
//!
//! The editor asks the caller for candidates; this module supplies the static
//! ones (meta-command names and SQL keywords) and helpers for merging in names
//! fetched from the catalog.

/// Meta-command names offered by Tab completion.
pub const META_COMMANDS: &[&str] = &[
    "\\?",
    "\\c",
    "\\conninfo",
    "\\copy",
    "\\d",
    "\\dd",
    "\\df",
    "\\di",
    "\\dm",
    "\\dn",
    "\\dp",
    "\\ds",
    "\\dt",
    "\\dD",
    "\\dT",
    "\\du",
    "\\dv",
    "\\dx",
    "\\e",
    "\\echo",
    "\\ef",
    "\\elif",
    "\\else",
    "\\encoding",
    "\\endif",
    "\\ev",
    "\\g",
    "\\gdesc",
    "\\gexec",
    "\\gset",
    "\\gx",
    "\\h",
    "\\i",
    "\\if",
    "\\ir",
    "\\l",
    "\\lo_export",
    "\\lo_import",
    "\\lo_list",
    "\\lo_unlink",
    "\\o",
    "\\password",
    "\\pset",
    "\\q",
    "\\qecho",
    "\\reset",
    "\\set",
    "\\timing",
    "\\unset",
    "\\watch",
    "\\x",
    "\\z",
];

/// SQL keywords offered by Tab completion.
pub const SQL_KEYWORDS: &[&str] = &[
    "ALL",
    "ALTER",
    "ANALYZE",
    "AND",
    "AS",
    "BEGIN",
    "BY",
    "CASCADE",
    "CASE",
    "COMMIT",
    "COPY",
    "CREATE",
    "DEFAULT",
    "DELETE",
    "DISTINCT",
    "DROP",
    "ELSE",
    "END",
    "EXISTS",
    "EXPLAIN",
    "FOREIGN",
    "FROM",
    "GRANT",
    "GROUP",
    "HAVING",
    "IF",
    "IN",
    "INDEX",
    "INNER",
    "INSERT",
    "INTO",
    "IS",
    "JOIN",
    "KEY",
    "LEFT",
    "LIMIT",
    "NOT",
    "NULL",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OUTER",
    "PRIMARY",
    "REFERENCES",
    "RETURNING",
    "REVOKE",
    "RIGHT",
    "ROLLBACK",
    "SELECT",
    "SET",
    "SHOW",
    "STDIN",
    "STDOUT",
    "TABLE",
    "THEN",
    "TRANSACTION",
    "UNION",
    "UPDATE",
    "VACUUM",
    "VALUES",
    "VIEW",
    "WHEN",
    "WHERE",
    "WITH",
];

/// Returns the static candidates for `prefix`.
///
/// A prefix starting with a backslash completes meta-command names; anything
/// else completes SQL keywords. Matching is case-insensitive and the canonical
/// spelling is returned.
#[must_use]
pub fn static_candidates(prefix: &str) -> Vec<String> {
    let source = if prefix.starts_with('\\') {
        META_COMMANDS
    } else {
        SQL_KEYWORDS
    };
    matching(source.iter().copied(), prefix)
}

/// Filters `names` by `prefix`, case-insensitively, removing duplicates and
/// sorting the result.
#[must_use]
pub fn matching_names(names: &[String], prefix: &str) -> Vec<String> {
    matching(names.iter().map(String::as_str), prefix)
}

fn matching<'a>(names: impl Iterator<Item = &'a str>, prefix: &str) -> Vec<String> {
    let needle = prefix.to_lowercase();
    let mut matches: Vec<String> = names
        .filter(|name| name.to_lowercase().starts_with(&needle))
        .map(str::to_owned)
        .collect();
    matches.sort();
    matches.dedup();
    matches
}

/// Merges several candidate lists, keeping the first occurrence of each entry.
#[must_use]
pub fn merge(lists: &[Vec<String>]) -> Vec<String> {
    let mut merged = Vec::new();
    for list in lists {
        for candidate in list {
            if !merged.contains(candidate) {
                merged.push(candidate.clone());
            }
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meta_prefix_lists_meta_commands() {
        let candidates = static_candidates("\\d");
        assert!(candidates.contains(&"\\d".to_owned()));
        assert!(candidates.contains(&"\\dt".to_owned()));
        assert!(candidates.contains(&"\\dn".to_owned()));
        assert!(candidates.contains(&"\\du".to_owned()));
        assert!(candidates.contains(&"\\df".to_owned()));
        assert!(candidates.contains(&"\\dp".to_owned()));
        assert!(candidates.contains(&"\\dd".to_owned()));
        assert!(candidates.contains(&"\\dT".to_owned()));
        assert!(candidates.contains(&"\\dx".to_owned()));
        assert!(!candidates.contains(&"\\q".to_owned()));
    }

    #[test]
    fn meta_prefix_is_case_insensitive_for_letters() {
        let candidates = static_candidates("\\D");
        assert!(candidates.contains(&"\\dt".to_owned()));
    }

    #[test]
    fn sql_prefix_lists_keywords() {
        let candidates = static_candidates("sel");
        assert_eq!(candidates, vec!["SELECT".to_owned()]);
        assert!(static_candidates("").contains(&"FROM".to_owned()));
    }

    #[test]
    fn no_matches_returns_an_empty_list() {
        assert!(static_candidates("\\zzz").is_empty());
        assert!(static_candidates("zzz").is_empty());
    }

    #[test]
    fn catalog_names_are_filtered_and_sorted() {
        let names = vec![
            "users".to_owned(),
            "orders".to_owned(),
            "user_log".to_owned(),
        ];
        assert_eq!(
            matching_names(&names, "user"),
            vec!["user_log".to_owned(), "users".to_owned()]
        );
        assert!(matching_names(&names, "nope").is_empty());
    }

    #[test]
    fn merging_keeps_the_first_occurrence() {
        assert_eq!(
            merge(&[
                vec!["a".to_owned(), "b".to_owned()],
                vec!["b".to_owned(), "c".to_owned()]
            ]),
            vec!["a".to_owned(), "b".to_owned(), "c".to_owned()]
        );
    }
}
