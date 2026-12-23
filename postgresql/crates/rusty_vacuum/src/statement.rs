//! Parsing of `VACUUM` statements.
//!
//! [`VacuumStatement::parse`] accepts the PostgreSQL syntax
//!
//! ```text
//! VACUUM [(FULL | FREEZE | ANALYZE | VERBOSE | DISABLE_PAGE_SKIPPING | SKIP_LOCKED)[, ...]]
//!        [table [(column[, ...])]]
//! ```
//!
//! Options are case-insensitive and may be separated by commas or spaces.
//! `ANALYSE` is accepted as a spelling of `ANALYZE`.
//!
//! Dependencies between options are exposed by methods rather than baked into
//! the flag bits: `ANALYZE` asks for a statistics refresh, `FULL` asks for a
//! table rewrite and `FREEZE` asks for aggressive freezing.

use crate::driver::VacuumOptions;
use crate::error::VacuumError;

/// A parsed `VACUUM` statement.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VacuumStatement {
    /// `FULL`: rewrite the relation and rebuild its indexes.
    pub full: bool,
    /// `FREEZE`: freeze every eligible tuple.
    pub freeze: bool,
    /// `ANALYZE`: refresh planner statistics.
    pub analyze: bool,
    /// `VERBOSE`: emit a detailed report.
    pub verbose: bool,
    /// `DISABLE_PAGE_SKIPPING`: examine all-visible pages too.
    pub disable_page_skipping: bool,
    /// `SKIP_LOCKED`: skip relations that cannot be locked immediately.
    pub skip_locked: bool,
    /// Target table, optionally schema-qualified.
    pub table: Option<String>,
    /// Target columns of the analyze step.
    pub columns: Vec<String>,
}

impl VacuumStatement {
    /// Parses `input` into a statement.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError::Config`] when the input is not a `VACUUM`
    /// statement, names an unknown option, or has a malformed table or column
    /// list.
    pub fn parse(input: &str) -> Result<Self, VacuumError> {
        let trimmed = input.trim();
        let (keyword, rest) = split_word(trimmed);
        if !keyword.eq_ignore_ascii_case("vacuum") {
            return Err(VacuumError::Config(
                "statement is not a VACUUM command".into(),
            ));
        }
        let mut statement = Self::default();
        let mut rest = rest.trim();
        if let Some(options) = rest.strip_prefix('(') {
            let end = options.find(')').ok_or_else(|| {
                VacuumError::Config("VACUUM option list is missing its closing ')'".into())
            })?;
            for option in options[..end].split([',', ' ']) {
                statement.apply_option(option.trim())?;
            }
            rest = options[end + 1..].trim();
        } else {
            // The legacy form allows leading option words without parens.
            loop {
                let (word, tail) = split_word(rest);
                if word.is_empty() || !is_option_word(word) {
                    break;
                }
                statement.apply_option(word)?;
                rest = tail.trim();
            }
        }
        if rest.is_empty() {
            return Ok(statement);
        }
        let (table, columns) = match rest.find('(') {
            Some(start) => {
                let end = rest[start..].find(')').ok_or_else(|| {
                    VacuumError::Config("column list is missing its closing ')'".into())
                })? + start;
                let table = rest[..start].trim();
                let columns = rest[start + 1..end]
                    .split(',')
                    .map(str::trim)
                    .filter(|column| !column.is_empty())
                    .map(ToOwned::to_owned)
                    .collect::<Vec<_>>();
                let tail = rest[end + 1..].trim();
                if !tail.is_empty() {
                    return Err(VacuumError::Config(format!(
                        "unexpected text after the column list: {tail}"
                    )));
                }
                (table, columns)
            }
            None => (rest, Vec::new()),
        };
        if table.is_empty() || table.split_whitespace().count() != 1 {
            return Err(VacuumError::Config(format!(
                "invalid VACUUM table name: {table}"
            )));
        }
        statement.table = Some(table.to_owned());
        statement.columns = columns;
        Ok(statement)
    }

    fn apply_option(&mut self, option: &str) -> Result<(), VacuumError> {
        match option.to_ascii_uppercase().as_str() {
            "" => {}
            "FULL" => self.full = true,
            "FREEZE" => self.freeze = true,
            "ANALYZE" | "ANALYSE" => self.analyze = true,
            "VERBOSE" => self.verbose = true,
            "DISABLE_PAGE_SKIPPING" => self.disable_page_skipping = true,
            "SKIP_LOCKED" => self.skip_locked = true,
            other => {
                return Err(VacuumError::Config(format!(
                    "unknown VACUUM option {other}"
                )));
            }
        }
        Ok(())
    }

