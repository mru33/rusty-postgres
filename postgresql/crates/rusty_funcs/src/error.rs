//! Errors raised while resolving or evaluating functions.
//!
//! Each variant carries a PostgreSQL-style SQLSTATE code, available from
//! [`FuncError::sqlstate`]:
//!
//! | Variant | SQLSTATE | PostgreSQL condition |
//! | --- | --- | --- |
//! | [`FuncError::UndefinedFunction`] | `42883` | `undefined_function` |
//! | [`FuncError::UndefinedCast`] | `42846` | `cannot_coerce` |
//! | [`FuncError::DivisionByZero`] | `22012` | `division_by_zero` |
//! | [`FuncError::Overflow`] | `22003` | `numeric_value_out_of_range` |
//! | [`FuncError::SmallintOverflow`] | `22003` | `numeric_value_out_of_range` |
//! | [`FuncError::BigintOverflow`] | `22003` | `numeric_value_out_of_range` |
//! | [`FuncError::InvalidArgument`] | `22023` | `invalid_parameter_value` |
//! | [`FuncError::InvalidArgumentForPowerFunction`] | `2201F` | `invalid_argument_for_power_function` |
//! | [`FuncError::InvalidArgumentForLogarithm`] | `2201E` | `invalid_argument_for_logarithm` |
//! | [`FuncError::InvalidArgumentForWidthBucket`] | `2201G` | `invalid_argument_for_width_bucket_function` |
//! | [`FuncError::InvalidEscapeSequence`] | `22025` | `invalid_escape_sequence` |
//! | [`FuncError::InvalidRegularExpression`] | `2201B` | `invalid_regular_expression` |
//! | [`FuncError::OutOfRange`] | `22003` | `numeric_value_out_of_range` |
//! | [`FuncError::NullValueNotAllowed`] | `23502` | `not_null_violation` |
//! | [`FuncError::DuplicateJsonObjectKey`] | `22033` | `duplicate_json_object_key_value` |
//! | [`FuncError::UndefinedFile`] | `58P01` | `undefined_file` |
//! | [`FuncError::Unsupported`] | `0A000` | `feature_not_supported` |

use std::error::Error;
use std::fmt;

use crate::type_name;

/// An error produced by the function registry or by a built-in function.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FuncError {
    /// No function with the given name accepts the given argument types.
    UndefinedFunction {
        /// The function name as written by the caller.
        name: String,
        /// The argument type OIDs, in call order.
        args: Vec<u32>,
    },
    /// No cast exists from the source type to the target type.
    UndefinedCast {
        /// The source type OID.
        source: u32,
        /// The target type OID.
        target: u32,
    },
    /// Integer or numeric division (or modulo) by zero.
    DivisionByZero,
    /// An arithmetic result does not fit in its type.
    Overflow,
    /// An arithmetic result does not fit in a `smallint`.
    SmallintOverflow,
    /// An arithmetic result does not fit in a `bigint`.
    BigintOverflow,
    /// An argument is malformed or outside the accepted domain.
    ///
    /// The string is the user-facing message, already in PostgreSQL's
    /// wording where one exists.
    InvalidArgument(String),
    /// An escape string is invalid for `LIKE`/`SIMILAR TO` (`22025`).
    ///
    /// The string is the user-facing message.
    InvalidEscapeSequence(String),
    /// A regular expression is invalid (`2201B`).
    ///
    /// The string is the user-facing message.
    InvalidRegularExpression(String),
    /// An argument to a power function is outside the accepted domain
    /// (`2201F`).
    ///
    /// The string is the user-facing message.
    InvalidArgumentForPowerFunction(String),
    /// An argument to a logarithm function is outside the accepted domain
    /// (`2201E`).
    ///
    /// The string is the user-facing message.
    InvalidArgumentForLogarithm(String),
    /// An argument to `width_bucket` is outside the accepted domain
    /// (`2201G`).
    ///
    /// The string is the user-facing message.
    InvalidArgumentForWidthBucket(String),
    /// A numeric or floating-point result is outside the representable range
    /// (`22003`).
    ///
    /// The string is the user-facing message.
    OutOfRange(String),
    /// A referenced type or enum definition does not exist.
    ///
    /// The string is the user-facing message.
    UndefinedType(String),
    /// A value required to be non-null was null (`23502`).
    ///
    /// The string is the user-facing message.
    NullValueNotAllowed(String),
    /// A JSON object constructor or aggregate received a duplicate key
    /// (`22033`).
    ///
    /// The string is the user-facing message.
    DuplicateJsonObjectKey(String),
    /// A server-side file or directory could not be opened (`58P01`).
    ///
    /// The string is the user-facing message.
    UndefinedFile(String),
    /// The requested feature is recognized but not implemented.
    Unsupported(String),
    /// Text could not be parsed as the requested type (`22P02`).
    InvalidTextRepresentation(String),
    /// Malformed date/time input (`22007`).
    InvalidDatetimeFormat(String),
    /// A date/time field was outside its valid range (`22008`).
    DateTimeFieldOutOfRange(String),
    /// A time-zone displacement was outside its valid range (`22009`).
    TimeZoneOutOfRange(String),
    /// An error raised by a server-installed runtime provider, carrying an
    /// explicit SQLSTATE and user-facing message.
    Runtime {
        /// PostgreSQL SQLSTATE code.
        sqlstate: &'static str,
        /// User-facing message.
        message: String,
    },
}

