//! The client error type.

use std::error::Error;
use std::fmt;
use std::io;

use rusty_tls::TlsError;

/// An error produced by the PostgreSQL client.
#[derive(Debug)]
pub enum ClientError {
    /// An underlying I/O failure.
    Io(io::Error),
    /// Authentication failed or could not be negotiated.
    Auth(String),
    /// The server reported an error; the SQLSTATE code is preserved.
    Db {
        /// Human-readable severity, such as `ERROR` or `FATAL`.
        severity: String,
        /// SQLSTATE code, such as `42P01`.
        code: String,
        /// Primary message.
        message: String,
        /// Secondary detail, when the server sent one.
        detail: Option<String>,
        /// Hint, when the server sent one.
        hint: Option<String>,
        /// 1-based character position in the query, when the server sent one.
        position: Option<i32>,
        /// Context in which the error occurred, when the server sent one.
        context: Option<String>,
        /// Source location (`function, file:line`), when the server sent one.
        location: Option<String>,
    },
    /// The peer sent something that does not follow the v3 protocol.
    Protocol(String),
    /// The connection or a read timed out.
    Timeout,
    /// The requested feature is not implemented by this client.
    Unsupported(String),
    /// TLS negotiation, handshake or certificate verification failed.
    Tls(String),
}

impl ClientError {
    /// Maps an I/O error, turning socket timeouts into [`Self::Timeout`].
    pub(crate) fn from_io(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Self::Timeout,
            _ => Self::Io(error),
        }
    }

    /// The SQLSTATE code for a server error, if this is one.
    pub fn sqlstate(&self) -> Option<&str> {
        match self {
            Self::Db { code, .. } => Some(code),
            _ => None,
        }
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "i/o error: {error}"),
            Self::Auth(message) => write!(f, "authentication failed: {message}"),
            Self::Db {
                severity,
                code,
                message,
                detail,
                hint,
                ..
            } => {
                write!(f, "{severity} {code}: {message}")?;
                if let Some(detail) = detail {
                    write!(f, "\nDETAIL: {detail}")?;
                }
                if let Some(hint) = hint {
                    write!(f, "\nHINT: {hint}")?;
                }
                Ok(())
            }
            Self::Protocol(message) => write!(f, "protocol error: {message}"),
            Self::Timeout => f.write_str("operation timed out"),
            Self::Unsupported(message) => write!(f, "unsupported: {message}"),
            Self::Tls(message) => write!(f, "TLS error: {message}"),
        }
    }
}

impl Error for ClientError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Auth(_)
            | Self::Db { .. }
            | Self::Protocol(_)
            | Self::Timeout
            | Self::Unsupported(_)
            | Self::Tls(_) => None,
        }
    }
}

impl From<TlsError> for ClientError {
    fn from(error: TlsError) -> Self {
        Self::Tls(error.to_string())
    }
}

impl From<io::Error> for ClientError {
    fn from(error: io::Error) -> Self {
        Self::from_io(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_and_sqlstate() {
        let error = ClientError::Db {
            severity: "ERROR".to_owned(),
            code: "42P01".to_owned(),
            message: "missing table".to_owned(),
            detail: Some("no such relation".to_owned()),
            hint: Some("create it".to_owned()),
            position: None,
            context: None,
            location: None,
        };
        assert_eq!(error.sqlstate(), Some("42P01"));
        assert_eq!(
            error.to_string(),
            "ERROR 42P01: missing table\nDETAIL: no such relation\nHINT: create it"
        );
        assert_eq!(ClientError::Timeout.to_string(), "operation timed out");
        assert_eq!(ClientError::Timeout.sqlstate(), None);
    }

    #[test]
    fn io_timeout_kind_maps_to_timeout() {
        let timed_out = io::Error::new(io::ErrorKind::TimedOut, "slow");
        assert!(matches!(ClientError::from(timed_out), ClientError::Timeout));
        let broken = io::Error::new(io::ErrorKind::BrokenPipe, "gone");
        assert!(matches!(ClientError::from(broken), ClientError::Io(_)));
    }
}
