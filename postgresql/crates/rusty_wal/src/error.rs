//! Errors produced by the WAL subsystem.

use std::fmt;
use std::io;

use crate::lsn::Lsn;

/// An error from the WAL subsystem.
#[derive(Debug)]
pub enum WalError {
    /// An underlying I/O operation failed.
    Io(io::Error),
    /// A record, segment or control file was malformed, truncated or failed its
    /// checksum.
    Corrupt(String),
    /// An LSN was outside the range valid for the requested operation.
    InvalidLsn(Lsn),
    /// A configuration value (segment size, timeline, ...) was not usable.
    InvalidConfig(String),
    /// A redo record named a resource manager that was never registered.
    UnknownResourceManager(u8),
}

impl WalError {
    /// Builds a [`WalError::Corrupt`] with a descriptive reason.
    pub fn corrupt(reason: impl Into<String>) -> Self {
        Self::Corrupt(reason.into())
    }

    /// Returns `true` when this error indicates damaged or truncated data.
    pub fn is_corrupt(&self) -> bool {
        matches!(self, Self::Corrupt(_))
    }
}

impl fmt::Display for WalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "WAL I/O error: {err}"),
            Self::Corrupt(reason) => write!(f, "corrupt WAL data: {reason}"),
            Self::InvalidLsn(lsn) => write!(f, "invalid LSN {lsn}"),
            Self::InvalidConfig(reason) => write!(f, "invalid WAL configuration: {reason}"),
            Self::UnknownResourceManager(rmid) => {
                write!(f, "no resource manager registered for rmid {rmid}")
            }
        }
    }
}

impl std::error::Error for WalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for WalError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}
