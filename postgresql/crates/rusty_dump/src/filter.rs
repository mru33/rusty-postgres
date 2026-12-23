//! PostgreSQL-style filter files.
//!
//! Each non-comment line is `include|exclude OBJECT PATTERN`, where `OBJECT`
//! is `table`, `schema`, `table_data` or `function`. Patterns use the same
//! dotted matching as `-t`/`-n`, and a three-part pattern is treated as
//! `database.schema.object`.
//!
//! Include rules from every source are intersected: an object must match the
//! command-line includes and the filter-file includes when those are present.
//! Exclude rules are unioned and always win.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::DumpError;

/// What a filter rule selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FilterObject {
    /// A table or view.
    Table,
    /// A schema.
    Schema,
    /// Table data only.
    TableData,
    /// A function or procedure.
    Function,
}

impl FilterObject {
    /// The spelling used in a filter file.
    pub fn name(self) -> &'static str {
        match self {
            Self::Table => "table",
            Self::Schema => "schema",
            Self::TableData => "table_data",
            Self::Function => "function",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "table" => Some(Self::Table),
            "schema" => Some(Self::Schema),
            "table_data" | "table-data" => Some(Self::TableData),
            "function" => Some(Self::Function),
            _ => None,
        }
    }
}

/// Whether a rule includes or excludes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterAction {
    /// Keep matching objects.
    Include,
    /// Drop matching objects.
    Exclude,
}

impl FilterAction {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "include" => Some(Self::Include),
            "exclude" => Some(Self::Exclude),
            _ => None,
        }
    }
}

/// One filter line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterRule {
    /// Include or exclude.
    pub action: FilterAction,
    /// Object type.
    pub object: FilterObject,
    /// Optional database qualifier.
    pub database: Option<String>,
    /// Object pattern without the database qualifier.
    pub pattern: String,
    /// One-based source line, for diagnostics.
    pub line: usize,
}

/// A parsed filter file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilterFile {
    /// Rules in file order.
    pub rules: Vec<FilterRule>,
}

/// A filter-file error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FilterError {
    /// A line could not be parsed.
    Line {
        /// One-based line number.
        line: usize,
        /// What is wrong.
        message: String,
    },
    /// The same object is both included and excluded.
    Conflict {
        /// Pattern that appears with both actions.
        pattern: String,
        /// First line using the pattern.
        first: usize,
        /// Conflicting line.
        second: usize,
    },
}

impl fmt::Display for FilterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Line { line, message } => write!(f, "filter line {line}: {message}"),
            Self::Conflict {
                pattern,
                first,
                second,
            } => write!(
                f,
                "filter pattern {pattern:?} is both included (line {first}) and excluded (line {second})"
            ),
        }
    }
}

impl std::error::Error for FilterError {}

impl FilterFile {
    /// Parses filter-file text.
    ///
    /// # Errors
    ///
    /// Returns a [`FilterError`] for a malformed line or a conflicting
    /// include/exclude pair.
    pub fn parse(input: &str) -> Result<Self, FilterError> {
        let mut rules = Vec::new();
        for (index, raw) in input.lines().enumerate() {
            let line = index + 1;
            let text = raw.trim();
            if text.is_empty() || text.starts_with('#') {
                continue;
            }
            let mut words = text.splitn(3, char::is_whitespace);
            let action = words.next().unwrap_or_default();
            let action = FilterAction::parse(action).ok_or_else(|| FilterError::Line {
                line,
                message: format!("unknown action {action:?}; expected include or exclude"),
            })?;
            let object = words.next().unwrap_or_default();
            let object = FilterObject::parse(object).ok_or_else(|| FilterError::Line {
                line,
                message: format!(
                    "unknown object {object:?}; expected table, schema, table_data or function"
                ),
            })?;
            let pattern = words.next().unwrap_or_default().trim();
            if pattern.is_empty() {
                return Err(FilterError::Line {
                    line,
                    message: "missing pattern".to_owned(),
                });
            }
            let (database, pattern) = split_database(pattern);
            rules.push(FilterRule {
                action,
                object,
                database,
                pattern,
                line,
            });
        }
        let file = Self { rules };
        file.validate()?;
        Ok(file)
    }

    /// Checks for include/exclude conflicts.
    ///
    /// # Errors
    ///
    /// Returns [`FilterError::Conflict`] when one pattern has both actions.
    pub fn validate(&self) -> Result<(), FilterError> {
        validate(&self.rules)
    }
}

