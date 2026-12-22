//! The dynamically typed [`Datum`] value.

use std::fmt;

use crate::datetime::{Date, Interval, Time, Timestamp, TimestampTz};
use crate::json::{JsonError, JsonValue};
use crate::jsonb::Jsonb;
use crate::numeric::Numeric;
use crate::oid::{
    OID_BOOL, OID_BYTEA, OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8,
    OID_INTERVAL, OID_INVALID, OID_JSON, OID_JSONB, OID_NUMERIC, OID_TEXT, OID_TIME, OID_TIMESTAMP,
    OID_TIMESTAMPTZ,
};

/// A single value of any supported type.
///
/// The representation is owned and safe: text is a [`String`], binary data a
/// [`Vec<u8>`], and arrays a [`Vec`] of datums. `Display` renders PostgreSQL's
/// text output format.
#[derive(Clone, Debug, PartialEq)]
pub enum Datum {
    /// SQL `NULL`.
    Null,
    /// `bool`.
    Bool(bool),
    /// `int2` (`smallint`).
    Int2(i16),
    /// `int4` (`integer`).
    Int4(i32),
    /// `int8` (`bigint`).
    Int8(i64),
    /// `float4` (`real`).
    Float4(f32),
    /// `float8` (`double precision`).
    Float8(f64),
    /// `numeric`.
    Numeric(Numeric),
    /// `text`.
    Text(String),
    /// `bytea`.
    Bytea(Vec<u8>),
    /// `date`.
    Date(Date),
    /// `time`.
    Time(Time),
    /// `timestamp`.
    Timestamp(Timestamp),
    /// `timestamptz`.
    TimestampTz(TimestampTz),
    /// `interval`.
    Interval(Interval),
    /// `json`, stored as its JSON text.
    ///
    /// The text-based representation is kept for compatibility with existing
    /// consumers. Use [`Datum::json`] to build it from a [`JsonValue`] and
    /// [`Datum::as_json`] to parse it.
    Json(String),
    /// `jsonb`, stored as canonical JSON text.
    ///
    /// The text-based representation is kept for compatibility with existing
    /// consumers. Use [`Datum::jsonb`] to build it from a [`Jsonb`] and
    /// [`Datum::as_jsonb`] to parse it.
    Jsonb(String),
    /// An array of datums.
    Array(Vec<Datum>),
}

impl Datum {
    /// Returns `true` for [`Datum::Null`].
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Returns the PostgreSQL type OID of this value.
    ///
    /// [`Datum::Null`] and [`Datum::Array`] return [`OID_INVALID`]: a bare
    /// null has no concrete type, and array OIDs depend on the element type
    /// and are not modelled yet.
    pub const fn type_oid(&self) -> u32 {
        match self {
            Self::Null | Self::Array(_) => OID_INVALID,
            Self::Bool(_) => OID_BOOL,
            Self::Int2(_) => OID_INT2,
            Self::Int4(_) => OID_INT4,
            Self::Int8(_) => OID_INT8,
            Self::Float4(_) => OID_FLOAT4,
            Self::Float8(_) => OID_FLOAT8,
            Self::Numeric(_) => OID_NUMERIC,
            Self::Text(_) => OID_TEXT,
            Self::Bytea(_) => OID_BYTEA,
            Self::Date(_) => OID_DATE,
            Self::Time(_) => OID_TIME,
            Self::Timestamp(_) => OID_TIMESTAMP,
            Self::TimestampTz(_) => OID_TIMESTAMPTZ,
            Self::Interval(_) => OID_INTERVAL,
            Self::Json(_) => OID_JSON,
            Self::Jsonb(_) => OID_JSONB,
        }
    }