impl FuncError {
    /// Returns the SQLSTATE code PostgreSQL uses for this error.
    pub const fn sqlstate(&self) -> &'static str {
        match self {
            Self::UndefinedFunction { .. } => "42883",
            Self::UndefinedCast { .. } => "42846",
            Self::DivisionByZero => "22012",
            Self::Overflow | Self::SmallintOverflow | Self::BigintOverflow => "22003",
            Self::InvalidArgument(_) => "22023",
            Self::InvalidEscapeSequence(_) => "22025",
            Self::InvalidRegularExpression(_) => "2201B",
            Self::InvalidArgumentForPowerFunction(_) => "2201F",
            Self::InvalidArgumentForLogarithm(_) => "2201E",
            Self::InvalidArgumentForWidthBucket(_) => "2201G",
            Self::OutOfRange(_) => "22003",
            Self::UndefinedType(_) => "42704",
            Self::NullValueNotAllowed(_) => "23502",
            Self::DuplicateJsonObjectKey(_) => "22033",
            Self::UndefinedFile(_) => "58P01",
            Self::Unsupported(_) => "0A000",
            Self::InvalidTextRepresentation(_) => "22P02",
            Self::InvalidDatetimeFormat(_) => "22007",
            Self::DateTimeFieldOutOfRange(_) => "22008",
            Self::TimeZoneOutOfRange(_) => "22009",
            Self::Runtime { sqlstate, .. } => sqlstate,
        }
    }
}

impl fmt::Display for FuncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UndefinedFunction { name, args } => {
                write!(f, "function {name}(")?;
                for (index, arg) in args.iter().enumerate() {
                    if index != 0 {
                        f.write_str(", ")?;
                    }
                    f.write_str(type_name(*arg))?;
                }
                f.write_str(") does not exist")
            }
            Self::UndefinedCast { source, target } => {
                write!(
                    f,
                    "cannot cast type {} to {}",
                    type_name(*source),
                    type_name(*target)
                )
            }
            Self::DivisionByZero => f.write_str("division by zero"),
            Self::Overflow => f.write_str("integer out of range"),
            Self::SmallintOverflow => f.write_str("smallint out of range"),
            Self::BigintOverflow => f.write_str("bigint out of range"),
            Self::InvalidArgument(message)
            | Self::InvalidEscapeSequence(message)
            | Self::InvalidRegularExpression(message)
            | Self::InvalidArgumentForPowerFunction(message)
            | Self::InvalidArgumentForLogarithm(message)
            | Self::InvalidArgumentForWidthBucket(message)
            | Self::OutOfRange(message)
            | Self::NullValueNotAllowed(message)
            | Self::DuplicateJsonObjectKey(message)
            | Self::UndefinedFile(message) => f.write_str(message),
            Self::UndefinedType(message) => f.write_str(message),
            Self::Unsupported(message) => f.write_str(message),
            Self::InvalidTextRepresentation(message)
            | Self::InvalidDatetimeFormat(message)
            | Self::DateTimeFieldOutOfRange(message)
            | Self::TimeZoneOutOfRange(message)
            | Self::Runtime { message, .. } => f.write_str(message),
        }
    }
}

impl Error for FuncError {}
