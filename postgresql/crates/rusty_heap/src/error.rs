//! The error type shared by every heap subsystem.

use std::fmt;
use std::io;

use rusty_mvcc::MvccError;
use rusty_storage::StorageError;
use rusty_wal::WalError;

/// Errors returned by tuple codecs, page helpers and the heap table access
/// method.
///
/// Malformed on-disk input is always reported through a variant here; heap
/// code never panics on corrupt data.
#[derive(Debug)]
pub enum HeapError {
    /// A page, relation file or buffer pool operation failed.
    Storage(StorageError),
    /// MVCC bookkeeping (a transaction id, snapshot or commit log lookup)
    /// failed.
    Mvcc(MvccError),
    /// Writing a WAL record failed.
    Wal(WalError),
    /// Stored heap data is internally inconsistent.
    Corrupt(String),
    /// A tuple, value or relation is larger than the implementation allows.
    TooLarge,
    /// A value carries a type OID the tuple codec cannot encode or decode.
    UnsupportedType(u32),
    /// An operating-system I/O operation failed outside the storage layer.
    Io(io::Error),
}

impl fmt::Display for HeapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(err) => write!(f, "heap storage error: {err}"),
            Self::Mvcc(err) => write!(f, "heap MVCC error: {err}"),
            Self::Wal(err) => write!(f, "heap WAL error: {err}"),
            Self::Corrupt(message) => write!(f, "corrupt heap data: {message}"),
            Self::TooLarge => f.write_str("heap object is too large"),
            Self::UnsupportedType(oid) => write!(f, "unsupported attribute type OID {oid}"),
            Self::Io(err) => write!(f, "heap I/O error: {err}"),
        }
    }
}

impl std::error::Error for HeapError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(err) => Some(err),
            Self::Mvcc(err) => Some(err),
            Self::Wal(err) => Some(err),
            Self::Io(err) => Some(err),
            Self::Corrupt(_) | Self::TooLarge | Self::UnsupportedType(_) => None,
        }
    }
}

impl From<StorageError> for HeapError {
    fn from(err: StorageError) -> Self {
        Self::Storage(err)
    }
}

impl From<MvccError> for HeapError {
    fn from(err: MvccError) -> Self {
        Self::Mvcc(err)
    }
}

impl From<WalError> for HeapError {
    fn from(err: WalError) -> Self {
        Self::Wal(err)
    }
}

impl From<io::Error> for HeapError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

#[cfg(test)]
mod tests {
    use super::HeapError;
    use std::error::Error;

    #[test]
    fn display_messages_are_descriptive() {
        assert!(
            HeapError::Corrupt("bad tuple".into())
                .to_string()
                .contains("bad tuple")
        );
        assert!(HeapError::TooLarge.to_string().contains("too large"));
        assert!(
            HeapError::UnsupportedType(1234)
                .to_string()
                .contains("1234")
        );
    }

    #[test]
    fn io_errors_carry_their_source() {
        let err = HeapError::from(std::io::Error::other("disk on fire"));
        assert!(err.to_string().contains("disk on fire"));
        assert!(err.source().is_some());
    }

    #[test]
    fn non_io_errors_have_no_source() {
        for err in [HeapError::TooLarge, HeapError::UnsupportedType(0)] {
            assert!(err.source().is_none());
            assert!(!err.to_string().is_empty());
        }
    }

    #[test]
    fn storage_errors_are_converted() {
        let err = HeapError::from(rusty_storage::StorageError::NoSpace);
        assert!(matches!(err, HeapError::Storage(_)));
        assert!(err.to_string().contains("space"));
    }
}
