//! The server-programming interface used by PL/pgSQL to run SQL.

use std::fmt;

use rusty_types::datum::Datum;

use crate::error::PlpgsqlError;

/// A prepared SQL statement handed back to the caller of [`Spi::prepare`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpiPlan {
    /// SQL text of the statement.
    pub sql: String,
    /// Declared parameter type OIDs.
    pub param_types: Vec<u32>,
}

impl SpiPlan {
    /// Creates a plan for `sql` with the given parameter types.
    #[must_use]
    pub fn new(sql: impl Into<String>, param_types: Vec<u32>) -> Self {
        Self {
            sql: sql.into(),
            param_types,
        }
    }
}

/// The outcome of one SPI execution.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SpiResult {
    /// Result rows; empty for statements that return no rows.
    pub rows: Vec<Vec<Datum>>,
    /// PostgreSQL command tag such as `SELECT 3` or `INSERT 0 1`.
    pub command_tag: String,
    /// Output column names, when the statement produces a result set.
    pub columns: Vec<String>,
    /// Output column type OIDs, parallel to `columns`.
    pub column_types: Vec<u32>,
}

impl SpiResult {
    /// Creates a result from rows and a command tag.
    #[must_use]
    pub fn new(rows: Vec<Vec<Datum>>, command_tag: impl Into<String>) -> Self {
        Self {
            rows,
            command_tag: command_tag.into(),
            columns: Vec::new(),
            column_types: Vec::new(),
        }
    }

    /// Attaches output column names to the result.
    #[must_use]
    pub fn with_columns(mut self, columns: Vec<String>) -> Self {
        self.columns = columns;
        self
    }

    /// Attaches output column type OIDs to the result.
    #[must_use]
    pub fn with_column_types(mut self, column_types: Vec<u32>) -> Self {
        self.column_types = column_types;
        self
    }

    /// Returns the number of rows affected, parsed from the command tag.
    ///
    /// Falls back to the number of returned rows when the tag carries no
    /// count.
    #[must_use]
    pub fn row_count(&self) -> u64 {
        self.command_tag
            .split_whitespace()
            .next_back()
            .and_then(|word| word.parse::<u64>().ok())
            .unwrap_or(self.rows.len() as u64)
    }
}

/// An error reported by the SPI layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpiError {
    /// Five-character SQLSTATE code.
    pub sqlstate: String,
    /// Primary message text.
    pub message: String,
    /// Optional detail line.
    pub detail: Option<String>,
    /// Optional hint.
    pub hint: Option<String>,
}

impl SpiError {
    /// Creates an error with a SQLSTATE and a message.
    #[must_use]
    pub fn new(sqlstate: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            sqlstate: sqlstate.into(),
            message: message.into(),
            detail: None,
            hint: None,
        }
    }

    /// Sets the detail line.
    #[must_use]
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// Sets the hint.
    #[must_use]
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

impl fmt::Display for SpiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (SQLSTATE {})", self.message, self.sqlstate)
    }
}

impl std::error::Error for SpiError {}

impl From<SpiError> for PlpgsqlError {
    fn from(error: SpiError) -> Self {
        let mut converted = Self::new(error.sqlstate, error.message);
        converted.detail = error.detail.map(String::into_boxed_str);
        converted.hint = error.hint.map(String::into_boxed_str);
        converted
    }
}

impl From<PlpgsqlError> for SpiError {
    fn from(error: PlpgsqlError) -> Self {
        let mut converted = Self::new(error.sqlstate, error.message);
        converted.detail = error.detail.map(|detail| detail.into_string());
        converted.hint = error.hint.map(|hint| hint.into_string());
        converted
    }
}

/// An opaque marker for a savepoint opened before a PL/pgSQL block.
///
/// Implementations that do not support subtransactions can ignore it; the
/// default methods do exactly that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpiSavepoint(pub u64);

/// The interface PL/pgSQL uses to prepare and run SQL statements.
///
/// Implementations decide how much SQL they understand. The interpreter only
/// relies on the contract below: `prepare` validates and plans, `execute`
/// runs a plan with bound parameter values, and the savepoint hooks delimit
/// the effects of a block so that an exception handler can roll them back.
pub trait Spi {
    /// Prepares `sql`, declaring the type OIDs of any `$n` parameters.
    ///
    /// # Errors
    ///
    /// Returns a [`SpiError`] for syntax errors or unknown parameter types.
    fn prepare(&mut self, sql: &str, param_types: &[u32]) -> Result<SpiPlan, SpiError>;

    /// Runs a prepared plan with `params` bound to `$1`, `$2`, ...
    ///
    /// # Errors
    ///
    /// Returns a [`SpiError`] carrying the SQLSTATE of any SQL error.
    fn execute(&mut self, plan: &SpiPlan, params: &[Datum]) -> Result<SpiResult, SpiError>;

    /// Prepares and runs `sql` in one step.
    ///
    /// # Errors
    ///
    /// Returns a [`SpiError`] carrying the SQLSTATE of any SQL error.
    fn execute_dynamic(&mut self, sql: &str, params: &[Datum]) -> Result<SpiResult, SpiError> {
        let plan = self.prepare(sql, &[])?;
        self.execute(&plan, params)
    }

    /// Opens a savepoint covering the following statements.
    fn savepoint(&mut self) -> SpiSavepoint {
        SpiSavepoint(0)
    }

    /// Rolls back to `savepoint`, discarding later changes.
    fn rollback_to(&mut self, savepoint: SpiSavepoint) {
        let _ = savepoint;
    }

    /// Releases `savepoint`, keeping later changes.
    fn release(&mut self, savepoint: SpiSavepoint) {
        let _ = savepoint;
    }

    /// Commits the current transaction.
    ///
    /// PL/pgSQL procedures call this for `COMMIT`; functions never do. The
    /// default is a no-op so that simple SPI implementations keep working.
    ///
    /// # Errors
    ///
    /// Returns a [`SpiError`] when the transaction cannot be committed.
    fn commit(&mut self) -> Result<(), SpiError> {
        Ok(())
    }

    /// Rolls back the current transaction.
    ///
    /// PL/pgSQL procedures call this for `ROLLBACK`; functions never do. The
    /// default is a no-op so that simple SPI implementations keep working.
    ///
    /// # Errors
    ///
    /// Returns a [`SpiError`] when the transaction cannot be rolled back.
    fn rollback(&mut self) -> Result<(), SpiError> {
        Ok(())
    }
}
