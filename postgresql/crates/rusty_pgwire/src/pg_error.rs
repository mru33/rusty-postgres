//! PostgreSQL error reports and SQLSTATE codes.

use crate::backend::{ErrorFields, error_response};

/// Severity of a PostgreSQL error report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ErrorSeverity {
    /// A non-fatal error (`ERROR`).
    #[default]
    Error,
    /// A fatal error that ends the session (`FATAL`).
    Fatal,
    /// An internal panic (`PANIC`).
    Panic,
    /// A warning (`WARNING`).
    Warning,
    /// A notice (`NOTICE`).
    Notice,
    /// Debug output (`DEBUG`).
    Debug,
    /// Informational output (`INFO`).
    Info,
    /// Server log output (`LOG`).
    Log,
}

impl ErrorSeverity {
    /// The protocol string for this severity.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Fatal => "FATAL",
            Self::Panic => "PANIC",
            Self::Warning => "WARNING",
            Self::Notice => "NOTICE",
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Log => "LOG",
        }
    }
}

/// A structured PostgreSQL error report.
///
/// The fields map directly to the `ErrorResponse` and `NoticeResponse`
/// protocol fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PgError {
    /// Severity shown to the client.
    pub severity: ErrorSeverity,
    /// SQLSTATE code, such as [`sqlstate::SYNTAX_ERROR`].
    pub code: String,
    /// Primary message.
    pub message: String,
    /// Secondary detail.
    pub detail: Option<String>,
    /// Hint suggesting a fix.
    pub hint: Option<String>,
    /// 1-based character position in the query.
    pub position: Option<i32>,
    /// Context in which the error occurred.
    pub where_context: Option<String>,
    /// Schema name.
    pub schema_name: Option<String>,
    /// Table name.
    pub table_name: Option<String>,
    /// Column name.
    pub column_name: Option<String>,
    /// Data type name.
    pub type_name: Option<String>,
    /// Constraint name.
    pub constraint_name: Option<String>,
}

impl PgError {
    /// Creates an `ERROR` report from a SQLSTATE code and message.
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            severity: ErrorSeverity::Error,
            code: code.into(),
            message: message.into(),
            detail: None,
            hint: None,
            position: None,
            where_context: None,
            schema_name: None,
            table_name: None,
            column_name: None,
            type_name: None,
            constraint_name: None,
        }
    }

    /// Sets the severity.
    pub fn with_severity(mut self, severity: ErrorSeverity) -> Self {
        self.severity = severity;
        self
    }

    /// Sets the detail.
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// Sets the hint.
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Sets the query character position.
    pub fn with_position(mut self, position: i32) -> Self {
        self.position = Some(position);
        self
    }

    /// Sets the where-context.
    pub fn with_where(mut self, context: impl Into<String>) -> Self {
        self.where_context = Some(context.into());
        self
    }

    /// Sets the schema name.
    pub fn with_schema_name(mut self, schema: impl Into<String>) -> Self {
        self.schema_name = Some(schema.into());
        self
    }

    /// Sets the table name.
    pub fn with_table_name(mut self, table: impl Into<String>) -> Self {
        self.table_name = Some(table.into());
        self
    }

    /// Sets the column name.
    pub fn with_column_name(mut self, column: impl Into<String>) -> Self {
        self.column_name = Some(column.into());
        self
    }

    /// Sets the data type name.
    pub fn with_type_name(mut self, type_name: impl Into<String>) -> Self {
        self.type_name = Some(type_name.into());
        self
    }

    /// Sets the constraint name.
    pub fn with_constraint_name(mut self, constraint: impl Into<String>) -> Self {
        self.constraint_name = Some(constraint.into());
        self
    }

    /// Converts this report into protocol error fields.
    pub fn to_error_fields(&self) -> ErrorFields {
        ErrorFields {
            severity: Some(self.severity.as_str().to_owned()),
            code: Some(self.code.clone()),
            message: Some(self.message.clone()),
            detail: self.detail.clone(),
            hint: self.hint.clone(),
            position: self.position,
            r#where: self.where_context.clone(),
            schema_name: self.schema_name.clone(),
            table_name: self.table_name.clone(),
            column_name: self.column_name.clone(),
            type_name: self.type_name.clone(),
            constraint_name: self.constraint_name.clone(),
        }
    }

    /// Encodes this report as an `ErrorResponse` message.
    pub fn encode(&self) -> Vec<u8> {
        error_response(&self.to_error_fields())
    }
}

