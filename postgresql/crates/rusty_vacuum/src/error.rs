//! The error type shared by vacuum, autovacuum and bloat estimation.

use std::fmt;
use std::io;

use rusty_heap::HeapError;
use rusty_index::IndexError;
use rusty_mvcc::MvccError;
use rusty_storage::StorageError;
use rusty_wal::WalError;

/// Errors returned by the vacuum driver, autovacuum and the index vacuum hook.
///
/// Every failure of a lower layer is wrapped instead of being turned into a
/// panic, so a corrupt heap page or a failing index operation is reported to
/// the caller with its original cause.
#[derive(Debug)]
pub enum VacuumError {
    /// A heap page, tuple or relation operation failed.
    Heap(HeapError),
    /// MVCC bookkeeping (transaction id, snapshot or commit log) failed.
    Mvcc(MvccError),
    /// Low-level storage I/O failed.
    Storage(StorageError),
    /// A write-ahead log operation failed.
    Wal(WalError),
    /// An index access method failed.
    Index(IndexError),
    /// A vacuum or autovacuum setting is invalid.
    Config(String),
}

impl fmt::Display for VacuumError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Heap(err) => write!(f, "vacuum heap error: {err}"),
            Self::Mvcc(err) => write!(f, "vacuum MVCC error: {err}"),
            Self::Storage(err) => write!(f, "vacuum storage error: {err}"),
            Self::Wal(err) => write!(f, "vacuum WAL error: {err}"),
            Self::Index(err) => write!(f, "vacuum index error: {err}"),
            Self::Config(message) => write!(f, "invalid vacuum configuration: {message}"),
        }
    }
}

impl std::error::Error for VacuumError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Heap(err) => Some(err),
            Self::Mvcc(err) => Some(err),
            Self::Storage(err) => Some(err),
            Self::Wal(err) => Some(err),
            Self::Index(err) => Some(err),
            Self::Config(_) => None,
        }
    }
}

impl From<HeapError> for VacuumError {
    fn from(err: HeapError) -> Self {
        Self::Heap(err)
    }
}

impl From<MvccError> for VacuumError {
    fn from(err: MvccError) -> Self {
        Self::Mvcc(err)
    }
}

impl From<StorageError> for VacuumError {
    fn from(err: StorageError) -> Self {
        Self::Storage(err)
    }
}

impl From<WalError> for VacuumError {
    fn from(err: WalError) -> Self {
        Self::Wal(err)
    }
}

impl From<IndexError> for VacuumError {
    fn from(err: IndexError) -> Self {
        Self::Index(err)
    }
}

impl From<io::Error> for VacuumError {
    fn from(err: io::Error) -> Self {
        Self::Storage(StorageError::Io(err))
    }
}

#[cfg(test)]
mod tests {
    use super::VacuumError;
    use rusty_heap::HeapError;
    use rusty_index::IndexError;
    use rusty_mvcc::{MvccError, TransactionId};
    use rusty_storage::StorageError;
    use rusty_wal::WalError;
    use std::error::Error;

    #[test]
    fn every_variant_displays_a_contextual_message() {
        let errors = [
            VacuumError::Heap(HeapError::TooLarge),
            VacuumError::Mvcc(MvccError::Wrap),
            VacuumError::Storage(StorageError::NoSpace),
            VacuumError::Wal(WalError::Corrupt("bad record".into())),
            VacuumError::Index(IndexError::Unsupported("gin".into())),
            VacuumError::Config("max_workers must be positive".into()),
        ];
        for error in errors {
            let message = error.to_string();
            assert!(message.starts_with("vacuum") || message.starts_with("invalid"));
            assert!(!message.is_empty());
        }
    }

    #[test]
    fn wrapped_errors_expose_their_source() {
        let heap = VacuumError::from(HeapError::TooLarge);
        assert!(heap.source().is_some());
        let mvcc = VacuumError::from(MvccError::InvalidXid(TransactionId::from_u32(7)));
        assert!(mvcc.source().is_some());
        let storage = VacuumError::from(StorageError::NoSpace);
        assert!(storage.source().is_some());
        let index = VacuumError::from(IndexError::Duplicate);
        assert!(index.source().is_some());
        let wal = VacuumError::from(WalError::Corrupt("truncated".into()));
        assert!(wal.source().is_some());
        let config = VacuumError::Config("bad".into());
        assert!(config.source().is_none());
    }

    #[test]
    fn io_errors_become_storage_errors() {
        let err = VacuumError::from(std::io::Error::other("disk on fire"));
        assert!(matches!(err, VacuumError::Storage(_)));
        assert!(err.to_string().contains("disk on fire"));
    }
}
