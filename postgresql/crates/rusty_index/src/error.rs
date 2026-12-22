//! The error type returned by index operations.

use std::fmt;

use rusty_storage::StorageError;

/// Errors returned by [`BTreeIndex`](crate::BTreeIndex) operations.
///
/// On-disk problems are never turned into panics: a malformed page becomes
/// [`IndexError::Corrupt`] and an operating-system failure becomes
/// [`IndexError::Storage`].
#[derive(Debug)]
pub enum IndexError {
    /// An underlying storage operation failed.
    Storage(StorageError),
    /// The index file is internally inconsistent.
    Corrupt(String),
    /// A duplicate entry was supplied where the index forbids one.
    Duplicate,
    /// The entry to delete or update does not exist.
    NotFound,
    /// A key is larger than [`MAX_KEY_SIZE`](crate::MAX_KEY_SIZE).
    KeyTooLarge {
        /// Length of the rejected key in bytes.
        len: usize,
        /// Maximum accepted key length in bytes.
        max: usize,
    },
    /// The access method cannot perform the requested operation.
    Unsupported(String),
}

impl fmt::Display for IndexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(err) => write!(f, "index storage error: {err}"),
            Self::Corrupt(message) => write!(f, "corrupt index: {message}"),
            Self::Duplicate => f.write_str("duplicate key in unique index"),
            Self::NotFound => f.write_str("index entry not found"),
            Self::KeyTooLarge { len, max } => {
                write!(f, "index key of {len} bytes exceeds the {max}-byte limit")
            }
            Self::Unsupported(message) => {
                write!(f, "unsupported index operation: {message}")
            }
        }
    }
}

impl std::error::Error for IndexError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(err) => Some(err),
            _ => None,
        }
    }
}

impl From<StorageError> for IndexError {
    fn from(err: StorageError) -> Self {
        Self::Storage(err)
    }
}

#[cfg(test)]
mod tests {
    use super::IndexError;
    use rusty_storage::StorageError;
    use std::error::Error;

    #[test]
    fn storage_errors_keep_their_source() {
        let err = IndexError::from(StorageError::NoSpace);
        assert!(err.to_string().contains("storage"));
        assert!(err.source().is_some());
    }

    #[test]
    fn non_storage_errors_display_without_source() {
        for err in [
            IndexError::Corrupt("bad page".into()),
            IndexError::Duplicate,
            IndexError::NotFound,
            IndexError::KeyTooLarge { len: 9, max: 8 },
            IndexError::Unsupported("no deletion".into()),
        ] {
            assert!(err.source().is_none());
            assert!(!err.to_string().is_empty());
        }
    }
}
