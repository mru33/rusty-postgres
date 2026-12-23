//! The error type shared by every MVCC subsystem.

use std::fmt;
use std::io;

use rusty_storage::StorageError;

use crate::xid::TransactionId;

/// Errors returned by transaction, snapshot, commit-log and visibility code.
#[derive(Debug)]
pub enum MvccError {
    /// A transaction id is invalid for the requested operation (for example an
    /// id below the commit log's truncation floor).
    InvalidXid(TransactionId),
    /// A transaction id operation would wrap around.
    Wrap,
    /// An operating-system or storage I/O operation failed.
    Io(io::Error),
    /// Stored MVCC data is internally inconsistent.
    Corrupt(String),
    /// A snapshot or multixact structure exceeded its capacity.
    SubXidOverflow,
    /// A prepared transaction with this GID already exists (SQLSTATE 42710).
    DuplicateGid(String),
    /// The operation is not allowed in the transaction's current state
    /// (SQLSTATE 25001).
    InvalidTransactionState(String),
    /// The requested operation is recognised but not supported.
    Unsupported(String),
}

impl fmt::Display for MvccError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidXid(xid) => write!(f, "invalid transaction id {xid}"),
            Self::Wrap => f.write_str("transaction id wraparound"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Corrupt(message) => write!(f, "corrupt MVCC data: {message}"),
            Self::SubXidOverflow => f.write_str("too many subtransaction ids in snapshot"),
            Self::DuplicateGid(gid) => {
                write!(
                    f,
                    "prepared transaction \"{gid}\" already exists (SQLSTATE 42710)"
                )
            }
            Self::InvalidTransactionState(message) => {
                write!(f, "invalid transaction state: {message} (SQLSTATE 25001)")
            }
            Self::Unsupported(message) => write!(f, "unsupported MVCC operation: {message}"),
        }
    }
}

impl std::error::Error for MvccError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for MvccError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StorageError> for MvccError {
    fn from(err: StorageError) -> Self {
        match err {
            StorageError::Io(err) => Self::Io(err),
            StorageError::Corrupt(message) => Self::Corrupt(message),
            StorageError::InvalidPage => Self::Corrupt("invalid storage page".into()),
            StorageError::NoSpace => Self::Corrupt("not enough space in commit log page".into()),
            StorageError::OutOfBuffers => {
                Self::Unsupported("commit log requires an unavailable buffer".into())
            }
            StorageError::Wal(message) => Self::Corrupt(format!("WAL error: {message}")),
            StorageError::Recovery(message) => Self::Corrupt(format!("recovery error: {message}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::MvccError;
    use crate::xid::TransactionId;
    use rusty_storage::StorageError;
    use std::error::Error;

    #[test]
    fn display_messages_are_descriptive() {
        assert_eq!(
            MvccError::InvalidXid(TransactionId::from_u32(7)).to_string(),
            "invalid transaction id 7"
        );
        assert_eq!(MvccError::Wrap.to_string(), "transaction id wraparound");
        assert_eq!(
            MvccError::SubXidOverflow.to_string(),
            "too many subtransaction ids in snapshot"
        );
        assert!(
            MvccError::Unsupported("multixact".into())
                .to_string()
                .contains("multixact")
        );
        assert!(
            MvccError::Corrupt("bad page".into())
                .to_string()
                .contains("bad page")
        );
    }

    #[test]
    fn io_errors_carry_their_source() {
        let err = MvccError::from(std::io::Error::other("disk on fire"));
        assert!(err.to_string().contains("disk on fire"));
        assert!(err.source().is_some());
    }

    #[test]
    fn storage_errors_are_converted() {
        let io = MvccError::from(StorageError::Io(std::io::Error::other("boom")));
        assert!(matches!(io, MvccError::Io(_)));
        let corrupt = MvccError::from(StorageError::Corrupt("bad".into()));
        assert!(matches!(corrupt, MvccError::Corrupt(_)));
        assert!(matches!(
            MvccError::from(StorageError::InvalidPage),
            MvccError::Corrupt(_)
        ));
    }
}