    /// Returns the internal PostgreSQL type name.
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Bool(_) => "bool",
            Self::Int2(_) => "int2",
            Self::Int4(_) => "int4",
            Self::Int8(_) => "int8",
            Self::Float4(_) => "float4",
            Self::Float8(_) => "float8",
            Self::Numeric(_) => "numeric",
            Self::Text(_) => "text",
            Self::Bytea(_) => "bytea",
            Self::Date(_) => "date",
            Self::Time(_) => "time",
            Self::Timestamp(_) => "timestamp",
            Self::TimestampTz(_) => "timestamptz",
            Self::Interval(_) => "interval",
            Self::Json(_) => "json",
            Self::Jsonb(_) => "jsonb",
            Self::Array(_) => "array",
        }
    }

    /// Builds a `json` datum from a parsed JSON value.
    pub fn json(value: &JsonValue) -> Self {
        Self::Json(value.to_string())
    }

    /// Builds a `jsonb` datum from a canonical JSON value.
    pub fn jsonb(value: &Jsonb) -> Self {
        Self::Jsonb(value.to_string())
    }

    /// Parses the stored JSON text.
    ///
    /// Returns `Ok(None)` for SQL [`Datum::Null`], matching NULL propagation.
    ///
    /// # Errors
    ///
    /// Returns [`JsonError::Unsupported`] for non-JSON datums and
    /// [`JsonError::Parse`] for invalid stored text.
    pub fn as_json(&self) -> Result<Option<JsonValue>, JsonError> {
        match self {
            Self::Null => Ok(None),
            Self::Json(text) | Self::Jsonb(text) => JsonValue::parse(text).map(Some),
            _ => Err(JsonError::Unsupported),
        }
    }

    /// Parses and normalizes the stored JSON text as `jsonb`.
    ///
    /// Returns `Ok(None)` for SQL [`Datum::Null`], matching NULL propagation.
    ///
    /// # Errors
    ///
    /// Returns [`JsonError::Unsupported`] for non-JSON datums and a
    /// [`JsonError`] for invalid stored text.
    pub fn as_jsonb(&self) -> Result<Option<Jsonb>, JsonError> {
        match self {
            Self::Null => Ok(None),
            Self::Json(text) | Self::Jsonb(text) => Jsonb::parse(text).map(Some),
            _ => Err(JsonError::Unsupported),
        }
    }

    /// Converts this datum to `jsonb` using PostgreSQL's `to_jsonb` rules.
    ///
    /// # Errors
    ///
    /// Returns a [`JsonError`] when stored JSON text is invalid or a number
    /// cannot be normalized.
    pub fn to_jsonb(&self) -> Result<Jsonb, JsonError> {
        crate::jsonb::to_jsonb(self)
    }
}

impl fmt::Display for Datum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => f.write_str("NULL"),
            Self::Bool(value) => f.write_str(if *value { "t" } else { "f" }),
            Self::Int2(value) => write!(f, "{value}"),
            Self::Int4(value) => write!(f, "{value}"),
            Self::Int8(value) => write!(f, "{value}"),
            Self::Float4(value) => f.write_str(&format_float(f64::from(*value), true)),
            Self::Float8(value) => f.write_str(&format_float(*value, false)),
            Self::Numeric(value) => write!(f, "{value}"),
            Self::Text(value) => f.write_str(value),
            Self::Bytea(value) => {
                f.write_str("\\x")?;
                for byte in value {
                    write!(f, "{byte:02x}")?;
                }
                Ok(())
            }
            Self::Date(value) => write!(f, "{value}"),
            Self::Time(value) => write!(f, "{value}"),
            Self::Timestamp(value) => write!(f, "{value}"),
            Self::TimestampTz(value) => write!(f, "{value}"),
            Self::Interval(value) => write!(f, "{value}"),
            Self::Json(value) => f.write_str(value),
            Self::Jsonb(value) => match Jsonb::parse(value) {
                Ok(value) => write!(f, "{value}"),
                Err(_) => f.write_str(value),
            },
            Self::Array(values) => write_array(f, values),
        }
    }
}

/// Formats a floating-point value the way PostgreSQL's output functions do.
fn format_float(value: f64, single_precision: bool) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-Infinity".to_owned()
        } else {
            "Infinity".to_owned()
        };
    }
    if single_precision {
        (value as f32).to_string()
    } else {
        value.to_string()
    }
}

/// Writes a PostgreSQL array literal, quoting elements that need it.
fn write_array(f: &mut fmt::Formatter<'_>, values: &[Datum]) -> fmt::Result {
    f.write_str("{")?;
    for (index, value) in values.iter().enumerate() {
        if index != 0 {
            f.write_str(",")?;
        }
        write_array_element(f, value)?;
    }
    f.write_str("}")
}

/// Writes one array element, recursing into nested arrays.
fn write_array_element(f: &mut fmt::Formatter<'_>, value: &Datum) -> fmt::Result {
    match value {
        Datum::Null => f.write_str("NULL"),
        Datum::Array(values) => write_array(f, values),
        other => {
            let text = other.to_string();
            if needs_quotes(&text) {
                f.write_str("\"")?;
                for character in text.chars() {
                    if character == '"' || character == '\\' {
                        f.write_str("\\")?;
                    }
                    write!(f, "{character}")?;
                }
                f.write_str("\"")
            } else {
                f.write_str(&text)
            }
        }
    }
}

/// Returns whether an array element must be quoted.
fn needs_quotes(text: &str) -> bool {
    text.is_empty()
        || text.eq_ignore_ascii_case("NULL")
        || text.chars().any(|character| {
            matches!(
                character,
                '{' | '}' | '"' | '\\' | ',' | ' ' | '\t' | '\n' | '\r'
            )
        })
}
