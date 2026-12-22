//! The crate error type.

use std::error::Error;
use std::fmt;
use std::io;

/// An error produced while decoding or encoding wire-protocol data.
#[derive(Debug)]
pub enum PgWireError {
    /// An underlying I/O failure, including a truncated packet.
    Io(io::Error),
    /// The bytes were structurally invalid for the message being decoded.
    Protocol(&'static str),
    /// A length-prefixed packet exceeded the configured maximum.
    TooLarge {
        /// The claimed length, in bytes.
        len: usize,
        /// The maximum length that was allowed.
        max: usize,
    },
    /// A protocol string was not valid UTF-8.
    InvalidUtf8,
}

impl fmt::Display for PgWireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "i/o error: {error}"),
            Self::Protocol(reason) => write!(f, "protocol error: {reason}"),
            Self::TooLarge { len, max } => {
                write!(f, "message too large: {len} bytes exceeds limit of {max}")
            }
            Self::InvalidUtf8 => f.write_str("invalid UTF-8 in protocol string"),
        }
    }
}

impl Error for PgWireError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Protocol(_) | Self::TooLarge { .. } | Self::InvalidUtf8 => None,
        }
    }
}

impl From<io::Error> for PgWireError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}
