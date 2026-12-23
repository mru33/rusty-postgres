//! Typed PostgreSQL values and binary/text wire formats.
//!
//! Varlena types (`text`, `bytea`) are carried as their payload without the
//! in-memory varlena header, as PostgreSQL's binary wire format specifies.

use crate::ClientError;

const OID_BOOL: i32 = 16;
const OID_BYTEA: i32 = 17;
const OID_INT8: i32 = 20;
const OID_INT2: i32 = 21;
const OID_INT4: i32 = 23;
const OID_TEXT: i32 = 25;
const OID_FLOAT4: i32 = 700;
const OID_FLOAT8: i32 = 701;
const OID_DATE: i32 = 1082;
const OID_TIME: i32 = 1083;
const OID_TIMESTAMP: i32 = 1114;
const OID_INTERVAL: i32 = 1186;

/// Wire format of a parameter or result column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FormatCode {
    /// Text format (`0`).
    #[default]
    Text,
    /// Binary format (`1`).
    Binary,
}

impl FormatCode {
    /// The protocol's integer representation.
    pub fn code(self) -> i16 {
        match self {
            Self::Text => 0,
            Self::Binary => 1,
        }
    }

    /// Converts a protocol format code.
    pub fn from_code(code: i16) -> Result<Self, ClientError> {
        match code {
            0 => Ok(Self::Text),
            1 => Ok(Self::Binary),
            other => Err(ClientError::Protocol(format!(
                "unsupported format code {other}"
            ))),
        }
    }
}

/// PostgreSQL's binary `interval` representation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Interval {
    /// Month component.
    pub months: i32,
    /// Day component.
    pub days: i32,
    /// Microsecond component.
    pub microseconds: i64,
}

/// A typed value carried in binary format.
#[derive(Clone, Debug, PartialEq)]
pub enum BinaryValue {
    /// `bool`.
    Bool(bool),
    /// `int2`.
    Int2(i16),
    /// `int4`.
    Int4(i32),
    /// `int8`.
    Int8(i64),
    /// `float4`.
    Float4(f32),
    /// `float8`.
    Float8(f64),
    /// `bytea`.
    Bytea(Vec<u8>),
    /// `text`.
    Text(String),
    /// `date`, as days since 2000-01-01.
    Date(i32),
    /// `time`, as microseconds since midnight.
    Time(i64),
    /// `timestamp`, as microseconds since 2000-01-01.
    Timestamp(i64),
    /// `interval`.
    Interval(Interval),
    /// A binary value whose type OID this client does not decode.
    Unknown {
        /// The column or parameter type OID.
        type_oid: i32,
        /// Raw binary payload.
        bytes: Vec<u8>,
    },
}

impl BinaryValue {
    /// Decodes a binary payload for `type_oid`.
    pub fn decode(type_oid: i32, bytes: &[u8]) -> Result<Self, ClientError> {
        let value = match type_oid {
            OID_BOOL => Self::Bool(match bytes {
                [0] => false,
                [1] => true,
                _ => return Err(invalid_binary("bool", bytes)),
            }),
            OID_INT2 => Self::Int2(i16::from_be_bytes(fixed(bytes)?)),
            OID_INT4 => Self::Int4(i32::from_be_bytes(fixed(bytes)?)),
            OID_INT8 => Self::Int8(i64::from_be_bytes(fixed(bytes)?)),
            OID_FLOAT4 => Self::Float4(f32::from_be_bytes(fixed(bytes)?)),
            OID_FLOAT8 => Self::Float8(f64::from_be_bytes(fixed(bytes)?)),
            OID_BYTEA => Self::Bytea(bytes.to_vec()),
            OID_TEXT => Self::Text(
                String::from_utf8(bytes.to_vec())
                    .map_err(|_| ClientError::Protocol("text value is not UTF-8".to_owned()))?,
            ),
            OID_DATE => Self::Date(i32::from_be_bytes(fixed(bytes)?)),
            OID_TIME => Self::Time(i64::from_be_bytes(fixed(bytes)?)),
            OID_TIMESTAMP => Self::Timestamp(i64::from_be_bytes(fixed(bytes)?)),
            OID_INTERVAL => {
                if bytes.len() != 16 {
                    return Err(invalid_binary("interval", bytes));
                }
                let microseconds = i64::from_be_bytes(fixed(&bytes[0..8])?);
                let days = i32::from_be_bytes(fixed(&bytes[8..12])?);
                let months = i32::from_be_bytes(fixed(&bytes[12..16])?);
                Self::Interval(Interval {
                    months,
                    days,
                    microseconds,
                })
            }
            other => Self::Unknown {
                type_oid: other,
                bytes: bytes.to_vec(),
            },
        };
        Ok(value)
    }

