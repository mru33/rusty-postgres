//! The error type shared by every catalog operation.

use std::error::Error;
use std::fmt;

/// Errors returned by the in-memory catalog, bootstrap code and durable
/// catalog store.
///
/// The catalog never panics on bad user input. Unknown objects, duplicate
/// definitions, invalid identifiers, exhausted OID space, malformed stored rows
/// and failed storage operations are all reported through this enum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogError {
    /// The requested object does not exist.
    ///
    /// The payload names the object, for example `namespace "app"` or
    /// `column "id" of relation "users"`.
    NotFound(String),
    /// An object with the same OID or name already exists.
    ///
    /// The payload describes the collision.
    Duplicate(String),
    /// An identifier is empty, contains a NUL byte, or is otherwise invalid.
    InvalidName(String),
    /// The current role is not allowed to perform the operation.
    PermissionDenied(String),
    /// Every OID in the allocation range has been used.
    OutOfOids,
    /// The requested operation is not valid for the given object or payload.
    InvalidOperation(String),
    /// Stored catalog data is internally inconsistent.
    ///
    /// This covers a bad header checksum, a row that cannot be decoded, and a
    /// heap page whose tuple payload fails validation.
    Corrupt(String),
    /// A filesystem, heap, storage or MVCC operation failed.
    ///
    /// The underlying error is rendered into the payload because catalog
    /// errors are cloneable and comparable.
    Storage(String),
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(what) => write!(f, "catalog object not found: {what}"),
            Self::Duplicate(what) => write!(f, "catalog object already exists: {what}"),
            Self::InvalidName(what) => write!(f, "invalid identifier: {what}"),
            Self::PermissionDenied(what) => write!(f, "permission denied: {what}"),
            Self::OutOfOids => f.write_str("OID count exceeded"),
            Self::InvalidOperation(what) => write!(f, "invalid catalog operation: {what}"),
            Self::Corrupt(what) => write!(f, "corrupt catalog data: {what}"),
            Self::Storage(what) => write!(f, "catalog storage error: {what}"),
        }
    }
}

impl Error for CatalogError {}

impl From<rusty_heap::HeapError> for CatalogError {
    fn from(err: rusty_heap::HeapError) -> Self {
        match err {
            rusty_heap::HeapError::Corrupt(message) => Self::Corrupt(message),
            other => Self::Storage(other.to_string()),
        }
    }
}

impl From<rusty_mvcc::MvccError> for CatalogError {
    fn from(err: rusty_mvcc::MvccError) -> Self {
        match err {
            rusty_mvcc::MvccError::Corrupt(message) => Self::Corrupt(message),
            other => Self::Storage(other.to_string()),
        }
    }
}

impl From<rusty_storage::StorageError> for CatalogError {
    fn from(err: rusty_storage::StorageError) -> Self {
        match err {
            rusty_storage::StorageError::Corrupt(message) => Self::Corrupt(message),
            other => Self::Storage(other.to_string()),
        }
    }
}

impl From<std::io::Error> for CatalogError {
    fn from(err: std::io::Error) -> Self {
        Self::Storage(err.to_string())
    }
}

impl From<rusty_index::IndexError> for CatalogError {
    fn from(err: rusty_index::IndexError) -> Self {
        match err {
            rusty_index::IndexError::Corrupt(message) => Self::Corrupt(message),
            rusty_index::IndexError::Duplicate => {
                Self::Duplicate("duplicate key in a system index".into())
            }
            other => Self::Storage(other.to_string()),
        }
    }
}

impl From<rusty_wal::WalError> for CatalogError {
    fn from(err: rusty_wal::WalError) -> Self {
        match err {
            rusty_wal::WalError::Corrupt(message) => Self::Corrupt(message),
            other => Self::Storage(other.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::CatalogError;
    use std::error::Error;

    #[test]
    fn display_covers_every_variant() {
        assert_eq!(
            CatalogError::NotFound("relation \"x\"".into()).to_string(),
            "catalog object not found: relation \"x\""
        );
        assert_eq!(
            CatalogError::Duplicate("namespace \"public\"".into()).to_string(),
            "catalog object already exists: namespace \"public\""
        );
        assert_eq!(
            CatalogError::InvalidName("empty".into()).to_string(),
            "invalid identifier: empty"
        );
        assert_eq!(
            CatalogError::PermissionDenied("SELECT".into()).to_string(),
            "permission denied: SELECT"
        );
        assert_eq!(CatalogError::OutOfOids.to_string(), "OID count exceeded");
        assert_eq!(
            CatalogError::InvalidOperation("bad payload".into()).to_string(),
            "invalid catalog operation: bad payload"
        );
        assert_eq!(
            CatalogError::Corrupt("bad checksum".into()).to_string(),
            "corrupt catalog data: bad checksum"
        );
        assert_eq!(
            CatalogError::Storage("disk full".into()).to_string(),
            "catalog storage error: disk full"
        );
    }

    #[test]
    fn catalog_error_has_no_source() {
        let err = CatalogError::OutOfOids;
        assert!(err.source().is_none());
    }
}
