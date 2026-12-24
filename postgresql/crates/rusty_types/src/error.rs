//! Error type shared by the value conversions in this crate.

use std::error::Error;
use std::fmt;

/// Errors produced while parsing, converting, or computing with values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeError {
    /// A numeric operation exceeded the range of the current
    /// representation.
    NumericOverflow,
    /// The input text could not be parsed as the requested type.
    InvalidInput(String),
    /// A value was outside the range representable by the target type.
    OutOfRange(String),
    /// A numeric scale was invalid or not representable.
    Scale(String),
    /// Division by zero.
    DivisionByZero,
    /// A time-zone displacement was outside the supported range.
    TimeZoneOutOfRange(String),
}

impl fmt::Display for TypeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NumericOverflow => f.write_str("numeric value is out of range"),
            Self::InvalidInput(message) => write!(f, "invalid input syntax: {message}"),
            Self::OutOfRange(message) => write!(f, "value out of range: {message}"),
            Self::Scale(message) => write!(f, "numeric scale is out of range: {message}"),
            Self::DivisionByZero => f.write_str("division by zero"),
            Self::TimeZoneOutOfRange(message) => {
                write!(f, "time zone displacement out of range: {message}")
            }
        }
    }
}

impl Error for TypeError {}