    /// Encodes the value in PostgreSQL's binary wire format.
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Bool(value) => vec![u8::from(*value)],
            Self::Int2(value) => value.to_be_bytes().to_vec(),
            Self::Int4(value) => value.to_be_bytes().to_vec(),
            Self::Int8(value) => value.to_be_bytes().to_vec(),
            Self::Float4(value) => value.to_be_bytes().to_vec(),
            Self::Float8(value) => value.to_be_bytes().to_vec(),
            Self::Bytea(bytes) => bytes.clone(),
            Self::Text(value) => value.as_bytes().to_vec(),
            Self::Date(value) => value.to_be_bytes().to_vec(),
            Self::Time(value) => value.to_be_bytes().to_vec(),
            Self::Timestamp(value) => value.to_be_bytes().to_vec(),
            Self::Interval(interval) => {
                let mut out = Vec::with_capacity(16);
                out.extend_from_slice(&interval.microseconds.to_be_bytes());
                out.extend_from_slice(&interval.days.to_be_bytes());
                out.extend_from_slice(&interval.months.to_be_bytes());
                out
            }
            Self::Unknown { bytes, .. } => bytes.clone(),
        }
    }

    /// The PostgreSQL type OID, when the variant identifies one.
    pub fn type_oid(&self) -> Option<i32> {
        match self {
            Self::Bool(_) => Some(OID_BOOL),
            Self::Int2(_) => Some(OID_INT2),
            Self::Int4(_) => Some(OID_INT4),
            Self::Int8(_) => Some(OID_INT8),
            Self::Float4(_) => Some(OID_FLOAT4),
            Self::Float8(_) => Some(OID_FLOAT8),
            Self::Bytea(_) => Some(OID_BYTEA),
            Self::Text(_) => Some(OID_TEXT),
            Self::Date(_) => Some(OID_DATE),
            Self::Time(_) => Some(OID_TIME),
            Self::Timestamp(_) => Some(OID_TIMESTAMP),
            Self::Interval(_) => Some(OID_INTERVAL),
            Self::Unknown { type_oid, .. } => Some(*type_oid),
        }
    }
}

fn fixed<const N: usize>(bytes: &[u8]) -> Result<[u8; N], ClientError> {
    bytes.try_into().map_err(|_| {
        ClientError::Protocol(format!(
            "binary value has {} bytes, expected {N}",
            bytes.len()
        ))
    })
}

fn invalid_binary(type_name: &str, bytes: &[u8]) -> ClientError {
    ClientError::Protocol(format!(
        "invalid binary {type_name} value of {} bytes",
        bytes.len()
    ))
}

/// A result or parameter value, preserving whether it came in text or binary.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    /// SQL `NULL`.
    Null,
    /// Text-format payload.
    Text(String),
    /// Binary-format payload.
    Binary(BinaryValue),
}

impl Value {
    /// Decodes one wire value given its type OID and format.
    pub fn decode(type_oid: i32, format: FormatCode, bytes: &[u8]) -> Result<Self, ClientError> {
        match format {
            FormatCode::Text => Ok(Self::Text(
                String::from_utf8(bytes.to_vec())
                    .map_err(|_| ClientError::Protocol("text value is not UTF-8".to_owned()))?,
            )),
            FormatCode::Binary => BinaryValue::decode(type_oid, bytes).map(Self::Binary),
        }
    }

    /// The format this value is sent or received in.
    ///
    /// `Null` reports [`FormatCode::Text`]; the format code is irrelevant for
    /// a `NULL` parameter value.
    pub fn format(&self) -> FormatCode {
        match self {
            Self::Null | Self::Text(_) => FormatCode::Text,
            Self::Binary(_) => FormatCode::Binary,
        }
    }

    /// The wire payload, or `None` for SQL `NULL`.
    pub fn to_wire(&self) -> Option<Vec<u8>> {
        match self {
            Self::Null => None,
            Self::Text(value) => Some(value.as_bytes().to_vec()),
            Self::Binary(value) => Some(value.encode()),
        }
    }

