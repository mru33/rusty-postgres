//! The error type shared by the SPI bridge.

use std::fmt;
use std::io;

use rusty_catalog::CatalogError;
use rusty_exec::ExecError;
use rusty_heap::HeapError;
use rusty_mvcc::MvccError;
use rusty_planner::PlannerError;
use rusty_plpgsql::{PlpgsqlError, SpiError};

/// An error raised while preparing or running a statement through the SPI
/// bridge.
///
/// Every variant maps to a PostgreSQL SQLSTATE through
/// [`SpiBridgeError::sqlstate`], so a PL/pgSQL exception handler can match on
/// the same codes it knows from PostgreSQL.
#[derive(Debug)]
pub enum SpiBridgeError {
    /// The SQL text could not be parsed.
    Parse {
        /// Parser message.
        message: String,
        /// 1-based byte position of the problem.
        position: usize,
    },
    /// Name resolution or planning failed.
    Planner(PlannerError),
    /// The executor could not compile or run the plan.
    Execution(ExecError),
    /// A heap operation failed.
    Heap(HeapError),
    /// A catalog lookup or update failed.
    Catalog(CatalogError),
    /// An MVCC bookkeeping operation failed.
    Mvcc(MvccError),
    /// A filesystem operation failed.
    Io(io::Error),
    /// A bound parameter does not match its declared type.
    Parameter {
        /// 1-based parameter number.
        number: u32,
        /// Explanation of the mismatch.
        message: String,
    },
    /// The number of supplied parameters does not match the statement.
    Arity {
        /// Number of parameters the statement declares.
        expected: usize,
        /// Number of parameters supplied.
        actual: usize,
    },
    /// The statement or feature is not supported by the bridge.
    Unsupported(String),
    /// A SQL statement failed with a specific PostgreSQL condition.
    Sql {
        /// Five-character SQLSTATE code.
        sqlstate: String,
        /// Primary message text.
        message: String,
    },
    /// A memory budget was exhausted.
    OutOfMemory {
        /// Bytes requested by the failed allocation.
        requested: usize,
        /// Configured budget, when one was set.
        limit: Option<usize>,
    },
    /// Internal state was inconsistent.
    Internal(String),
    /// PL/pgSQL compilation or execution failed.
    Plpgsql(PlpgsqlError),
}

impl SpiBridgeError {
    /// Returns the PostgreSQL SQLSTATE code for this error.
    #[must_use]
    pub fn sqlstate(&self) -> &str {
        match self {
            Self::Parse { .. } => "42601",
            Self::Planner(error) => error.code(),
            Self::Execution(error) => error.sqlstate(),
            Self::Heap(error) => heap_sqlstate(error),
            Self::Catalog(error) => match error {
                CatalogError::NotFound(_) => "42704",
                CatalogError::Duplicate(_) => "42710",
                CatalogError::InvalidName(_) => "42602",
                CatalogError::PermissionDenied(_) => "42501",
                CatalogError::OutOfOids => "54000",
                CatalogError::Corrupt(_) => "XX000",
                CatalogError::Blocked { .. } => "2BP01",
                CatalogError::DependencyCycle(_) => "2BP01",
                CatalogError::Storage(_) => "58030",
                CatalogError::InvalidOperation(_) => "0A000",
            },
            Self::Mvcc(_) => "XX000",
            Self::Io(_) => "58030",
            Self::Parameter { .. } => "42804",
            Self::Arity { .. } => "42P02",
            Self::Unsupported(_) => "0A000",
            Self::Sql { sqlstate, .. } => sqlstate,
            Self::OutOfMemory { .. } => "53200",
            Self::Internal(_) => "XX000",
            Self::Plpgsql(error) => &error.sqlstate,
        }
    }

    /// Returns the primary message text.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Parse { message, .. } => message.clone(),
            Self::Planner(error) => error.to_string(),
            Self::Execution(error) => error.to_string(),
            Self::Heap(error) => error.to_string(),
            Self::Catalog(error) => error.to_string(),
            Self::Mvcc(error) => error.to_string(),
            Self::Io(error) => error.to_string(),
            Self::Parameter { number, message } => {
                format!("parameter ${number} {message}")
            }
            Self::Arity { expected, actual } => format!(
                "wrong number of parameters specified for query: expected {expected}, got {actual}"
            ),
            Self::Unsupported(message) | Self::Internal(message) => message.clone(),
            Self::Sql { message, .. } => message.clone(),
            Self::OutOfMemory { requested, limit } => match limit {
                Some(limit) => format!(
                    "out of memory: requested {requested} bytes for portal rows, limit {limit}"
                ),
                None => format!("out of memory: requested {requested} bytes for portal rows"),
            },
            Self::Plpgsql(error) => error.message.clone(),
        }
    }

    /// Returns the detail line, when the underlying error has one.
    #[must_use]
    pub fn detail(&self) -> Option<String> {
        match self {
            Self::Plpgsql(error) => error.detail.as_ref().map(|detail| detail.to_string()),
            _ => None,
        }
    }

    /// Returns the hint, when the underlying error has one.
    #[must_use]
    pub fn hint(&self) -> Option<String> {
        match self {
            Self::Plpgsql(error) => error.hint.as_ref().map(|hint| hint.to_string()),
            _ => None,
        }
    }

    /// Converts this error into the SPI error type PL/pgSQL consumes.
    #[must_use]
    pub fn into_spi_error(self) -> SpiError {
        let mut error = SpiError::new(self.sqlstate().to_owned(), self.message());
        error.detail = self.detail();
        error.hint = self.hint();
        error
    }
}

impl fmt::Display for SpiBridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (SQLSTATE {})", self.message(), self.sqlstate())
    }
}

impl std::error::Error for SpiBridgeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Planner(error) => Some(error),
            Self::Execution(error) => Some(error),
            Self::Heap(error) => Some(error),
            Self::Catalog(error) => Some(error),
            Self::Mvcc(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::Plpgsql(error) => Some(error),
            _ => None,
        }
    }
}

/// Maps a heap error to the SQLSTATE of its underlying condition.
fn heap_sqlstate(error: &HeapError) -> &'static str {
    match error {
        HeapError::Mvcc(_) | HeapError::Corrupt(_) => "XX000",
        HeapError::TooLarge => "54000",
        HeapError::UnsupportedType(_) => "0A000",
        HeapError::Storage(_) | HeapError::Wal(_) | HeapError::Io(_) => "58030",
    }
}

impl From<PlannerError> for SpiBridgeError {
    fn from(error: PlannerError) -> Self {
        Self::Planner(error)
    }
}

impl From<ExecError> for SpiBridgeError {
    fn from(error: ExecError) -> Self {
        Self::Execution(error)
    }
}

impl From<HeapError> for SpiBridgeError {
    fn from(error: HeapError) -> Self {
        Self::Heap(error)
    }
}

impl From<CatalogError> for SpiBridgeError {
    fn from(error: CatalogError) -> Self {
        Self::Catalog(error)
    }
}

impl From<MvccError> for SpiBridgeError {
    fn from(error: MvccError) -> Self {
        Self::Mvcc(error)
    }
}

impl From<io::Error> for SpiBridgeError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<PlpgsqlError> for SpiBridgeError {
    fn from(error: PlpgsqlError) -> Self {
        Self::Plpgsql(error)
    }
}

impl From<SpiError> for SpiBridgeError {
    fn from(error: SpiError) -> Self {
        Self::Plpgsql(PlpgsqlError::from(error))
    }
}

impl From<SpiBridgeError> for SpiError {
    fn from(error: SpiBridgeError) -> Self {
        error.into_spi_error()
    }
}