    /// Returns `true` when the statement requests a table rewrite.
    #[must_use]
    pub fn needs_rewrite(&self) -> bool {
        self.full
    }

    /// Returns `true` when the statement requests a statistics refresh.
    ///
    /// `ANALYZE` is the only source today, but the method is the single place
    /// the dependency lives.
    #[must_use]
    pub fn needs_analyze(&self) -> bool {
        self.analyze
    }

    /// Returns `true` when the statement requests aggressive freezing.
    #[must_use]
    pub fn is_aggressive(&self) -> bool {
        self.freeze
    }

    /// Returns the table name with `default_schema` added when it is not
    /// schema-qualified.
    #[must_use]
    pub fn qualified_table(&self, default_schema: &str) -> Option<String> {
        self.table.as_ref().map(|table| {
            if table.contains('.') {
                table.clone()
            } else {
                format!("{default_schema}.{table}")
            }
        })
    }

    /// Applies the statement's dependencies to a base set of driver options.
    #[must_use]
    pub fn apply_to(&self, mut options: VacuumOptions) -> VacuumOptions {
        options.analyze = options.analyze || self.needs_analyze();
        options.aggressive_freeze = options.aggressive_freeze || self.is_aggressive();
        options
    }
}

fn is_option_word(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "FULL"
            | "FREEZE"
            | "ANALYZE"
            | "ANALYSE"
            | "VERBOSE"
            | "DISABLE_PAGE_SKIPPING"
            | "SKIP_LOCKED"
    )
}

fn split_word(input: &str) -> (&str, &str) {
    match input.find(char::is_whitespace) {
        Some(position) => (&input[..position], &input[position..]),
        None => (input, ""),
    }
}

#[cfg(test)]
mod tests {
    use super::VacuumStatement;
    use crate::driver::VacuumOptions;
    use crate::error::VacuumError;

    #[test]
    fn parses_a_bare_vacuum() {
        let statement = VacuumStatement::parse("VACUUM").unwrap();
        assert_eq!(statement, VacuumStatement::default());
        assert!(!statement.needs_rewrite());
        assert!(!statement.needs_analyze());
        assert!(!statement.is_aggressive());
    }

    #[test]
    fn parses_options_with_dependencies() {
        let statement =
            VacuumStatement::parse("vacuum (full, analyze, freeze, verbose) t").unwrap();
        assert!(statement.full);
        assert!(statement.analyze);
        assert!(statement.freeze);
        assert!(statement.verbose);
        assert!(statement.needs_rewrite());
        assert!(statement.needs_analyze());
        assert!(statement.is_aggressive());
        assert_eq!(statement.table.as_deref(), Some("t"));
    }

    #[test]
    fn parses_table_columns_and_schema() {
        let statement = VacuumStatement::parse("VACUUM (ANALYZE) public.t (a, b ,c)").unwrap();
        assert_eq!(
            statement.qualified_table("public").as_deref(),
            Some("public.t")
        );
        assert_eq!(statement.columns, vec!["a", "b", "c"]);
    }

    #[test]
    fn parses_legacy_option_words_and_spellings() {
        let statement = VacuumStatement::parse("VACUUM FULL VERBOSE t").unwrap();
        assert!(statement.full);
        assert!(statement.verbose);
        let statement = VacuumStatement::parse("VACUUM ANALYSE t").unwrap();
        assert!(statement.analyze);
        let statement =
            VacuumStatement::parse("VACUUM (DISABLE_PAGE_SKIPPING, SKIP_LOCKED)").unwrap();
        assert!(statement.disable_page_skipping);
        assert!(statement.skip_locked);
    }

    #[test]
    fn rejects_unknown_options_and_bad_syntax() {
        assert!(matches!(
            VacuumStatement::parse("VACUUM (EXPLODE) t"),
            Err(VacuumError::Config(_))
        ));
        assert!(matches!(
            VacuumStatement::parse("SELECT 1"),
            Err(VacuumError::Config(_))
        ));
        assert!(matches!(
            VacuumStatement::parse("VACUUM (FULL t"),
            Err(VacuumError::Config(_))
        ));
        assert!(matches!(
            VacuumStatement::parse("VACUUM t (a"),
            Err(VacuumError::Config(_))
        ));
    }

    #[test]
    fn applies_dependencies_to_driver_options() {
        let statement = VacuumStatement::parse("VACUUM (ANALYZE, FREEZE) t").unwrap();
        let options = statement.apply_to(VacuumOptions::default());
        assert!(options.analyze);
        assert!(options.aggressive_freeze);
        let base = VacuumOptions::default().with_analyze(true);
        assert!(VacuumStatement::default().apply_to(base).analyze);
    }
}
