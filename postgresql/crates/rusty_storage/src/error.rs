//! The error type shared by every storage subsystem.

use std::fmt;
use std::io;

/// Errors returned by page, relation-file and buffer-pool operations.
///
/// Storage code never panics on malformed on-disk input: every structural
/// problem is reported through one of these variants instead.
#[derive(Debug)]
pub enum StorageError {
    /// An operating-system I/O operation failed.
    Io(io::Error),
    /// A page header is structurally invalid (impossible bounds or ordering).
    InvalidPage,
    /// The operation needs more space than the page or file has.
    NoSpace,
    /// The stored data is internally inconsistent.
    Corrupt(String),
    /// Every buffer is pinned, so none can be evicted.
    OutOfBuffers,
    /// The write-ahead log rejected a record or a durability request.
    Wal(String),
    /// Crash recovery could not replay the log or rebuild the expected state.
    Recovery(String),
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::InvalidPage => f.write_str("invalid page header"),
            Self::NoSpace => f.write_str("not enough free space"),
            Self::Corrupt(message) => write!(f, "corrupt storage data: {message}"),
            Self::OutOfBuffers => f.write_str("no buffer available: every buffer is pinned"),
            Self::Wal(message) => write!(f, "write-ahead log error: {message}"),
            Self::Recovery(message) => write!(f, "recovery error: {message}"),
        }
    }
}

impl std::error::Error for StorageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for StorageError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

#[cfg(test)]
mod tests {
    use super::StorageError;
    use std::error::Error;

    #[test]
    fn io_errors_carry_their_source() {
        let err = StorageError::from(std::io::Error::other("disk on fire"));
        assert!(err.to_string().contains("disk on fire"));
        assert!(err.source().is_some());
    }

    #[test]
    fn non_io_errors_have_no_source_and_display() {
        for err in [
            StorageError::InvalidPage,
            StorageError::NoSpace,
            StorageError::Corrupt("bad".into()),
            StorageError::OutOfBuffers,
            StorageError::Wal("record rejected".into()),
            StorageError::Recovery("redo failed".into()),
        ] {
            assert!(err.source().is_none());
            assert!(!err.to_string().is_empty());
        }
    }

    #[test]
    fn wal_and_recovery_errors_have_distinct_messages() {
        let wal = StorageError::Wal("flush failed".into());
        let recovery = StorageError::Recovery("redo failed".into());
        assert!(wal.to_string().contains("flush failed"));
        assert!(recovery.to_string().contains("redo failed"));
        assert_ne!(wal.to_string(), recovery.to_string());
    }
}
