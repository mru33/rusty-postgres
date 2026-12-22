//! Error type returned when a regular expression cannot be built.

use std::fmt;

/// Errors returned while parsing or compiling a regular expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegexError {
    /// The pattern is malformed. The message includes the position in the
    /// pattern where the problem was detected.
    Parse(String),
    /// The pattern uses a construct this engine does not implement.
    Unsupported(String),
    /// The pattern exceeds a safety limit such as the compiled program size
    /// or the maximum repetition count.
    TooLarge,
    /// A backreference points at a capture group that does not exist.
    InvalidBackreference(u32),
}

impl fmt::Display for RegexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(message) => write!(f, "invalid regular expression: {message}"),
            Self::Unsupported(what) => {
                write!(f, "unsupported regular expression feature: {what}")
            }
            Self::TooLarge => f.write_str("regular expression is too large"),
            Self::InvalidBackreference(group) => {
                write!(f, "invalid backreference: group {group} does not exist")
            }
        }
    }
}

impl std::error::Error for RegexError {}
