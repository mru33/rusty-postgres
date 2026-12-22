//! The benchmark error type.

use std::error::Error;
use std::fmt;
use std::io;

/// Anything that can go wrong in the benchmark harness.
#[derive(Debug)]
pub enum BenchError {
    /// A database client failure.
    Client(rusty_client::ClientError),
    /// A local file or stream failure.
    Io(io::Error),
    /// Input could not be parsed.
    Parse(String),
    /// The configuration is inconsistent or incomplete.
    Config(String),
}

impl fmt::Display for BenchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Client(error) => write!(f, "database error: {error}"),
            Self::Io(error) => write!(f, "i/o error: {error}"),
            Self::Parse(message) => write!(f, "parse error: {message}"),
            Self::Config(message) => write!(f, "configuration error: {message}"),
        }
    }
}

impl Error for BenchError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Client(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::Parse(_) | Self::Config(_) => None,
        }
    }
}

impl From<rusty_client::ClientError> for BenchError {
    fn from(error: rusty_client::ClientError) -> Self {
        Self::Client(error)
    }
}

impl From<io::Error> for BenchError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_and_source() {
        let parse = BenchError::Parse("bad input".to_owned());
        assert_eq!(parse.to_string(), "parse error: bad input");
        assert!(parse.source().is_none());

        let io = BenchError::from(io::Error::new(io::ErrorKind::NotFound, "missing"));
        assert!(io.to_string().starts_with("i/o error:"));
        assert!(io.source().is_some());
    }
}
