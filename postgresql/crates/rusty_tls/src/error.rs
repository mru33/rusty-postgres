//! The error type shared by the TLS implementation.

use std::fmt;
use std::io;

use rusty_crypto::CryptoError;

/// Errors produced while establishing or using a TLS connection.
#[derive(Debug)]
pub enum TlsError {
    /// The underlying stream failed.
    Io(io::Error),
    /// A TLS alert with the given description.
    ///
    /// This is either an alert received from the peer, or the alert this
    /// endpoint fails with when the error is converted for the peer.
    Alert(u8),
    /// A cryptographic primitive failed, with a human-readable reason.
    Crypto(String),
    /// The handshake was malformed or violated the protocol.
    Handshake(String),
    /// The requested feature is not provided by this implementation.
    Unsupported(String),
    /// A record or handshake message exceeded the permitted size.
    RecordOverflow,
}

impl TlsError {
    /// The TLS alert description that should be sent to the peer for this
    /// error, if any.
    ///
    /// I/O failures have no alert because the transport is already broken.
    /// Every other error maps to a fatal alert: `bad_record_mac` (20),
    /// `record_overflow` (22), `handshake_failure` (40), or the alert carried
    /// by [`TlsError::Alert`] itself.
    pub fn alert_description(&self) -> Option<u8> {
        match self {
            Self::Alert(description) => Some(*description),
            Self::RecordOverflow => Some(22),
            Self::Crypto(_) => Some(20),
            Self::Handshake(_) | Self::Unsupported(_) => Some(40),
            Self::Io(_) => None,
        }
    }
}

impl fmt::Display for TlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "I/O error: {error}"),
            Self::Alert(description) => write!(f, "TLS alert {description}"),
            Self::Crypto(reason) => write!(f, "cryptographic failure: {reason}"),
            Self::Handshake(reason) => write!(f, "handshake failure: {reason}"),
            Self::Unsupported(feature) => write!(f, "unsupported: {feature}"),
            Self::RecordOverflow => f.write_str("record exceeded the maximum size"),
        }
    }
}

impl std::error::Error for TlsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for TlsError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<CryptoError> for TlsError {
    fn from(error: CryptoError) -> Self {
        Self::Crypto(error.to_string())
    }
}
