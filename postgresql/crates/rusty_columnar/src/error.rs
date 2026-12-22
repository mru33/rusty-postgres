//! The error type shared by every codec in this crate.

use std::fmt;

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
