//! The error type shared by every primitive in this crate.

use std::fmt;

/// Errors returned by the cryptographic primitives in this crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CryptoError {
    /// A key, nonce, tag, salt or other fixed-size input had the wrong length.
    InvalidLength,
    /// Authentication failed: a tag, MAC, proof or signature did not verify.
    AuthenticationFailed,
    /// Malformed input, with a human-readable explanation.
    InvalidInput(String),
    /// The operating system random source could not be opened or read.
    RandomUnavailable,
    /// Input was not valid UTF-8.
    Utf8,
}

impl fmt::Display for CryptoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLength => f.write_str("invalid length"),
            Self::AuthenticationFailed => f.write_str("authentication failed"),
            Self::InvalidInput(reason) => write!(f, "invalid input: {reason}"),
            Self::RandomUnavailable => f.write_str("random source unavailable"),
            Self::Utf8 => f.write_str("invalid UTF-8"),
        }
    }
}

impl std::error::Error for CryptoError {}

impl From<std::str::Utf8Error> for CryptoError {
    fn from(_: std::str::Utf8Error) -> Self {
        Self::Utf8
    }
}

impl From<std::string::FromUtf8Error> for CryptoError {
    fn from(_: std::string::FromUtf8Error) -> Self {
        Self::Utf8
    }
}
