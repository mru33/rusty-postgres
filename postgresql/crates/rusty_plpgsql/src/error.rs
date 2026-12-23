//! Errors reported while compiling or running PL/pgSQL code.

use std::fmt;

/// SQLSTATE codes raised by the PL/pgSQL engine.
pub mod sqlstate {
    /// `42601`: syntax error.
    pub const SYNTAX_ERROR: &str = "42601";
    /// `42703`: undefined column or variable.
    pub const UNDEFINED_COLUMN: &str = "42703";
    /// `42883`: undefined function.
    pub const UNDEFINED_FUNCTION: &str = "42883";
    /// `42725`: ambiguous function.
    pub const AMBIGUOUS_FUNCTION: &str = "42725";
    /// `21000`: cardinality violation.
    pub const CARDINALITY_VIOLATION: &str = "21000";
    /// `42804`: datatype mismatch.
    pub const DATATYPE_MISMATCH: &str = "42804";
    /// `22012`: division by zero.
    pub const DIVISION_BY_ZERO: &str = "22012";
    /// `22004`: null value not allowed.
    pub const NULL_VALUE_NOT_ALLOWED: &str = "22004";
    /// `2D000`: invalid transaction termination.
    pub const INVALID_TRANSACTION_TERMINATION: &str = "2D000";
    /// `54001`: program limit exceeded.
    pub const PROGRAM_LIMIT_EXCEEDED: &str = "54001";
    /// `57014`: query canceled.
    pub const QUERY_CANCELED: &str = "57014";
    /// `P0001`: exception raised by `RAISE`.
    pub const RAISE_EXCEPTION: &str = "P0001";
    /// `P0002`: no data found.
    pub const NO_DATA_FOUND: &str = "P0002";
    /// `P0003`: too many rows returned.
    pub const TOO_MANY_ROWS: &str = "P0003";
    /// `P0004`: assertion failure.
    pub const ASSERT_FAILURE: &str = "P0004";
    /// `20000`: no branch of a `CASE` statement matched.
    pub const CASE_NOT_FOUND: &str = "20000";
    /// `34000`: invalid cursor name.
    pub const INVALID_CURSOR_NAME: &str = "34000";
    /// `0A000`: feature not supported.
    pub const FEATURE_NOT_SUPPORTED: &str = "0A000";
    /// `22023`: invalid parameter value.
    pub const INVALID_PARAMETER_VALUE: &str = "22023";
    /// `0Z002`: stacked diagnostics accessed outside an exception handler.
    pub const STACKED_DIAGNOSTICS_ACCESSED_WITHOUT_ACTIVE_HANDLER: &str = "0Z002";
}

/// Secondary error fields exposed by `GET STACKED DIAGNOSTICS`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ErrorFields {
    /// Name of the column associated with the error.
    pub column_name: Option<String>,
    /// Name of the constraint associated with the error.
    pub constraint_name: Option<String>,
    /// Name of the table associated with the error.
    pub table_name: Option<String>,
    /// Name of the schema associated with the error.
    pub schema_name: Option<String>,
    /// Name of the data type associated with the error.
    pub datatype_name: Option<String>,
}

/// An error raised while compiling or executing PL/pgSQL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlpgsqlError {
    /// Five-character SQLSTATE code.
    pub sqlstate: String,
    /// Primary human-readable message.
    pub message: String,
    /// Optional detail line.
    pub detail: Option<Box<str>>,
    /// Optional hint.
    pub hint: Option<Box<str>>,
    /// Byte offset in the function source, when known.
    pub position: Option<usize>,
    /// Context entries, innermost first.
    pub context: Box<[String]>,
    /// Optional object fields for stacked diagnostics.
    pub fields: Option<Box<ErrorFields>>,
}

