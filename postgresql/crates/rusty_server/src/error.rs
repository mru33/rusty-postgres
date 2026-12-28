//! Database errors and the SQLSTATE codes the server emits.
//!
//! Every failure that reaches a client is converted into a [`DbError`] and then
//! into an `ErrorResponse` by the session layer. Nothing in the server panics on
//! malformed client input: the error type is the only failure channel.

use std::fmt;

use rusty_pgwire::ErrorFields;
use rusty_txn::{LockRequest, WaitPolicy};

/// SQLSTATE codes used by the server.
pub mod sqlstate {
    /// `successful_completion`
    pub const SUCCESSFUL_COMPLETION: &str = "00000";
    /// `feature_not_supported`
    pub const FEATURE_NOT_SUPPORTED: &str = "0A000";
    /// `protocol_violation`
    pub const PROTOCOL_VIOLATION: &str = "08P01";
    /// `connection_exception`
    pub const CONNECTION_EXCEPTION: &str = "08000";
    /// `invalid_text_representation`
    pub const INVALID_TEXT_REPRESENTATION: &str = "22P02";
    /// `invalid_parameter_value`
    pub const INVALID_PARAMETER_VALUE: &str = "22023";
    /// `numeric_value_out_of_range`
    pub const NUMERIC_VALUE_OUT_OF_RANGE: &str = "22003";
    /// `division_by_zero`
    pub const DIVISION_BY_ZERO: &str = "22012";
    /// `syntax_error`
    pub const SYNTAX_ERROR: &str = "42601";
    /// `undefined_column`
    pub const UNDEFINED_COLUMN: &str = "42703";
    /// `undefined_object` (also used for unknown GUCs)
    pub const UNDEFINED_OBJECT: &str = "42704";
    /// `undefined_function`
    pub const UNDEFINED_FUNCTION: &str = "42883";
    /// `datatype_mismatch`
    pub const DATATYPE_MISMATCH: &str = "42804";
    /// `cannot_coerce`
    pub const CANNOT_COERCE: &str = "42846";
    /// `invalid_authorization_specification`
    pub const INVALID_AUTHORIZATION_SPECIFICATION: &str = "28000";
    /// `invalid_catalog_name`
    pub const INVALID_CATALOG_NAME: &str = "3D000";
    /// `invalid_schema_name`
    pub const INVALID_SCHEMA_NAME: &str = "3F000";
    /// `duplicate_prepared_statement`
    pub const DUPLICATE_PREPARED_STATEMENT: &str = "42P05";
    /// `invalid_sql_statement_name`
    pub const INVALID_SQL_STATEMENT_NAME: &str = "26000";
    /// `invalid_cursor_name`
    pub const INVALID_CURSOR_NAME: &str = "34000";
    /// `in_failed_sql_transaction`
    pub const IN_FAILED_SQL_TRANSACTION: &str = "25P02";
    /// `cant_change_runtime_param`
    pub const CANT_CHANGE_RUNTIME_PARAM: &str = "55P02";
    /// `configuration_limit_exceeded`
    pub const CONFIGURATION_LIMIT_EXCEEDED: &str = "53400";
    /// `too_many_connections`
    pub const TOO_MANY_CONNECTIONS: &str = "53300";
    /// `object_not_in_prerequisite_state`
    pub const OBJECT_NOT_IN_PREREQUISITE_STATE: &str = "55000";
    /// `admin_shutdown`
    pub const ADMIN_SHUTDOWN: &str = "57P01";
    /// `internal_error`
    pub const INTERNAL_ERROR: &str = "XX000";
}

/// Severity carried by an error message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    /// A statement failed but the connection continues (`ERROR`).
    Error,
    /// The connection is being aborted (`FATAL`).
    Fatal,
}

impl Severity {
    /// The wire representation of the severity.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Fatal => "FATAL",
        }
    }
}

/// A pending heavyweight lock request that a session must wait for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockWait {
    /// The lock to acquire.
    pub request: LockRequest,
    /// How to wait; the engine always asks for a blocking wait.
    pub policy: WaitPolicy,
}

/// A database error ready to be reported as a protocol `ErrorResponse`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DbError {
    /// Severity of the message.
    pub severity: Severity,
    /// Five-character SQLSTATE code.
    pub code: &'static str,
    /// Primary, human-readable message.
    pub message: String,
    /// Optional secondary detail.
    pub detail: Option<String>,
    /// Optional hint suggesting a fix.
    pub hint: Option<String>,
    /// Optional 1-based character position in the query.
    pub position: Option<i32>,
    /// Set when the statement stopped because it must wait for a lock. The
    /// session waits and retries instead of reporting this to the client.
    pub wait: Option<LockWait>,
}