/// Loads and validates one or more filter files.
///
/// # Errors
///
/// Returns an I/O error for an unreadable file, or a parse/conflict error.
pub fn load_files(paths: &[PathBuf]) -> Result<Vec<FilterRule>, DumpError> {
    let mut rules = Vec::new();
    for path in paths {
        rules.extend(read_file(path)?.rules);
    }
    validate(&rules).map_err(|error| DumpError::InvalidOption(error.to_string()))?;
    Ok(rules)
}

/// Reads and parses one filter file.
///
/// # Errors
///
/// Returns an I/O error for an unreadable file, or a parse/conflict error.
pub fn read_file(path: &Path) -> Result<FilterFile, DumpError> {
    let text = std::fs::read_to_string(path)?;
    FilterFile::parse(&text).map_err(|error| DumpError::InvalidOption(error.to_string()))
}

/// Validates a combined rule list.
///
/// # Errors
///
/// Returns [`FilterError::Conflict`] when one pattern has both actions.
pub fn validate(rules: &[FilterRule]) -> Result<(), FilterError> {
    let mut seen: BTreeMap<(&'static str, String, Option<String>), (FilterAction, usize)> =
        BTreeMap::new();
    for rule in rules {
        let key = (
            rule.object.name(),
            rule.pattern.clone(),
            rule.database.clone(),
        );
        match seen.get(&key) {
            Some((action, first)) if *action != rule.action => {
                return Err(FilterError::Conflict {
                    pattern: rule.pattern.clone(),
                    first: *first,
                    second: rule.line,
                });
            }
            Some(_) => {}
            None => {
                seen.insert(key, (rule.action, rule.line));
            }
        }
    }
    Ok(())
}

/// The decision for one object: `Some(false)` excluded, `Some(true)` included
/// by an include rule, `None` when no rule applies.
pub fn rule_decision(
    rules: &[FilterRule],
    object: FilterObject,
    database: &str,
    schema: &str,
    name: &str,
) -> Option<bool> {
    let qualified = if schema.is_empty() {
        name.to_owned()
    } else {
        format!("{schema}.{name}")
    };
    let mut includes = Vec::new();
    let mut excludes = Vec::new();
    for rule in rules.iter().filter(|rule| rule.object == object) {
        if let Some(rule_database) = &rule.database {
            if !database.is_empty() && !pattern_matches(rule_database, database) {
                continue;
            }
        }
        let matched = match object {
            FilterObject::Schema => schema_pattern_matches(&rule.pattern, schema),
            FilterObject::Table | FilterObject::TableData | FilterObject::Function => {
                pattern_matches(&rule.pattern, &qualified)
            }
        };
        match rule.action {
            FilterAction::Include => includes.push(matched),
            FilterAction::Exclude => excludes.push(matched),
        }
    }
    if excludes.iter().any(|matched| *matched) {
        return Some(false);
    }
    if includes.is_empty() {
        None
    } else {
        Some(includes.iter().any(|matched| *matched))
    }
}

/// PostgreSQL-style dotted pattern matching: exact, or a suffix after a dot.
pub fn pattern_matches(pattern: &str, text: &str) -> bool {
    let pattern = pattern.replace('"', "");
    let text = text.replace('"', "");
    pattern == text || text.ends_with(&format!(".{pattern}"))
}

fn schema_pattern_matches(pattern: &str, schema: &str) -> bool {
    let pattern = pattern.replace('"', "");
    pattern == schema || pattern_matches(&pattern, schema)
}

fn split_database(pattern: &str) -> (Option<String>, String) {
    let parts = split_qualified(pattern);
    if parts.len() >= 3 {
        (
            Some(parts[0].trim_matches('"').to_owned()),
            parts[1..].join("."),
        )
    } else {
        (None, pattern.to_owned())
    }
}

/// Splits a dotted name on unquoted dots, keeping quoted identifiers whole.
pub fn split_qualified(pattern: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut chars = pattern.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '"' => {
                current.push(character);
                if quoted && chars.peek() == Some(&'"') {
                    current.push(chars.next().unwrap_or('"'));
                } else {
                    quoted = !quoted;
                }
            }
            '.' if !quoted => parts.push(std::mem::take(&mut current)),
            _ => current.push(character),
        }
    }
    parts.push(current);
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_form_is_parsed() {
        let file = FilterFile::parse(
            "\
# comment
include table users
exclude table public.logs
include schema app
exclude schema archive
include table_data events
exclude table_data audit
include function app.double
exclude function legacy
",
        )
        .unwrap();
        assert_eq!(file.rules.len(), 8);
        assert_eq!(file.rules[0].object, FilterObject::Table);
        assert_eq!(file.rules[0].action, FilterAction::Include);
        assert_eq!(file.rules[4].object, FilterObject::TableData);
        assert_eq!(file.rules[6].object, FilterObject::Function);
    }

    #[test]
    fn database_qualified_patterns_are_split() {
        let file = FilterFile::parse("include table app.public.users\n").unwrap();
        assert_eq!(file.rules[0].database.as_deref(), Some("app"));
        assert_eq!(file.rules[0].pattern, "public.users");
        let file = FilterFile::parse("include table \"my.db\".users\n").unwrap();
        assert_eq!(file.rules[0].database, None);
        assert_eq!(file.rules[0].pattern, "\"my.db\".users");
    }

    #[test]
    fn bad_lines_report_their_line() {
        assert!(matches!(
            FilterFile::parse("# ok\nkeep table users\n"),
            Err(FilterError::Line { line: 2, .. })
        ));
        assert!(matches!(
            FilterFile::parse("include widget users\n"),
            Err(FilterError::Line { line: 1, .. })
        ));
        assert!(matches!(
            FilterFile::parse("include table\n"),
            Err(FilterError::Line { line: 1, .. })
        ));
    }

    #[test]
    fn conflicting_rules_are_rejected() {
        let error = FilterFile::parse("include table users\nexclude table users\n").unwrap_err();
        assert!(matches!(
            error,
            FilterError::Conflict {
                first: 1,
                second: 2,
                ..
            }
        ));
    }

    #[test]
    fn excludes_override_includes() {
        let rules = FilterFile::parse("include table users\nexclude table users_archive\n")
            .unwrap()
            .rules;
        assert_eq!(
            rule_decision(&rules, FilterObject::Table, "", "public", "users"),
            Some(true)
        );
        assert_eq!(
            rule_decision(&rules, FilterObject::Table, "", "public", "users_archive"),
            Some(false)
        );
        assert_eq!(
            rule_decision(&rules, FilterObject::Table, "", "public", "orders"),
            Some(false)
        );
    }

    #[test]
    fn no_rules_mean_no_decision() {
        assert_eq!(
            rule_decision(&[], FilterObject::Table, "", "public", "users"),
            None
        );
    }

    #[test]
    fn database_qualified_rules_only_match_that_database() {
        let rules = FilterFile::parse("include table app.public.users\n")
            .unwrap()
            .rules;
        assert_eq!(
            rule_decision(&rules, FilterObject::Table, "app", "public", "users"),
            Some(true)
        );
        assert_eq!(
            rule_decision(&rules, FilterObject::Table, "other", "public", "users"),
            None
        );
    }

    #[test]
    fn schema_rules_match_schema_names() {
        let rules = FilterFile::parse("include schema app\n").unwrap().rules;
        assert_eq!(
            rule_decision(&rules, FilterObject::Schema, "", "app", ""),
            Some(true)
        );
        assert_eq!(
            rule_decision(&rules, FilterObject::Schema, "", "public", ""),
            Some(false)
        );
    }

    #[test]
    fn table_data_rules_are_independent_of_table_rules() {
        let rules = FilterFile::parse(
            "include table users\nexclude table_data users\nexclude table_data audit\n",
        )
        .unwrap()
        .rules;
        assert_eq!(
            rule_decision(&rules, FilterObject::Table, "", "public", "users"),
            Some(true)
        );
        assert_eq!(
            rule_decision(&rules, FilterObject::TableData, "", "public", "users"),
            Some(false)
        );
        assert_eq!(
            rule_decision(&rules, FilterObject::TableData, "", "public", "orders"),
            None
        );
    }

    #[test]
    fn pattern_matching_ignores_quotes_and_accepts_suffixes() {
        assert!(pattern_matches("users", "\"public\".\"users\""));
        assert!(pattern_matches("public.users", "\"public\".\"users\""));
        assert!(!pattern_matches("app.users", "\"public\".\"users\""));
    }
}