/// Common SQLSTATE codes.
pub mod sqlstate {
    /// Successful completion (`00000`).
    pub const SUCCESSFUL_COMPLETION: &str = "00000";
    /// Warning (`01000`).
    pub const WARNING: &str = "01000";
    /// No data (`02000`).
    pub const NO_DATA: &str = "02000";
    /// Feature not supported (`0A000`).
    pub const FEATURE_NOT_SUPPORTED: &str = "0A000";
    /// Connection exception (`08000`).
    pub const CONNECTION_EXCEPTION: &str = "08000";
    /// Protocol violation (`08P01`).
    pub const PROTOCOL_VIOLATION: &str = "08P01";
    /// Invalid text representation (`22P02`).
    pub const INVALID_TEXT_REPRESENTATION: &str = "22P02";
    /// Invalid parameter value (`22023`).
    pub const INVALID_PARAMETER_VALUE: &str = "22023";
    /// Division by zero (`22012`).
    pub const DIVISION_BY_ZERO: &str = "22012";
    /// Numeric value out of range (`22003`).
    pub const NUMERIC_VALUE_OUT_OF_RANGE: &str = "22003";
    /// Not null violation (`23502`).
    pub const NOT_NULL_VIOLATION: &str = "23502";
    /// Foreign key violation (`23503`).
    pub const FOREIGN_KEY_VIOLATION: &str = "23503";
    /// Unique violation (`23505`).
    pub const UNIQUE_VIOLATION: &str = "23505";
    /// Check violation (`23514`).
    pub const CHECK_VIOLATION: &str = "23514";
    /// Invalid authorization specification (`28000`).
    pub const INVALID_AUTHORIZATION: &str = "28000";
    /// Serialization failure (`40001`).
    pub const SERIALIZATION_FAILURE: &str = "40001";
    /// Deadlock detected (`40P01`).
    pub const DEADLOCK_DETECTED: &str = "40P01";
    /// Syntax error (`42601`).
    pub const SYNTAX_ERROR: &str = "42601";
    /// Undefined table (`42P01`).
    pub const UNDEFINED_TABLE: &str = "42P01";
    /// Undefined column (`42703`).
    pub const UNDEFINED_COLUMN: &str = "42703";
    /// Duplicate table (`42P07`).
    pub const DUPLICATE_TABLE: &str = "42P07";
    /// Too many connections (`53300`).
    pub const TOO_MANY_CONNECTIONS: &str = "53300";
    /// Query canceled (`57014`).
    pub const QUERY_CANCELED: &str = "57014";
    /// Internal error (`XX000`).
    pub const INTERNAL_ERROR: &str = "XX000";
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn severity_strings() {
        assert_eq!(ErrorSeverity::Error.as_str(), "ERROR");
        assert_eq!(ErrorSeverity::Fatal.as_str(), "FATAL");
        assert_eq!(ErrorSeverity::Warning.as_str(), "WARNING");
        assert_eq!(ErrorSeverity::default(), ErrorSeverity::Error);
    }

    #[test]
    fn error_fields_include_every_present_value() {
        let error = PgError::new(sqlstate::UNIQUE_VIOLATION, "duplicate key")
            .with_detail("Key (id)=(1) already exists.")
            .with_hint("Use another id.")
            .with_position(7)
            .with_where("INSERT INTO t")
            .with_schema_name("public")
            .with_table_name("t")
            .with_column_name("id")
            .with_type_name("int4")
            .with_constraint_name("t_pkey");
        let fields = error.to_error_fields();
        assert_eq!(fields.severity.as_deref(), Some("ERROR"));
        assert_eq!(fields.code.as_deref(), Some("23505"));
        assert_eq!(fields.message.as_deref(), Some("duplicate key"));
        assert_eq!(
            fields.detail.as_deref(),
            Some("Key (id)=(1) already exists.")
        );
        assert_eq!(fields.hint.as_deref(), Some("Use another id."));
        assert_eq!(fields.position, Some(7));
        assert_eq!(fields.r#where.as_deref(), Some("INSERT INTO t"));
        assert_eq!(fields.schema_name.as_deref(), Some("public"));
        assert_eq!(fields.table_name.as_deref(), Some("t"));
        assert_eq!(fields.column_name.as_deref(), Some("id"));
        assert_eq!(fields.type_name.as_deref(), Some("int4"));
        assert_eq!(fields.constraint_name.as_deref(), Some("t_pkey"));
    }

    #[test]
    fn minimal_error_encodes_severity_code_and_message() {
        let encoded = PgError::new(sqlstate::SYNTAX_ERROR, "boom").encode();
        assert_eq!(
            encoded,
            b"E\x00\x00\x00\x20SERROR\x00VERROR\x00C42601\x00Mboom\x00\x00".to_vec()
        );
    }
}