impl DbError {
    /// Creates an `ERROR` with `code` and `message`.
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Error,
            code,
            message: message.into(),
            detail: None,
            hint: None,
            position: None,
            wait: None,
        }
    }

    /// Creates the internal marker a session turns into a lock wait.
    #[must_use]
    pub fn lock_wait(request: LockRequest) -> Self {
        Self {
            severity: Severity::Error,
            code: "55P03",
            message: format!("waiting for lock on {}", request.tag.describe()),
            detail: None,
            hint: None,
            position: None,
            wait: Some(LockWait {
                request,
                policy: WaitPolicy::Block,
            }),
        }
    }

    /// Marks this error as `FATAL`, which ends the connection.
    #[must_use]
    pub fn fatal(mut self) -> Self {
        self.severity = Severity::Fatal;
        self
    }

    /// Attaches a detail string.
    #[must_use]
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// Attaches a hint string.
    #[must_use]
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Attaches a 1-based query position.
    #[must_use]
    pub fn with_position(mut self, position: i32) -> Self {
        self.position = Some(position);
        self
    }

    /// Creates an `ERROR` for a recognised but unimplemented feature.
    pub fn feature_not_supported(feature: &str) -> Self {
        Self::new(
            sqlstate::FEATURE_NOT_SUPPORTED,
            format!("{feature} is not supported yet"),
        )
    }

    /// Creates an `ERROR` for an unknown configuration parameter.
    pub fn unrecognized_parameter(name: &str) -> Self {
        Self::new(
            sqlstate::UNDEFINED_OBJECT,
            format!("unrecognized configuration parameter \"{name}\""),
        )
    }

    /// Creates an `ERROR` for an invalid GUC value.
    pub fn invalid_parameter_value(name: &str, value: &str) -> Self {
        Self::new(
            sqlstate::INVALID_PARAMETER_VALUE,
            format!("invalid value for parameter \"{name}\": \"{value}\""),
        )
    }

    /// Creates an `ERROR` for a column that does not exist.
    pub fn undefined_column(name: &str) -> Self {
        Self::new(
            sqlstate::UNDEFINED_COLUMN,
            format!("column \"{name}\" does not exist"),
        )
    }

    /// Creates an `ERROR` for a protocol violation.
    pub fn protocol_violation(message: impl Into<String>) -> Self {
        Self::new(sqlstate::PROTOCOL_VIOLATION, message)
    }

    /// Converts the error into the field set consumed by
    /// [`rusty_pgwire::error_response`].
    #[must_use]
    pub fn to_fields(&self) -> ErrorFields {
        let fields = ErrorFields::new(self.severity.as_str(), self.code, self.message.clone());
        let fields = match &self.detail {
            Some(detail) => fields.with_detail(detail.clone()),
            None => fields,
        };
        let fields = match &self.hint {
            Some(hint) => fields.with_hint(hint.clone()),
            None => fields,
        };
        match self.position {
            Some(position) => fields.with_position(position),
            None => fields,
        }
    }
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {} ({})",
            self.severity.as_str(),
            self.message,
            self.code
        )
    }
}

impl std::error::Error for DbError {}

impl From<rusty_txn::TxnError> for DbError {
    fn from(error: rusty_txn::TxnError) -> Self {
        use rusty_txn::TxnError;
        let code: &'static str = match &error {
            TxnError::Deadlock { .. } => "40P01",
            TxnError::LockTimeout | TxnError::LockNotAvailable { .. } => "55P03",
            TxnError::StatementTimeout | TxnError::Cancelled => "57014",
            TxnError::Serialization { .. } => "40001",
            TxnError::Skipped => sqlstate::INTERNAL_ERROR,
            TxnError::DuplicateGid(_) => "42710",
            TxnError::UnknownGid(_) => "42704",
            TxnError::NoTransaction(_) => "25P01",
            TxnError::SavepointNotFound(_) => "3B001",
            TxnError::Io(_) | TxnError::Corrupt(_) => sqlstate::INTERNAL_ERROR,
        };
        let mut converted = Self::new(code, error.message());
        if let Some(detail) = error.detail() {
            converted = converted.with_detail(detail);
        }
        if let Some(hint) = error.hint() {
            converted = converted.with_hint(hint);
        }
        converted
    }
}
