//! The error types shared by the codecs and the columnar table AM.

use std::fmt;
use std::io;

use rusty_crypto::CryptoError;
use rusty_mvcc::MvccError;
use rusty_storage::StorageError;
use rusty_wal::WalError;

/// Errors produced while encoding or, more commonly, decoding compressed data.
///
/// Decoders never panic on arbitrary input: every malformed length, bit width,
/// offset or count is reported through one of these variants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodecError {
    /// The input is structurally invalid (bad tag, impossible length, ...).
    Corrupt(String),
    /// The input ended before a complete value could be read.
    Truncated,
    /// A bit width was larger than 64 (or otherwise impossible for the codec).
    InvalidBitWidth,
    /// A declared count or decoded size is unreasonably large.
    TooLarge,
    /// An arithmetic operation on decoded values overflowed.
    Overflow,
}

impl CodecError {
    /// Convenience constructor for a [`CodecError::Corrupt`] error.
    pub fn corrupt(message: impl Into<String>) -> Self {
        Self::Corrupt(message.into())
    }
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Corrupt(message) => write!(f, "corrupt compressed data: {message}"),
            Self::Truncated => write!(f, "truncated compressed data"),
            Self::InvalidBitWidth => write!(f, "invalid bit width"),
            Self::TooLarge => write!(f, "decoded data is too large"),
            Self::Overflow => write!(f, "arithmetic overflow while decoding"),
        }
    }
}

impl std::error::Error for CodecError {}

/// Errors returned by the columnar table access method.
#[derive(Debug)]
pub enum TableError {
    /// A column codec failed to encode or decode.
    Codec(CodecError),
    /// The relation-file layer reported an error.
    Storage(StorageError),
    /// The MVCC layer reported an error.
    Mvcc(MvccError),
    /// A cryptographic operation failed.
    Crypto(CryptoError),
    /// The part was encrypted with a different key id.
    WrongKey(u32),
    /// The WAL subsystem reported an error.
    Wal(WalError),
    /// A filesystem operation failed.
    Io(io::Error),
    /// On-disk metadata is inconsistent or damaged.
    Corrupt(String),
    /// A row does not match the table's column count or column types.
    InvalidRow(String),
    /// A value's type cannot be stored in a column.
    UnsupportedType(String),
    /// A row identifier does not refer to a live row.
    NotFound(String),
}

impl TableError {
    /// Convenience constructor for [`TableError::Corrupt`].
    pub fn corrupt(message: impl Into<String>) -> Self {
        Self::Corrupt(message.into())
    }

    /// Convenience constructor for [`TableError::InvalidRow`].
    pub fn invalid_row(message: impl Into<String>) -> Self {
        Self::InvalidRow(message.into())
    }
}

impl fmt::Display for TableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Codec(err) => write!(f, "codec error: {err}"),
            Self::Storage(err) => write!(f, "storage error: {err}"),
            Self::Mvcc(err) => write!(f, "MVCC error: {err}"),
            Self::Crypto(err) => write!(f, "crypto error: {err}"),
            Self::WrongKey(key_id) => {
                write!(f, "part was encrypted with a different key id ({key_id})")
            }
            Self::Wal(err) => write!(f, "WAL error: {err}"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Corrupt(message) => write!(f, "corrupt columnar data: {message}"),
            Self::InvalidRow(message) => write!(f, "invalid row: {message}"),
            Self::UnsupportedType(message) => write!(f, "unsupported type: {message}"),
            Self::NotFound(message) => write!(f, "row not found: {message}"),
        }
    }
}

impl std::error::Error for TableError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Codec(err) => Some(err),
            Self::Storage(err) => Some(err),
            Self::Mvcc(err) => Some(err),
            Self::Crypto(err) => Some(err),
            Self::Wal(err) => Some(err),
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<CodecError> for TableError {
    fn from(err: CodecError) -> Self {
        Self::Codec(err)
    }
}

impl From<StorageError> for TableError {
    fn from(err: StorageError) -> Self {
        Self::Storage(err)
    }
}

impl From<MvccError> for TableError {
    fn from(err: MvccError) -> Self {
        Self::Mvcc(err)
    }
}

impl From<CryptoError> for TableError {
    fn from(err: CryptoError) -> Self {
        Self::Crypto(err)
    }
}

impl From<io::Error> for TableError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<WalError> for TableError {
    fn from(err: WalError) -> Self {
        Self::Wal(err)
    }
}