    /// The text payload, if this is a text value.
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(value) => Some(value),
            _ => None,
        }
    }

    /// The binary payload, if this is a binary value.
    pub fn as_binary(&self) -> Option<&BinaryValue> {
        match self {
            Self::Binary(value) => Some(value),
            _ => None,
        }
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<Option<&str>> for Value {
    fn from(value: Option<&str>) -> Self {
        match value {
            Some(value) => Self::Text(value.to_owned()),
            None => Self::Null,
        }
    }
}

impl From<i32> for Value {
    fn from(value: i32) -> Self {
        Self::Binary(BinaryValue::Int4(value))
    }
}

impl From<i64> for Value {
    fn from(value: i64) -> Self {
        Self::Binary(BinaryValue::Int8(value))
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Self::Binary(BinaryValue::Bool(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_codes() {
        assert_eq!(FormatCode::Text.code(), 0);
        assert_eq!(FormatCode::Binary.code(), 1);
        assert_eq!(FormatCode::from_code(0).unwrap(), FormatCode::Text);
        assert_eq!(FormatCode::from_code(1).unwrap(), FormatCode::Binary);
        assert!(FormatCode::from_code(2).is_err());
    }

    #[test]
    fn integer_binary_layout() {
        assert_eq!(BinaryValue::Int2(0x1234).encode(), vec![0x12, 0x34]);
        assert_eq!(
            BinaryValue::Int4(0x1234_5678).encode(),
            vec![0x12, 0x34, 0x56, 0x78]
        );
        assert_eq!(
            BinaryValue::Int8(0x0102_0304_0506_0708).encode(),
            vec![1, 2, 3, 4, 5, 6, 7, 8]
        );
        assert_eq!(
            BinaryValue::decode(OID_INT4, &[0xff, 0xff, 0xff, 0xff]).unwrap(),
            BinaryValue::Int4(-1)
        );
    }

    #[test]
    fn float_binary_layout() {
        assert_eq!(
            BinaryValue::Float4(1.0).encode(),
            0x3f80_0000i32.to_be_bytes()
        );
        assert_eq!(
            BinaryValue::Float8(1.0).encode(),
            0x3ff0_0000_0000_0000u64.to_be_bytes()
        );
        assert_eq!(
            BinaryValue::decode(OID_FLOAT4, &0x3f80_0000i32.to_be_bytes()).unwrap(),
            BinaryValue::Float4(1.0)
        );
    }

    #[test]
    fn bool_binary_layout() {
        assert_eq!(BinaryValue::Bool(true).encode(), vec![1]);
        assert_eq!(BinaryValue::Bool(false).encode(), vec![0]);
        assert_eq!(
            BinaryValue::decode(OID_BOOL, &[1]).unwrap(),
            BinaryValue::Bool(true)
        );
        assert!(BinaryValue::decode(OID_BOOL, &[2]).is_err());
    }

    #[test]
    fn date_time_timestamp_layout() {
        assert_eq!(BinaryValue::Date(0).encode(), 0i32.to_be_bytes().to_vec());
        assert_eq!(
            BinaryValue::Time(86_400_000_000).encode(),
            86_400_000_000i64.to_be_bytes().to_vec()
        );
        assert_eq!(
            BinaryValue::Timestamp(-1).encode(),
            (-1i64).to_be_bytes().to_vec()
        );
        assert_eq!(
            BinaryValue::decode(OID_DATE, &123i32.to_be_bytes()).unwrap(),
            BinaryValue::Date(123)
        );
        assert_eq!(
            BinaryValue::decode(OID_TIME, &456i64.to_be_bytes()).unwrap(),
            BinaryValue::Time(456)
        );
        assert_eq!(
            BinaryValue::decode(OID_TIMESTAMP, &789i64.to_be_bytes()).unwrap(),
            BinaryValue::Timestamp(789)
        );
    }

    #[test]
    fn interval_layout_is_time_days_months() {
        let interval = Interval {
            months: 1,
            days: 2,
            microseconds: 3,
        };
        let mut expected = Vec::new();
        expected.extend_from_slice(&3i64.to_be_bytes());
        expected.extend_from_slice(&2i32.to_be_bytes());
        expected.extend_from_slice(&1i32.to_be_bytes());
        assert_eq!(BinaryValue::Interval(interval).encode(), expected);
        assert_eq!(
            BinaryValue::decode(OID_INTERVAL, &expected).unwrap(),
            BinaryValue::Interval(interval)
        );
        assert!(BinaryValue::decode(OID_INTERVAL, &[0; 15]).is_err());
    }

    #[test]
    fn bytea_and_text_are_raw_payloads() {
        assert_eq!(BinaryValue::Bytea(vec![0, 1, 2]).encode(), vec![0, 1, 2]);
        assert_eq!(
            BinaryValue::decode(OID_BYTEA, &[0, 1, 2]).unwrap(),
            BinaryValue::Bytea(vec![0, 1, 2])
        );
        assert_eq!(BinaryValue::Text("hi".to_owned()).encode(), b"hi");
        assert_eq!(
            BinaryValue::decode(OID_TEXT, b"hi").unwrap(),
            BinaryValue::Text("hi".to_owned())
        );
    }

    #[test]
    fn value_preserves_text_and_binary() {
        assert_eq!(Value::from("42").format(), FormatCode::Text);
        assert_eq!(Value::from(42).format(), FormatCode::Binary);
        assert_eq!(Value::Null.format(), FormatCode::Text);
        assert_eq!(Value::Null.to_wire(), None);
        assert_eq!(Value::from(42).to_wire(), Some(vec![0, 0, 0, 42]));
        assert_eq!(
            Value::decode(OID_INT4, FormatCode::Binary, &[0, 0, 0, 42]).unwrap(),
            Value::Binary(BinaryValue::Int4(42))
        );
        assert_eq!(
            Value::decode(OID_INT4, FormatCode::Text, b"42").unwrap(),
            Value::Text("42".to_owned())
        );
    }

    #[test]
    fn unknown_binary_oid_is_preserved() {
        assert_eq!(
            BinaryValue::decode(9999, &[1, 2, 3]).unwrap(),
            BinaryValue::Unknown {
                type_oid: 9999,
                bytes: vec![1, 2, 3],
            }
        );
        assert_eq!(
            BinaryValue::Unknown {
                type_oid: 9999,
                bytes: vec![1, 2, 3],
            }
            .encode(),
            vec![1, 2, 3]
        );
    }
}
