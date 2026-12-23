//! Errors raised by transaction control, locking, serializable conflict
//! detection and two-phase commit.
//!
//! Each variant maps to the SQLSTATE and message text PostgreSQL reports, so
//! the server can forward them without translation.

use std::fmt;
use std::io;

/// A transaction-layer failure.
#[derive(Debug)]
pub enum TxnError {
    /// A wait-for cycle was detected. `detail` is PostgreSQL's multi-line
    /// `DETAIL` text.
    Deadlock {
        /// The `DETAIL` line describing the cycle.
        detail: String,
    },
    /// `lock_timeout` expired while waiting.
    LockTimeout,
    /// `statement_timeout` expired.
    StatementTimeout,
    /// The backend was cancelled.
    Cancelled,
    /// A serializable transaction could not be serialized.
    Serialization {
        /// Whether replaying the transaction may succeed.
        can_retry: bool,
        /// Why the transaction was chosen.
        reason: &'static str,
    },
    /// `NOWAIT` was requested and the lock is held elsewhere.
    LockNotAvailable {
        /// Human-readable description of the lock, such as
        /// `relation "t"`.
        resource: String,
    },
    /// `SKIP LOCKED` skipped a locked row.
    Skipped,
    /// A prepared transaction with this GID already exists.
    DuplicateGid(String),
    /// No prepared transaction has this GID.
    UnknownGid(String),
    /// The command needs an open transaction block.
    NoTransaction(&'static str),
    /// A savepoint name does not exist.
    SavepointNotFound(String),
    /// Two-phase state could not be read or written.
    Io(io::Error),
    /// Persisted transaction state is malformed.
    Corrupt(String),
}

impl TxnError {
    /// The SQLSTATE code PostgreSQL reports for this error.
    #[must_use]
    pub fn sqlstate(&self) -> &'static str {
        match self {
            Self::Deadlock { .. } => "40P01",
            Self::LockTimeout | Self::LockNotAvailable { .. } => "55P03",
            Self::StatementTimeout | Self::Cancelled => "57014",
            Self::Serialization { .. } => "40001",
            Self::Skipped => "00000",
            Self::DuplicateGid(_) => "42710",
            Self::UnknownGid(_) => "42704",
            Self::NoTransaction(_) => "25P01",
            Self::SavepointNotFound(_) => "3B001",
            Self::Io(_) | Self::Corrupt(_) => "XX000",
        }
    }

    /// The primary message.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Deadlock { .. } => "deadlock detected".to_owned(),
            Self::LockTimeout => "canceling statement due to lock timeout".to_owned(),
            Self::StatementTimeout => "canceling statement due to statement timeout".to_owned(),
            Self::Cancelled => "canceling statement due to user request".to_owned(),
            Self::Serialization { .. } => {
                "could not serialize access due to read/write dependencies among transactions"
                    .to_owned()
            }
            Self::LockNotAvailable { resource } => format!("could not obtain lock on {resource}"),
            Self::Skipped => "lock was skipped".to_owned(),
            Self::DuplicateGid(gid) => {
                format!("transaction identifier \"{gid}\" is already in use")
            }
            Self::UnknownGid(gid) => {
                format!("prepared transaction with identifier \"{gid}\" does not exist")
            }
            Self::NoTransaction(command) => {
                format!("{command} can only be used in transaction blocks")
            }
            Self::SavepointNotFound(name) => format!("savepoint \"{name}\" does not exist"),
            Self::Io(error) => error.to_string(),
            Self::Corrupt(reason) => format!("transaction state is corrupt: {reason}"),
        }
    }

    /// The `DETAIL` field, if any.
    #[must_use]
    pub fn detail(&self) -> Option<String> {
        match self {
            Self::Deadlock { detail } => Some(detail.clone()),
            Self::Serialization { can_retry, reason } => Some(format!(
                "Reason code: {reason}, during {} attempt.",
                if *can_retry { "read" } else { "commit" }
            )),
            _ => None,
        }
    }

    /// The `HINT` field, if any.
    #[must_use]
    pub fn hint(&self) -> Option<String> {
        match self {
            Self::Deadlock { .. } => Some("See server log for query details.".to_owned()),
            Self::Serialization { .. } => {
                Some("The transaction might succeed if retried.".to_owned())
            }
            _ => None,
        }
    }
}

impl fmt::Display for TxnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for TxnError {}

impl From<io::Error> for TxnError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusty_mvcc::MvccError> for TxnError {
    fn from(error: rusty_mvcc::MvccError) -> Self {
        match error {
            rusty_mvcc::MvccError::Io(error) => Self::Io(error),
            other => Self::Corrupt(other.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TxnError;

    #[test]
    fn postgres_messages_and_codes() {
        let deadlock = TxnError::Deadlock {
            detail: "Process 1 waits for AccessExclusiveLock on relation 2; blocked by process 3."
                .to_owned(),
        };
        assert_eq!(deadlock.sqlstate(), "40P01");
        assert_eq!(deadlock.message(), "deadlock detected");
        assert_eq!(
            deadlock.hint().as_deref(),
            Some("See server log for query details.")
        );

        let serialization = TxnError::Serialization {
            can_retry: false,
            reason: "Canceled on identification as a pivot",
        };
        assert_eq!(serialization.sqlstate(), "40001");
        assert!(
            serialization
                .message()
                .starts_with("could not serialize access")
        );
        assert!(
            serialization
                .detail()
                .expect("reason code")
                .contains("Canceled on identification as a pivot")
        );

        assert_eq!(TxnError::LockTimeout.sqlstate(), "55P03");
        assert_eq!(
            TxnError::LockTimeout.message(),
            "canceling statement due to lock timeout"
        );
        assert_eq!(TxnError::StatementTimeout.sqlstate(), "57014");
        assert_eq!(TxnError::Cancelled.sqlstate(), "57014");
        assert_eq!(
            TxnError::UnknownGid("g".to_owned()).message(),
            "prepared transaction with identifier \"g\" does not exist"
        );
        assert_eq!(TxnError::DuplicateGid("g".to_owned()).sqlstate(), "42710");
        assert_eq!(
            TxnError::NoTransaction("PREPARE TRANSACTION").sqlstate(),
            "25P01"
        );
    }
}
