//! The executor's error type.

use std::error::Error;
use std::fmt;
use std::io;

use rusty_funcs::FuncError;

/// An error raised while compiling or running a plan.
#[derive(Debug)]
pub enum ExecError {
    /// The plan is malformed or cannot be compiled (a missing relation, an
    /// unresolvable column, a schema that does not match its children, ...).
    Plan(String),
    /// A value does not have the type the operator expected.
    Type(String),
    /// A function, operator or cast failed.
    Function(FuncError),
    /// A batch violated the column/length invariants, or an expression
    /// referenced a column the batch does not have.
    InvalidBatch(String),
    /// A memory budget was exceeded.
    ///
    /// The executor returns this instead of aborting so a query can be failed
    /// cleanly and the session kept alive.
    OutOfMemory {
        /// Bytes the failing reservation asked for.
        requested: usize,
        /// Bytes already accounted in the operator's context.
        used: usize,
        /// The configured budget, when one was set.
        limit: Option<usize>,
    },
    /// The feature is recognized but not supported by the executor.
    Unsupported(String),
    /// The query was cancelled through the executor's cancel flag.
    Cancelled,
    /// A `NOWAIT` lock request conflicted with an existing holder.
    LockNotAvailable(String),
    /// A lock wait would deadlock.
    Deadlock(String),
    /// A statement would affect the same row more than once.
    CardinalityViolation(String),
    /// An underlying storage or I/O operation failed.
    Io(io::Error),
}

impl ExecError {
    /// Returns the PostgreSQL SQLSTATE code associated with this error.
    ///
    /// Function errors keep their own code; executor errors use the closest
    /// PostgreSQL condition (`XX000` for internal plan errors, `22000` for
    /// data/type errors, `53200` for out of memory and `0A000` for unsupported
    /// features).
    #[must_use]
    pub fn sqlstate(&self) -> &'static str {
        match self {
            Self::Plan(_) | Self::InvalidBatch(_) => "XX000",
            Self::Type(_) => "22000",
            Self::Function(error) => error.sqlstate(),
            Self::OutOfMemory { .. } => "53200",
            Self::Unsupported(_) => "0A000",
            Self::Cancelled => "57014",
            Self::LockNotAvailable(_) => "55P03",
            Self::Deadlock(_) => "40P01",
            Self::CardinalityViolation(_) => "21000",
            Self::Io(_) => "58030",
        }
    }
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plan(message) => write!(f, "plan error: {message}"),
            Self::Type(message) => write!(f, "type error: {message}"),
            Self::Function(error) => write!(f, "{error}"),
            Self::InvalidBatch(message) => write!(f, "invalid batch: {message}"),
            Self::OutOfMemory {
                requested,
                used,
                limit,
            } => match limit {
                Some(limit) => write!(
                    f,
                    "out of memory: requested {requested} bytes, {used} used, limit {limit}"
                ),
                None => write!(f, "out of memory: requested {requested} bytes, {used} used"),
            },
            Self::Unsupported(message) => write!(f, "unsupported: {message}"),
            Self::Cancelled => write!(f, "canceling statement due to user request"),
            Self::LockNotAvailable(message) => write!(f, "could not obtain lock: {message}"),
            Self::Deadlock(message) => write!(f, "deadlock detected: {message}"),
            Self::CardinalityViolation(message) => f.write_str(message),
            Self::Io(error) => write!(f, "i/o error: {error}"),
        }
    }
}

impl Error for ExecError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Function(error) => Some(error),
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<FuncError> for ExecError {
    fn from(error: FuncError) -> Self {
        Self::Function(error)
    }
}

impl From<io::Error> for ExecError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusty_mem::MemoryError> for ExecError {
    fn from(error: rusty_mem::MemoryError) -> Self {
        match error {
            rusty_mem::MemoryError::LimitExceeded {
                requested,
                used,
                limit,
            } => Self::OutOfMemory {
                requested,
                used,
                limit: Some(limit),
            },
            rusty_mem::MemoryError::OutOfMemory { requested } => Self::OutOfMemory {
                requested,
                used: 0,
                limit: None,
            },
            other => Self::Plan(format!("memory accounting failed: {other}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ExecError;
    use rusty_funcs::FuncError;

    #[test]
    fn display_and_sqlstate() {
        let error = ExecError::Plan("missing relation".into());
        assert_eq!(error.sqlstate(), "XX000");
        assert!(error.to_string().contains("missing relation"));

        let oom = ExecError::OutOfMemory {
            requested: 8,
            used: 4,
            limit: Some(16),
        };
        assert_eq!(oom.sqlstate(), "53200");
        assert!(oom.to_string().contains("limit 16"));

        let function = ExecError::Function(FuncError::DivisionByZero);
        assert_eq!(function.sqlstate(), "22012");
        assert_eq!(function.to_string(), "division by zero");
    }
}