impl PlpgsqlError {
    /// Creates an error with the given SQLSTATE and message.
    #[must_use]
    pub fn new(sqlstate: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            sqlstate: sqlstate.into(),
            message: message.into(),
            detail: None,
            hint: None,
            position: None,
            context: Box::default(),
            fields: None,
        }
    }

    /// Creates a syntax error at a byte position.
    #[must_use]
    pub fn syntax(message: impl Into<String>, position: usize) -> Self {
        Self::new(sqlstate::SYNTAX_ERROR, message).with_position(position)
    }

    /// Sets the detail line.
    #[must_use]
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into().into_boxed_str());
        self
    }

    /// Sets the hint.
    #[must_use]
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into().into_boxed_str());
        self
    }

    /// Sets the source byte position.
    #[must_use]
    pub fn with_position(mut self, position: usize) -> Self {
        self.position = Some(position);
        self
    }

    /// Appends one context entry.
    pub fn push_context(&mut self, entry: impl Into<String>) {
        let mut context = std::mem::take(&mut self.context).into_vec();
        context.push(entry.into());
        self.context = context.into_boxed_slice();
    }

    /// Returns a copy with one more context entry.
    #[must_use]
    pub fn in_context(mut self, entry: impl Into<String>) -> Self {
        self.push_context(entry);
        self
    }

    /// Returns `true` when the SQLSTATE equals `code` or, for a two-character
    /// `code`, belongs to that SQLSTATE class.
    #[must_use]
    pub fn matches_sqlstate(&self, code: &str) -> bool {
        if code.len() >= 5 {
            self.sqlstate == code
        } else {
            self.sqlstate.starts_with(code)
        }
    }
}

impl fmt::Display for PlpgsqlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (SQLSTATE {})", self.message, self.sqlstate)?;
        if let Some(detail) = &self.detail {
            write!(f, ": {detail}")?;
        }
        Ok(())
    }
}

impl std::error::Error for PlpgsqlError {}

/// Convenience result type for PL/pgSQL operations.
pub type Result<T> = std::result::Result<T, PlpgsqlError>;

/// Returns the SQLSTATE code for a named exception condition.
///
/// The recognized names mirror PostgreSQL's common condition names, including
/// `division_by_zero` (`22012`), `no_data_found` (`P0002`), `too_many_rows`
/// (`P0003`), `unique_violation` (`23505`), `null_value_not_allowed`
/// (`22004`), `raise_exception` (`P0001`), `assert_failure` (`P0004`),
/// `case_not_found` (`20000`), `query_canceled` (`57014`),
/// `feature_not_supported` (`0A000`), `numeric_value_out_of_range` (`22003`),
/// `invalid_text_representation` (`22P02`), `undefined_column` (`42703`),
/// `undefined_function` (`42883`), `undefined_table` (`42P01`),
/// `datatype_mismatch` (`42804`), `invalid_cursor_name` (`34000`) and
/// `syntax_error` (`42601`).
#[must_use]
pub fn condition_sqlstate(name: &str) -> Option<&'static str> {
    let code = match name {
        "successful_completion" => "00000",
        "warning" => "01000",
        "no_data" => "02000",
        "no_data_found" => "P0002",
        "too_many_rows" => "P0003",
        "case_not_found" => "20000",
        "connection_exception" => "08000",
        "feature_not_supported" => "0A000",
        "invalid_transaction_termination" => "2D000",
        "invalid_cursor_name" => "34000",
        "stacked_diagnostics_accessed_without_active_handler" => "0Z002",
        "invalid_parameter_value" => "22023",
        "invalid_text_representation" => "22P02",
        "division_by_zero" => "22012",
        "numeric_value_out_of_range" => "22003",
        "null_value_not_allowed" => "22004",
        "string_data_right_truncation" => "22001",
        "unique_violation" => "23505",
        "foreign_key_violation" => "23503",
        "not_null_violation" => "23502",
        "check_violation" => "23514",
        "raise_exception" => "P0001",
        "assert_failure" => "P0004",
        "query_canceled" => "57014",
        "program_limit_exceeded" => "54001",
        "syntax_error" => "42601",
        "undefined_column" => "42703",
        "undefined_table" => "42P01",
        "undefined_function" => "42883",
        "undefined_object" => "42704",
        "duplicate_table" => "42P07",
        "datatype_mismatch" => "42804",
        "undefined_parameter" => "42P02",
        "invalid_sql_statement_name" => "26000",
        _ => return None,
    };
    Some(code)
}
