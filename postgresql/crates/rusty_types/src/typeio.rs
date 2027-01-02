//! Type input/output registry and binary wire formats.
//!
//! [`TypeIo`] dispatches on a PostgreSQL type OID, mirroring the
//! `typinput`/`typoutput`/`typsend`/`typreceive`/`typmodin`/`typmodout`
//! functions recorded in `pg_type`. Binary values use network byte order and
//! the layouts PostgreSQL uses on the wire.
//!
//! Typmods follow PostgreSQL's `int32` encoding: `numeric(p,s)` is
//! `((p << 16) | s) + 4`, `varchar(n)` and `bpchar(n)` are `n + 4`, and
//! `timestamp(p)` is `p`.

use std::fmt;
use std::str::FromStr;

use crate::array;
use crate::bitstring::BitString;
use crate::catalog::{
    Cid, Int2Vector, OidVector, PgLsn, RegClass, RegNamespace, RegProc, RegRole, RegType, Tid, Xid,
    Xid8,
};
use crate::datetime::{Date, Interval, Time, TimeTz, Timestamp, TimestampTz};
use crate::datum::Datum;
use crate::error::TypeError;
use crate::geometry::{Box as GeoBox, Circle, Line, LineSegment, Path, Point, Polygon};
use crate::json::{JsonError, JsonValue};
use crate::jsonb::Jsonb;
use crate::jsonpath::{
    CompareOp, JsonPath, JsonPathExpr, JsonPathMethod, JsonPathMode, JsonPathOperand, JsonPathRef,
    JsonPathStep,
};
use crate::money::Money;
use crate::network::{Cidr, Inet, MacAddr, MacAddr8};
use crate::numeric::{Numeric, NumericSign};
use crate::oid::{
    OID_BIT, OID_BOOL, OID_BOOL_ARRAY, OID_BOX, OID_BPCHAR, OID_BYTEA, OID_BYTEA_ARRAY, OID_CHAR,
    OID_CHAR_ARRAY, OID_CID, OID_CIDR, OID_CIDR_ARRAY, OID_CIRCLE, OID_DATE, OID_DATE_ARRAY,
    OID_DATEMULTIRANGE, OID_DATERANGE, OID_DATERANGE_ARRAY, OID_FLOAT4, OID_FLOAT4_ARRAY,
    OID_FLOAT8, OID_FLOAT8_ARRAY, OID_INET, OID_INET_ARRAY, OID_INT2, OID_INT2_ARRAY,
    OID_INT2VECTOR, OID_INT4, OID_INT4_ARRAY, OID_INT4MULTIRANGE, OID_INT4RANGE,
    OID_INT4RANGE_ARRAY, OID_INT8, OID_INT8_ARRAY, OID_INT8MULTIRANGE, OID_INT8RANGE,
    OID_INT8RANGE_ARRAY, OID_INTERVAL, OID_INTERVAL_ARRAY, OID_JSON, OID_JSON_ARRAY, OID_JSONB,
    OID_JSONB_ARRAY, OID_JSONPATH, OID_LINE, OID_LSEG, OID_MACADDR, OID_MACADDR_ARRAY,
    OID_MACADDR8, OID_MONEY, OID_NAME, OID_NAME_ARRAY, OID_NUMERIC, OID_NUMERIC_ARRAY,
    OID_NUMMULTIRANGE, OID_NUMRANGE, OID_NUMRANGE_ARRAY, OID_OID, OID_OID_ARRAY, OID_OIDVECTOR,
    OID_PATH, OID_PG_LSN, OID_POINT, OID_POLYGON, OID_REGCLASS, OID_REGCOLLATION, OID_REGCONFIG,
    OID_REGDICTIONARY, OID_REGNAMESPACE, OID_REGOPER, OID_REGOPERATOR, OID_REGPROC,
    OID_REGPROCEDURE, OID_REGROLE, OID_REGTYPE, OID_TEXT, OID_TEXT_ARRAY, OID_TID, OID_TIME,
    OID_TIME_ARRAY,
    OID_TIMESTAMP, OID_TIMESTAMP_ARRAY, OID_TIMESTAMPTZ, OID_TIMESTAMPTZ_ARRAY, OID_TIMETZ,
    OID_TIMETZ_ARRAY, OID_TSMULTIRANGE, OID_TSQUERY, OID_TSRANGE, OID_TSRANGE_ARRAY, OID_TSVECTOR,
    OID_TSTZRANGE, OID_UUID, OID_UUID_ARRAY, OID_VARBIT, OID_VARCHAR, OID_XID, OID_XID8, OID_XML,
};
use crate::range::{
    DateRange, Int4Range, Int8Range, Multirange, MultirangeDatum, NumericRange, Range, RangeDatum,
    TimestampRange, TimestampTzRange,
};
use crate::tsquery::{TsQuery, TsQueryLexeme};
use crate::tsvector::{TsVector, Weight};
use crate::uuid::Uuid;
use crate::xml::Xml;

/// Maximum number of array dimensions accepted on the wire.
const MAX_ARRAY_DIMENSIONS: i32 = 6;

/// Size of a varlena header, added to some typmods.
const VARHDRSZ: i32 = 4;

/// Maximum precision accepted for `numeric(p,s)`.
const NUMERIC_MAX_PRECISION: i32 = 1000;

/// Maximum length accepted for `varchar(n)` and `bpchar(n)`.
const MAX_TEXT_TYPMOD: i32 = 10_485_760;

/// Range flag: the range is empty.
const RANGE_EMPTY: u8 = 0x01;
/// Range flag: the lower bound is included.
const RANGE_LB_INC: u8 = 0x02;
/// Range flag: the upper bound is included.
const RANGE_UB_INC: u8 = 0x04;
/// Range flag: the lower bound is unbounded.
const RANGE_LB_INF: u8 = 0x08;
/// Range flag: the upper bound is unbounded.
const RANGE_UB_INF: u8 = 0x10;

/// JSONB binary format version.
const JSONB_VERSION: u8 = 1;

/// JSONB node kind: array.
const JB_ARRAY: u32 = 0x0;
/// JSONB node kind: object.
const JB_OBJECT: u32 = 0x1;
/// JSONB node kind: string.
const JB_STRING: u32 = 0x2;
/// JSONB node kind: numeric.
const JB_NUMERIC: u32 = 0x3;
/// JSONB node kind: boolean.
const JB_BOOL: u32 = 0x4;
/// JSONB node kind: null.
const JB_NULL: u32 = 0x5;

/// Interval field mask bit for months.
const INTERVAL_MASK_MONTH: i32 = 1 << 1;
/// Interval field mask bit for years.
const INTERVAL_MASK_YEAR: i32 = 1 << 2;
/// Interval field mask bit for days.
const INTERVAL_MASK_DAY: i32 = 1 << 3;
/// Interval field mask bit for hours.
const INTERVAL_MASK_HOUR: i32 = 1 << 10;
/// Interval field mask bit for minutes.
const INTERVAL_MASK_MINUTE: i32 = 1 << 11;
/// Interval field mask bit for seconds.
const INTERVAL_MASK_SECOND: i32 = 1 << 12;
/// Interval mask covering every field.
const INTERVAL_FULL_RANGE: i32 = 0x7FFF;

/// An error from type input/output or typmod processing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeIoError {
    sqlstate: &'static str,
    message: String,
}

impl TypeIoError {
    /// Creates an error with a SQLSTATE code and message.
    pub fn new(sqlstate: &'static str, message: impl Into<String>) -> Self {
        Self {
            sqlstate,
            message: message.into(),
        }
    }

    /// Returns the five-character SQLSTATE code.
    pub const fn sqlstate(&self) -> &'static str {
        self.sqlstate
    }

    /// Returns the human-readable message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Creates a `22P02` invalid-text-representation error.
    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::new("22P02", message)
    }

    /// Creates a `22003` numeric-value-out-of-range error.
    pub fn out_of_range(message: impl Into<String>) -> Self {
        Self::new("22003", message)
    }

    /// Creates a `22001` string-data-right-truncation error.
    pub fn string_too_long(message: impl Into<String>) -> Self {
        Self::new("22001", message)
    }
}

impl fmt::Display for TypeIoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TypeIoError {}

impl From<TypeError> for TypeIoError {
    fn from(error: TypeError) -> Self {
        type_error(error)
    }
}

/// PostgreSQL type input/output registry.
pub struct TypeIo;

impl TypeIo {
    /// Parses text for type `oid`.
    ///
    /// # Errors
    ///
    /// Returns [`TypeIoError`] for invalid text, out-of-range values, or an
    /// unknown type OID. Some input formats have more specific SQLSTATEs.
    pub fn from_text(oid: u32, text: &str) -> Result<Datum, TypeIoError> {
        if let Some(element_oid) = array_element_oid(oid) {
            let parsed = array::parse(text).map_err(type_error)?;
            return parsed.to_datum_with(|element| Self::from_text(element_oid, element));
        }
        match oid {
            OID_BOOL => parse_bool(text).map(Datum::Bool),
            OID_INT2 => parse_int(text, oid).map(Datum::Int2),
            OID_INT4 => parse_int(text, oid).map(Datum::Int4),
            OID_INT8 => parse_int(text, oid).map(Datum::Int8),
            OID_OID => text
                .trim()
                .parse::<u32>()
                .map(Datum::Oid)
                .map_err(|_| invalid_for(oid, text)),
            OID_TID => Tid::from_str(text)
                .map(Datum::Tid)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_XID => Xid::from_str(text)
                .map(Datum::Xid)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_XID8 => Xid8::from_str(text)
                .map(Datum::Xid8)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_CID => Cid::from_str(text)
                .map(Datum::Cid)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_OIDVECTOR => OidVector::from_str(text)
                .map(Datum::OidVector)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_INT2VECTOR => Int2Vector::from_str(text)
                .map(Datum::Int2Vector)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_PG_LSN => PgLsn::from_str(text)
                .map(Datum::PgLsn)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_REGCLASS => RegClass::from_str(text)
                .map(Datum::RegClass)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_REGTYPE => RegType::from_str(text)
                .map(Datum::RegType)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_REGPROC => RegProc::from_str(text)
                .map(Datum::RegProc)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_REGNAMESPACE => RegNamespace::from_str(text)
                .map(Datum::RegNamespace)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_REGROLE => RegRole::from_str(text)
                .map(Datum::RegRole)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_REGPROCEDURE
            | OID_REGOPER
            | OID_REGOPERATOR
            | OID_REGCONFIG
            | OID_REGDICTIONARY
            | OID_REGCOLLATION => text
                .trim()
                .parse::<u32>()
                .map(Datum::Oid)
                .map_err(|_| invalid_for(oid, text)),
            OID_FLOAT4 => parse_float4(text),
            OID_FLOAT8 => parse_float8(text),
            OID_NUMERIC => Numeric::parse(text)
                .map(Datum::Numeric)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_TEXT | OID_VARCHAR | OID_BPCHAR => Ok(Datum::Text(text.to_owned())),
            OID_NAME => Ok(Datum::Text(truncate_name(text))),
            OID_CHAR => {
                let character = text.chars().next().ok_or_else(|| invalid_for(oid, text))?;
                Ok(Datum::Text(character.to_string()))
            }
            OID_BYTEA => decode_bytea_text(text.as_bytes()).map(Datum::Bytea),
            OID_DATE => Date::from_str(text)
                .map(Datum::Date)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_TIME => Time::from_str(text)
                .map(Datum::Time)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_TIMETZ => TimeTz::from_str(text)
                .map(Datum::TimeTz)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_TIMESTAMP => Timestamp::from_str(text)
                .map(Datum::Timestamp)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_TIMESTAMPTZ => TimestampTz::from_str(text)
                .map(Datum::TimestampTz)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_INTERVAL => Interval::parse(text)
                .map(Datum::Interval)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_UUID => Uuid::parse(text)
                .map(Datum::Uuid)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_INET => Inet::from_str(text)
                .map(Datum::Inet)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_CIDR => Cidr::from_str(text)
                .map(Datum::Cidr)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_MACADDR => MacAddr::from_str(text)
                .map(Datum::MacAddr)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_MACADDR8 => MacAddr8::from_str(text)
                .map(Datum::MacAddr8)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_BIT => BitString::parse(text)
                .map(Datum::Bit)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_VARBIT => BitString::parse(text)
                .map(Datum::VarBit)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_POINT => Point::from_str(text)
                .map(Datum::Point)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_LINE => Line::from_str(text)
                .map(Datum::Line)
                .map_err(|error| convert_geometry_error(oid, error)),
            OID_LSEG => LineSegment::from_str(text)
                .map(Datum::LineSegment)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_BOX => GeoBox::from_str(text)
                .map(Datum::Box)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_PATH => Path::from_str(text)
                .map(Datum::Path)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_POLYGON => Polygon::from_str(text)
                .map(Datum::Polygon)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_CIRCLE => Circle::from_str(text)
                .map(Datum::Circle)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_JSON => JsonValue::parse(text)
                .map(|_| Datum::Json(text.to_owned()))
                .map_err(convert_json_error),
            OID_JSONB => Jsonb::parse(text)
                .map(|value| Datum::Jsonb(value.to_string()))
                .map_err(convert_json_error),
            OID_TSVECTOR => TsVector::parse(text)
                .map(Datum::TsVector)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_TSQUERY => TsQuery::parse(text)
                .map(Datum::TsQuery)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_MONEY => Money::parse(text)
                .map(Datum::Money)
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_XML => Xml::parse(text)
                .map(Datum::Xml)
                .map_err(|error| TypeIoError::invalid_input(error.to_string())),
            OID_JSONPATH => JsonPath::parse(text)
                .map(Datum::JsonPath)
                .map_err(|error| TypeIoError::invalid_input(error.to_string())),
            OID_INT4RANGE => Int4Range::from_str(text)
                .map(|value| Datum::Range(Box::new(RangeDatum::Int4(value))))
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_INT8RANGE => Int8Range::from_str(text)
                .map(|value| Datum::Range(Box::new(RangeDatum::Int8(value))))
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_NUMRANGE => NumericRange::from_str(text)
                .map(|value| Datum::Range(Box::new(RangeDatum::Numeric(value))))
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_DATERANGE => DateRange::from_str(text)
                .map(|value| Datum::Range(Box::new(RangeDatum::Date(value))))
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_TSRANGE => TimestampRange::from_str(text)
                .map(|value| Datum::Range(Box::new(RangeDatum::Timestamp(value))))
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_TSTZRANGE => TimestampTzRange::from_str(text)
                .map(|value| Datum::Range(Box::new(RangeDatum::TimestampTz(value))))
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_INT4MULTIRANGE => text
                .parse::<crate::range::Int4Multirange>()
                .map(|value| Datum::Multirange(Box::new(MultirangeDatum::Int4(value))))
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_INT8MULTIRANGE => text
                .parse::<Multirange<i64>>()
                .map(|value| Datum::Multirange(Box::new(MultirangeDatum::Int8(value))))
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_NUMMULTIRANGE => text
                .parse::<Multirange<Numeric>>()
                .map(|value| Datum::Multirange(Box::new(MultirangeDatum::Numeric(value))))
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_DATEMULTIRANGE => text
                .parse::<Multirange<Date>>()
                .map(|value| Datum::Multirange(Box::new(MultirangeDatum::Date(value))))
                .map_err(|error| convert_text_error(oid, text, error)),
            OID_TSMULTIRANGE => text
                .parse::<Multirange<Timestamp>>()
                .map(|value| Datum::Multirange(Box::new(MultirangeDatum::Timestamp(value))))
                .map_err(|error| convert_text_error(oid, text, error)),
            _ => Err(unknown_oid(oid)),
        }
    }

    /// Renders a datum in PostgreSQL text output format.
    ///
    /// [`Datum::Null`] renders as `NULL`, since this API returns text rather
    /// than an optional value.
    ///
    /// # Errors
    ///
    /// Returns [`TypeIoError`] so callers can propagate failures uniformly.
    pub fn to_text(datum: &Datum) -> Result<String, TypeIoError> {
        Ok(datum.to_string())
    }

    /// Parses a binary value for type `oid`.
    ///
    /// # Errors
    ///
    /// Returns [`TypeIoError`] for malformed binary data (`22P02`),
    /// out-of-range values (`22003`), or an unknown type OID (`42704`).
    pub fn from_binary(oid: u32, bytes: &[u8]) -> Result<Datum, TypeIoError> {
        if let Some(element_oid) = array_element_oid(oid) {
            return decode_array(bytes, Some(element_oid));
        }
        let mut reader = Reader::new(bytes);
        let datum = match oid {
            OID_BOOL => {
                let value = reader.read_u8()?;
                match value {
                    0 => Datum::Bool(false),
                    1 => Datum::Bool(true),
                    _ => return Err(TypeIoError::invalid_input("invalid boolean byte")),
                }
            }
            OID_INT2 => Datum::Int2(reader.read_i16()?),
            OID_INT4 => Datum::Int4(reader.read_i32()?),
            OID_INT8 => Datum::Int8(reader.read_i64()?),
            OID_OID => Datum::Oid(reader.read_u32()?),
            OID_TID => Datum::Tid(Tid::new(reader.read_u32()?, reader.read_u16()?)),
            OID_XID => Datum::Xid(Xid(reader.read_u32()?)),
            OID_XID8 => Datum::Xid8(Xid8(reader.read_u64()?)),
            OID_CID => Datum::Cid(Cid(reader.read_u32()?)),
            OID_OIDVECTOR => Datum::OidVector(decode_oid_vector(&mut reader)?),
            OID_INT2VECTOR => Datum::Int2Vector(decode_int2_vector(&mut reader)?),
            OID_PG_LSN => Datum::PgLsn(PgLsn(reader.read_u64()?)),
            OID_REGCLASS => Datum::RegClass(RegClass(reader.read_u32()?)),
            OID_REGTYPE => Datum::RegType(RegType(reader.read_u32()?)),
            OID_REGPROC => Datum::RegProc(RegProc(reader.read_u32()?)),
            OID_REGPROCEDURE
            | OID_REGOPER
            | OID_REGOPERATOR
            | OID_REGCONFIG
            | OID_REGDICTIONARY
            | OID_REGCOLLATION => Datum::Oid(reader.read_u32()?),
            OID_REGNAMESPACE => Datum::RegNamespace(RegNamespace(reader.read_u32()?)),
            OID_REGROLE => Datum::RegRole(RegRole(reader.read_u32()?)),
            OID_FLOAT4 => Datum::Float4(f32::from_bits(reader.read_u32()?)),
            OID_FLOAT8 => Datum::Float8(f64::from_bits(reader.read_u64()?)),
            OID_NUMERIC => Datum::Numeric(decode_numeric(&mut reader)?),
            OID_TEXT | OID_VARCHAR | OID_BPCHAR => Datum::Text(reader.read_text()?),
            OID_NAME => Datum::Text(truncate_name(&reader.read_text()?)),
            OID_CHAR => {
                let value = reader.read_u8()?;
                Datum::Text(char::from(value).to_string())
            }
            OID_BYTEA => Datum::Bytea(reader.read_remaining().to_vec()),
            OID_DATE => Datum::Date(Date::from_days(reader.read_i32()?)),
            OID_TIME => Datum::Time(
                Time::from_micros(reader.read_i64()?)
                    .map_err(|error| convert_type_error(oid, error))?,
            ),
            OID_TIMETZ => {
                let micros = reader.read_i64()?;
                let zone_west = reader.read_i32()?;
                let offset = zone_west
                    .checked_neg()
                    .ok_or_else(|| TypeIoError::out_of_range("timetz out of range"))?;
                Datum::TimeTz(
                    TimeTz::from_micros(micros, offset)
                        .map_err(|error| convert_type_error(oid, error))?,
                )
            }
            OID_TIMESTAMP => Datum::Timestamp(Timestamp::from_micros(reader.read_i64()?)),
            OID_TIMESTAMPTZ => Datum::TimestampTz(TimestampTz::from_micros(reader.read_i64()?)),
            OID_INTERVAL => {
                let micros = reader.read_i64()?;
                let days = reader.read_i32()?;
                let months = reader.read_i32()?;
                Datum::Interval(Interval::new(months, days, micros))
            }
            OID_UUID => {
                let mut value = [0u8; 16];
                value.copy_from_slice(reader.read_exact(16)?);
                Datum::Uuid(Uuid::from_bytes(value))
            }
            OID_JSON => Datum::Json(reader.read_text()?),
            OID_JSONB => decode_jsonb(&mut reader)?,
            OID_INET => decode_inet(&mut reader, false)?,
            OID_CIDR => decode_inet(&mut reader, true)?,
            OID_MACADDR => {
                let mut value = [0u8; 6];
                value.copy_from_slice(reader.read_exact(6)?);
                Datum::MacAddr(MacAddr::from_bytes(value))
            }
            OID_MACADDR8 => {
                let mut value = [0u8; 8];
                value.copy_from_slice(reader.read_exact(8)?);
                Datum::MacAddr8(MacAddr8::from_bytes(value))
            }
            OID_BIT => Datum::Bit(decode_bit(&mut reader)?),
            OID_VARBIT => Datum::VarBit(decode_bit(&mut reader)?),
            OID_POINT => Datum::Point(Point::new(reader.read_f64()?, reader.read_f64()?)),
            OID_LINE => Datum::Line(Line::new(
                reader.read_f64()?,
                reader.read_f64()?,
                reader.read_f64()?,
            )),
            OID_LSEG => Datum::LineSegment(LineSegment::new(
                Point::new(reader.read_f64()?, reader.read_f64()?),
                Point::new(reader.read_f64()?, reader.read_f64()?),
            )),
            OID_BOX => {
                let high = Point::new(reader.read_f64()?, reader.read_f64()?);
                let low = Point::new(reader.read_f64()?, reader.read_f64()?);
                Datum::Box(GeoBox::new(high, low))
            }
            OID_PATH => Datum::Path(decode_path(&mut reader)?),
            OID_POLYGON => Datum::Polygon(decode_polygon(&mut reader)?),
            OID_CIRCLE => Datum::Circle(
                Circle::new(
                    Point::new(reader.read_f64()?, reader.read_f64()?),
                    reader.read_f64()?,
                )
                .map_err(type_error)?,
            ),
            OID_INT4RANGE => {
                Datum::Range(Box::new(RangeDatum::Int4(decode_int4_range(&mut reader)?)))
            }
            OID_INT8RANGE => {
                Datum::Range(Box::new(RangeDatum::Int8(decode_int8_range(&mut reader)?)))
            }
            OID_NUMRANGE => Datum::Range(Box::new(RangeDatum::Numeric(decode_numeric_range(
                &mut reader,
            )?))),
            OID_DATERANGE => {
                Datum::Range(Box::new(RangeDatum::Date(decode_date_range(&mut reader)?)))
            }
            OID_TSRANGE => Datum::Range(Box::new(RangeDatum::Timestamp(decode_timestamp_range(
                &mut reader,
            )?))),
            OID_TSTZRANGE => Datum::Range(Box::new(RangeDatum::TimestampTz(
                decode_timestamp_tz_range(&mut reader)?,
            ))),
            OID_TSVECTOR => Datum::TsVector(decode_tsvector(&mut reader)?),
            OID_TSQUERY => Datum::TsQuery(decode_tsquery(&mut reader)?),
            OID_MONEY => Datum::Money(Money::from_cents(reader.read_i64()?)),
            OID_XML => {
                let text = reader.read_text()?;
                Datum::Xml(
                    Xml::parse(&text)
                        .map_err(|error| TypeIoError::invalid_input(error.to_string()))?,
                )
            }
            OID_JSONPATH => Datum::JsonPath(decode_jsonpath(&mut reader)?),
            OID_INT4MULTIRANGE | OID_INT8MULTIRANGE | OID_NUMMULTIRANGE | OID_DATEMULTIRANGE
            | OID_TSMULTIRANGE => decode_multirange(oid, &mut reader)?,
            _ => return Err(unknown_oid(oid)),
        };
        if !reader.is_empty() {
            return Err(TypeIoError::invalid_input(
                "binary value has trailing bytes",
            ));
        }
        Ok(datum)
    }

    /// Encodes a datum in PostgreSQL binary format.
    ///
    /// Arrays carry their element OID in the payload; other values use the
    /// OID reported by [`Datum::type_oid`].
    ///
    /// # Errors
    ///
    /// Returns [`TypeIoError`] for unsupported values (multiranges, SQL null)
    /// or values that do not match their declared type.
    pub fn to_binary(datum: &Datum) -> Result<Vec<u8>, TypeIoError> {
        match datum {
            Datum::Null => Err(TypeIoError::new(
                "22004",
                "null value cannot be encoded as binary",
            )),
            Datum::Array(_) => encode_array(datum, None),
            Datum::Range(value) => encode_range_datum(value),
            Datum::Multirange(value) => encode_multirange(value),
            other => Self::to_binary_oid(other.type_oid(), other),
        }
    }

    /// Encodes a datum as binary using an explicit type OID.
    ///
    /// This is useful for OIDs that share a [`Datum`] variant, such as
    /// `varchar` and `bpchar` both using [`Datum::Text`].
    ///
    /// # Errors
    ///
    /// Returns [`TypeIoError`] when the datum does not match `oid` or the type
    /// is unsupported.
    pub fn to_binary_oid(oid: u32, datum: &Datum) -> Result<Vec<u8>, TypeIoError> {
        if array_element_oid(oid).is_some() {
            let element_oid = array_element_oid(oid);
            return encode_array(datum, element_oid);
        }
        match (oid, datum) {
            (OID_BOOL, Datum::Bool(value)) => Ok(vec![u8::from(*value)]),
            (OID_INT2, Datum::Int2(value)) => Ok(value.to_be_bytes().to_vec()),
            (OID_INT4, Datum::Int4(value)) => Ok(value.to_be_bytes().to_vec()),
            (OID_INT8, Datum::Int8(value)) => Ok(value.to_be_bytes().to_vec()),
            (OID_OID, Datum::Oid(value)) => Ok(value.to_be_bytes().to_vec()),
            (OID_TID, Datum::Tid(value)) => {
                let mut bytes = value.block.to_be_bytes().to_vec();
                bytes.extend_from_slice(&value.offset.to_be_bytes());
                Ok(bytes)
            }
            (OID_XID, Datum::Xid(value)) => Ok(value.0.to_be_bytes().to_vec()),
            (OID_XID8, Datum::Xid8(value)) => Ok(value.0.to_be_bytes().to_vec()),
            (OID_CID, Datum::Cid(value)) => Ok(value.0.to_be_bytes().to_vec()),
            (OID_OIDVECTOR, Datum::OidVector(value)) => encode_oid_vector(value),
            (OID_INT2VECTOR, Datum::Int2Vector(value)) => encode_int2_vector(value),
            (OID_PG_LSN, Datum::PgLsn(value)) => Ok(value.0.to_be_bytes().to_vec()),
            (OID_REGCLASS, Datum::RegClass(value)) => Ok(value.0.to_be_bytes().to_vec()),
            (OID_REGTYPE, Datum::RegType(value)) => Ok(value.0.to_be_bytes().to_vec()),
            (OID_REGPROC, Datum::RegProc(value)) => Ok(value.0.to_be_bytes().to_vec()),
            (OID_REGPROCEDURE, Datum::Oid(value))
            | (OID_REGOPER, Datum::Oid(value))
            | (OID_REGOPERATOR, Datum::Oid(value))
            | (OID_REGCONFIG, Datum::Oid(value))
            | (OID_REGDICTIONARY, Datum::Oid(value))
            | (OID_REGCOLLATION, Datum::Oid(value)) => Ok(value.to_be_bytes().to_vec()),
            (OID_REGNAMESPACE, Datum::RegNamespace(value)) => Ok(value.0.to_be_bytes().to_vec()),
            (OID_REGROLE, Datum::RegRole(value)) => Ok(value.0.to_be_bytes().to_vec()),
            (OID_FLOAT4, Datum::Float4(value)) => Ok(value.to_bits().to_be_bytes().to_vec()),
            (OID_FLOAT8, Datum::Float8(value)) => Ok(value.to_bits().to_be_bytes().to_vec()),
            (OID_NUMERIC, Datum::Numeric(value)) => encode_numeric(value),
            (OID_TEXT | OID_VARCHAR | OID_BPCHAR, Datum::Text(value)) => {
                Ok(value.as_bytes().to_vec())
            }
            (OID_NAME, Datum::Text(value)) => Ok(truncate_name(value).into_bytes()),
            (OID_CHAR, Datum::Text(value)) => {
                let byte = value.bytes().next().unwrap_or(0);
                Ok(vec![byte])
            }
            (OID_BYTEA, Datum::Bytea(value)) => Ok(value.clone()),
            (OID_DATE, Datum::Date(value)) => Ok(value.days().to_be_bytes().to_vec()),
            (OID_TIME, Datum::Time(value)) => Ok(value.micros().to_be_bytes().to_vec()),
            (OID_TIMETZ, Datum::TimeTz(value)) => {
                let mut bytes = value.micros().to_be_bytes().to_vec();
                bytes.extend_from_slice(&(-value.offset_seconds()).to_be_bytes());
                Ok(bytes)
            }
            (OID_TIMESTAMP, Datum::Timestamp(value)) => Ok(value.micros().to_be_bytes().to_vec()),
            (OID_TIMESTAMPTZ, Datum::TimestampTz(value)) => {
                Ok(value.micros().to_be_bytes().to_vec())
            }
            (OID_INTERVAL, Datum::Interval(value)) => {
                let mut bytes = Vec::with_capacity(16);
                bytes.extend_from_slice(&value.micros.to_be_bytes());
                bytes.extend_from_slice(&value.days.to_be_bytes());
                bytes.extend_from_slice(&value.months.to_be_bytes());
                Ok(bytes)
            }
            (OID_UUID, Datum::Uuid(value)) => Ok(value.as_bytes().to_vec()),
            (OID_JSON, Datum::Json(value)) => Ok(value.as_bytes().to_vec()),
            (OID_JSONB, Datum::Jsonb(value)) => encode_jsonb_text(value),
            (OID_INET, Datum::Inet(value)) => {
                Ok(encode_inet(value.address(), value.prefix(), false))
            }
            (OID_CIDR, Datum::Cidr(value)) => {
                Ok(encode_inet(value.address(), value.prefix(), true))
            }
            (OID_MACADDR, Datum::MacAddr(value)) => Ok(value.as_bytes().to_vec()),
            (OID_MACADDR8, Datum::MacAddr8(value)) => Ok(value.as_bytes().to_vec()),
            (OID_BIT, Datum::Bit(value)) => encode_bit(value),
            (OID_VARBIT, Datum::VarBit(value)) => encode_bit(value),
            (OID_POINT, Datum::Point(value)) => Ok(encode_point(*value)),
            (OID_LINE, Datum::Line(value)) => Ok(encode_line(*value)),
            (OID_LSEG, Datum::LineSegment(value)) => Ok(encode_lseg(*value)),
            (OID_BOX, Datum::Box(value)) => Ok(encode_box(*value)),
            (OID_PATH, Datum::Path(value)) => Ok(encode_path(value)),
            (OID_POLYGON, Datum::Polygon(value)) => Ok(encode_polygon(value)),
            (OID_CIRCLE, Datum::Circle(value)) => Ok(encode_circle(*value)),
            (OID_INT4RANGE, Datum::Range(value)) => match value.as_ref() {
                RangeDatum::Int4(range) => encode_int4_range(range),
                _ => Err(datum_mismatch(oid, datum)),
            },
            (OID_INT8RANGE, Datum::Range(value)) => match value.as_ref() {
                RangeDatum::Int8(range) => encode_int8_range(range),
                _ => Err(datum_mismatch(oid, datum)),
            },
            (OID_NUMRANGE, Datum::Range(value)) => match value.as_ref() {
                RangeDatum::Numeric(range) => encode_numeric_range(range),
                _ => Err(datum_mismatch(oid, datum)),
            },
            (OID_DATERANGE, Datum::Range(value)) => match value.as_ref() {
                RangeDatum::Date(range) => encode_date_range(range),
                _ => Err(datum_mismatch(oid, datum)),
            },
            (OID_TSRANGE, Datum::Range(value)) => match value.as_ref() {
                RangeDatum::Timestamp(range) => encode_timestamp_range(range),
                _ => Err(datum_mismatch(oid, datum)),
            },
            (OID_TSTZRANGE, Datum::Range(value)) => match value.as_ref() {
                RangeDatum::TimestampTz(range) => encode_timestamp_tz_range(range),
                _ => Err(datum_mismatch(oid, datum)),
            },
            (OID_TSVECTOR, Datum::TsVector(value)) => encode_tsvector(value),
            (OID_TSQUERY, Datum::TsQuery(value)) => encode_tsquery(value),
            (OID_MONEY, Datum::Money(value)) => Ok(value.cents().to_be_bytes().to_vec()),
            (OID_XML, Datum::Xml(value)) => Ok(value.as_str().as_bytes().to_vec()),
            (OID_JSONPATH, Datum::JsonPath(value)) => encode_jsonpath(value),
            (
                OID_INT4MULTIRANGE | OID_INT8MULTIRANGE | OID_NUMMULTIRANGE | OID_DATEMULTIRANGE
                | OID_TSMULTIRANGE,
                Datum::Multirange(value),
            ) => {
                if value.type_oid() != oid {
                    return Err(datum_mismatch(oid, datum));
                }
                encode_multirange(value)
            }
            _ => Err(unknown_oid(oid)),
        }
    }

    /// Encodes an array with an explicit element OID hint.
    ///
    /// Heap and executor code that already knows the array's element type
    /// should use this (or [`TypeIo::to_binary_oid`] with the array type OID)
    /// instead of inferring the element OID from the first non-null value.
    ///
    /// # Errors
    ///
    /// Returns [`TypeIoError`] when `datum` is not an array or an element does
    /// not match `element_oid`.
    pub fn array_to_binary(element_oid: u32, datum: &Datum) -> Result<Vec<u8>, TypeIoError> {
        encode_array(datum, Some(element_oid))
    }

    /// Decodes an array using an explicit element OID hint.
    ///
    /// # Errors
    ///
    /// Returns [`TypeIoError`] for malformed data or an element OID mismatch.
    pub fn array_from_binary(element_oid: u32, bytes: &[u8]) -> Result<Datum, TypeIoError> {
        decode_array(bytes, Some(element_oid))
    }

    /// Parses text and applies an optional typmod.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`TypeIo::from_text`] or
    /// [`TypeIo::apply_typmod`].
    pub fn from_text_typmod(
        oid: u32,
        text: &str,
        typmod: Option<i32>,
    ) -> Result<Datum, TypeIoError> {
        let datum = Self::from_text(oid, text)?;
        Self::apply_typmod(oid, datum, typmod)
    }

    /// Parses binary and applies an optional typmod.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`TypeIo::from_binary`] or
    /// [`TypeIo::apply_typmod`].
    pub fn from_binary_typmod(
        oid: u32,
        bytes: &[u8],
        typmod: Option<i32>,
    ) -> Result<Datum, TypeIoError> {
        let datum = Self::from_binary(oid, bytes)?;
        Self::apply_typmod(oid, datum, typmod)
    }

    /// Applies a typmod with input-function semantics.
    ///
    /// Numeric values are rounded and checked for precision overflow,
    /// `varchar`/`bpchar` values are length-checked (`bpchar` is padded), and
    /// timestamp values are rounded to the requested precision.
    ///
    /// # Errors
    ///
    /// Returns `22001` for overlong strings, `22003` for numeric overflow, and
    /// `22023` for an invalid typmod.
    pub fn apply_typmod(oid: u32, datum: Datum, typmod: Option<i32>) -> Result<Datum, TypeIoError> {
        apply_typmod(oid, datum, typmod, false)
    }

    /// Applies a typmod with explicit-cast semantics.
    ///
    /// This differs from [`TypeIo::apply_typmod`] by truncating overlong
    /// `varchar`/`bpchar` values instead of raising `22001`.
    ///
    /// # Errors
    ///
    /// Returns `22003` for numeric overflow and `22023` for an invalid
    /// typmod.
    pub fn coerce_typmod(
        oid: u32,
        datum: Datum,
        typmod: Option<i32>,
    ) -> Result<Datum, TypeIoError> {
        apply_typmod(oid, datum, typmod, true)
    }

    /// Converts type modifiers to PostgreSQL's encoded typmod.
    ///
    /// Supported modifiers are `numeric(p[,s])`, `varchar(n)`, `bpchar(n)`,
    /// `timestamp(p)`, `timestamptz(p)`, `time(p)`, and interval field lists.
    ///
    /// # Errors
    ///
    /// Returns `22023` for invalid modifiers and `0A000` for types without
    /// typmod support.
    pub fn typmod_in(oid: u32, modifiers: &[&str]) -> Result<i32, TypeIoError> {
        match oid {
            OID_NUMERIC => {
                if modifiers.is_empty() || modifiers.len() > 2 {
                    return Err(invalid_typmod(
                        "numeric requires precision and optional scale",
                    ));
                }
                let precision: i32 = modifiers[0]
                    .parse()
                    .map_err(|_| invalid_typmod("invalid numeric precision"))?;
                let scale: i32 = match modifiers.get(1) {
                    Some(scale) => scale
                        .parse()
                        .map_err(|_| invalid_typmod("invalid numeric scale"))?,
                    None => 0,
                };
                if !(1..=NUMERIC_MAX_PRECISION).contains(&precision) {
                    return Err(invalid_typmod(format!(
                        "precision {precision} must be between 1 and {NUMERIC_MAX_PRECISION}"
                    )));
                }
                if !(0..=precision).contains(&scale) {
                    return Err(invalid_typmod(format!(
                        "scale {scale} must be between 0 and {precision}"
                    )));
                }
                Ok(((precision << 16) | scale) + VARHDRSZ)
            }
            OID_VARCHAR | OID_BPCHAR => {
                if modifiers.len() != 1 {
                    return Err(invalid_typmod(
                        "character type requires exactly one length modifier",
                    ));
                }
                let length: i32 = modifiers[0]
                    .parse()
                    .map_err(|_| invalid_typmod("invalid character length"))?;
                if !(0..=MAX_TEXT_TYPMOD).contains(&length) {
                    return Err(invalid_typmod(format!(
                        "length {length} must be between 0 and {MAX_TEXT_TYPMOD}"
                    )));
                }
                Ok(length + VARHDRSZ)
            }
            OID_BIT | OID_VARBIT => {
                if modifiers.len() != 1 {
                    return Err(invalid_typmod("bit type requires one length modifier"));
                }
                let length: i32 = modifiers[0]
                    .parse()
                    .map_err(|_| invalid_typmod("invalid bit length"))?;
                if length < 1 {
                    return Err(invalid_typmod(format!(
                        "length {length} must be at least 1"
                    )));
                }
                Ok(length)
            }
            OID_TIMESTAMP | OID_TIMESTAMPTZ | OID_TIME | OID_TIMETZ => {
                if modifiers.len() != 1 {
                    return Err(invalid_typmod("time type requires one precision modifier"));
                }
                let precision: i32 = modifiers[0]
                    .parse()
                    .map_err(|_| invalid_typmod("invalid time precision"))?;
                if !(0..=6).contains(&precision) {
                    return Err(invalid_typmod(format!(
                        "precision {precision} must be between 0 and 6"
                    )));
                }
                Ok(precision)
            }
            OID_INTERVAL => parse_interval_typmod(modifiers),
            _ => Err(TypeIoError::new(
                "0A000",
                format!("type OID {oid} does not support typmods"),
            )),
        }
    }

    /// Converts an encoded typmod back to its text form.
    ///
    /// A typmod of `-1` means "no typmod" and returns an empty string.
    ///
    /// # Errors
    ///
    /// Returns `0A000` for types without typmod support.
    pub fn typmod_out(oid: u32, typmod: i32) -> Result<String, TypeIoError> {
        if typmod < 0 {
            return Ok(String::new());
        }
        match oid {
            OID_NUMERIC => {
                let value = typmod - VARHDRSZ;
                let precision = (value >> 16) & 0xffff;
                let scale = value & 0xffff;
                Ok(format!("({precision},{scale})"))
            }
            OID_VARCHAR | OID_BPCHAR => Ok(format!("({})", typmod - VARHDRSZ)),
            OID_BIT | OID_VARBIT => Ok(format!("({typmod})")),
            OID_TIMESTAMP | OID_TIMESTAMPTZ | OID_TIME | OID_TIMETZ => Ok(format!("({typmod})")),
            OID_INTERVAL => Ok(describe_interval_typmod(typmod)),
            _ => Err(TypeIoError::new(
                "0A000",
                format!("type OID {oid} does not support typmods"),
            )),
        }
    }
}

/// Applies a typmod, optionally using cast truncation rules.
fn apply_typmod(
    oid: u32,
    datum: Datum,
    typmod: Option<i32>,
    truncate: bool,
) -> Result<Datum, TypeIoError> {
    let Some(typmod) = typmod else {
        return Ok(datum);
    };
    if typmod < 0 {
        return Ok(datum);
    }
    match oid {
        OID_NUMERIC => {
            let Datum::Numeric(value) = datum else {
                return Err(datum_mismatch(oid, &datum));
            };
            let encoded = typmod - VARHDRSZ;
            let precision = (encoded >> 16) & 0xffff;
            let scale = encoded & 0xffff;
            if !(1..=NUMERIC_MAX_PRECISION).contains(&precision)
                || !(0..=precision).contains(&scale)
            {
                return Err(invalid_typmod(format!(
                    "numeric typmod ({precision},{scale}) is invalid"
                )));
            }
            let rounded = round_numeric(&value, scale as i16)?;
            let integer_digits = numeric_integer_digits(&rounded);
            if integer_digits > (precision - scale) as usize {
                return Err(TypeIoError::out_of_range("numeric field overflow"));
            }
            Ok(Datum::Numeric(rounded))
        }
        OID_VARCHAR | OID_BPCHAR => {
            let Datum::Text(value) = datum else {
                return Err(datum_mismatch(oid, &datum));
            };
            let limit = (typmod - VARHDRSZ) as usize;
            let (trimmed, type_name) = if oid == OID_VARCHAR {
                (value.as_str(), "character varying")
            } else {
                (value.trim_end_matches(' '), "character")
            };
            let length = trimmed.chars().count();
            let result = if length > limit {
                if truncate {
                    trimmed.chars().take(limit).collect::<String>()
                } else {
                    return Err(TypeIoError::string_too_long(format!(
                        "value too long for type {type_name}({limit})"
                    )));
                }
            } else {
                trimmed.to_owned()
            };
            if oid == OID_BPCHAR {
                let mut padded = result;
                let current = padded.chars().count();
                padded.extend(std::iter::repeat_n(' ', limit.saturating_sub(current)));
                Ok(Datum::Text(padded))
            } else {
                Ok(Datum::Text(result))
            }
        }
        OID_BIT => {
            let Datum::Bit(value) = datum else {
                return Err(datum_mismatch(oid, &datum));
            };
            let length =
                usize::try_from(typmod).map_err(|_| invalid_typmod("invalid bit length"))?;
            if length == 0 {
                return Err(invalid_typmod("bit length must be at least 1"));
            }
            if truncate {
                Ok(Datum::Bit(value.resize(length)))
            } else if value.length() != length {
                Err(TypeIoError::new(
                    "22026",
                    format!(
                        "bit string length {} does not match type bit({length})",
                        value.length()
                    ),
                ))
            } else {
                Ok(Datum::Bit(value))
            }
        }
        OID_VARBIT => {
            let Datum::VarBit(value) = datum else {
                return Err(datum_mismatch(oid, &datum));
            };
            let length =
                usize::try_from(typmod).map_err(|_| invalid_typmod("invalid bit length"))?;
            if length == 0 {
                return Err(invalid_typmod("bit length must be at least 1"));
            }
            if value.length() > length {
                if truncate {
                    Ok(Datum::VarBit(value.resize(length)))
                } else {
                    Err(TypeIoError::string_too_long(format!(
                        "bit string too long for type bit varying({length})"
                    )))
                }
            } else {
                Ok(Datum::VarBit(value))
            }
        }
        OID_TIMESTAMP => {
            let Datum::Timestamp(value) = datum else {
                return Err(datum_mismatch(oid, &datum));
            };
            let precision = u32::try_from(typmod).map_err(|_| invalid_typmod("time precision"))?;
            if precision > 6 {
                return Err(invalid_typmod(format!(
                    "precision {precision} must be between 0 and 6"
                )));
            }
            Ok(Datum::Timestamp(Timestamp::from_micros(round_micros(
                value.micros(),
                precision,
            )?)))
        }
        OID_TIMESTAMPTZ => {
            let Datum::TimestampTz(value) = datum else {
                return Err(datum_mismatch(oid, &datum));
            };
            let precision = u32::try_from(typmod).map_err(|_| invalid_typmod("time precision"))?;
            if precision > 6 {
                return Err(invalid_typmod(format!(
                    "precision {precision} must be between 0 and 6"
                )));
            }
            Ok(Datum::TimestampTz(TimestampTz::from_micros(round_micros(
                value.micros(),
                precision,
            )?)))
        }
        OID_TIME => {
            let Datum::Time(value) = datum else {
                return Err(datum_mismatch(oid, &datum));
            };
            let precision = u32::try_from(typmod).map_err(|_| invalid_typmod("time precision"))?;
            if precision > 6 {
                return Err(invalid_typmod(format!(
                    "precision {precision} must be between 0 and 6"
                )));
            }
            Ok(Datum::Time(
                Time::from_micros(round_micros(value.micros(), precision)?)
                    .map_err(|error| convert_type_error(oid, error))?,
            ))
        }
        OID_TIMETZ => {
            let Datum::TimeTz(value) = datum else {
                return Err(datum_mismatch(oid, &datum));
            };
            let precision = u32::try_from(typmod).map_err(|_| invalid_typmod("time precision"))?;
            if precision > 6 {
                return Err(invalid_typmod(format!(
                    "precision {precision} must be between 0 and 6"
                )));
            }
            Ok(Datum::TimeTz(
                TimeTz::from_micros(
                    round_micros(value.micros(), precision)?,
                    value.offset_seconds(),
                )
                .map_err(|error| convert_type_error(oid, error))?,
            ))
        }
        OID_INTERVAL => {
            let Datum::Interval(value) = datum else {
                return Err(datum_mismatch(oid, &datum));
            };
            apply_interval_typmod(value, typmod).map(Datum::Interval)
        }
        _ => Err(TypeIoError::new(
            "0A000",
            format!("type OID {oid} does not support typmods"),
        )),
    }
}

/// Rounds a numeric to `scale` decimal places, half away from zero.
fn round_numeric(value: &Numeric, scale: i16) -> Result<Numeric, TypeIoError> {
    let scale = u16::try_from(scale).map_err(|_| invalid_typmod("negative numeric scale"))?;
    value.round(scale).map_err(type_error)
}

/// Counts integer digits in a numeric.
fn numeric_integer_digits(value: &Numeric) -> usize {
    if !value.is_finite() || value.is_zero() || value.weight() < 0 {
        return 0;
    }
    let first = value.digits().first().copied().unwrap_or(0);
    let first_length = first.to_string().len();
    (i32::from(value.weight()) * 4 + first_length as i32) as usize
}

/// Rounds microseconds to `precision` fractional decimal digits.
fn round_micros(micros: i64, precision: u32) -> Result<i64, TypeIoError> {
    if precision >= 6 {
        return Ok(micros);
    }
    let factor = 10i64.pow(6 - precision);
    let magnitude = micros.unsigned_abs();
    let quotient = magnitude / factor as u64;
    let remainder = magnitude % factor as u64;
    let rounded = if remainder * 2 >= factor as u64 {
        quotient + 1
    } else {
        quotient
    };
    let value = i128::from(rounded) * i128::from(factor);
    let value =
        i64::try_from(value).map_err(|_| TypeIoError::out_of_range("timestamp out of range"))?;
    Ok(if micros < 0 { -value } else { value })
}

/// Parses an interval field-list typmod.
fn parse_interval_typmod(modifiers: &[&str]) -> Result<i32, TypeIoError> {
    let mut mask = 0i32;
    let mut precision = INTERVAL_FULL_RANGE as u16;
    for modifier in modifiers {
        match modifier.to_ascii_lowercase().as_str() {
            "year" | "years" | "y" => mask |= INTERVAL_MASK_YEAR,
            "month" | "months" | "mon" | "mons" => mask |= INTERVAL_MASK_MONTH,
            "day" | "days" | "d" => mask |= INTERVAL_MASK_DAY,
            "hour" | "hours" | "h" => mask |= INTERVAL_MASK_HOUR,
            "minute" | "minutes" | "min" | "mins" => mask |= INTERVAL_MASK_MINUTE,
            "second" | "seconds" | "sec" | "secs" => mask |= INTERVAL_MASK_SECOND,
            "to" => {}
            other => {
                let value: u16 = other
                    .parse()
                    .map_err(|_| invalid_typmod(format!("invalid interval field {other:?}")))?;
                if value > 6 {
                    return Err(invalid_typmod(format!(
                        "interval precision {value} must be between 0 and 6"
                    )));
                }
                precision = value;
            }
        }
    }
    if mask == 0 {
        mask = INTERVAL_FULL_RANGE;
    }
    Ok(((mask & 0x7FFF) << 16) | i32::from(precision))
}

/// Describes an interval typmod.
fn describe_interval_typmod(typmod: i32) -> String {
    let mask = (typmod >> 16) & 0x7FFF;
    let precision = typmod & 0xFFFF;
    let mut fields = Vec::new();
    if mask & INTERVAL_MASK_YEAR != 0 {
        fields.push("year");
    }
    if mask & INTERVAL_MASK_MONTH != 0 {
        fields.push("month");
    }
    if mask & INTERVAL_MASK_DAY != 0 {
        fields.push("day");
    }
    if mask & INTERVAL_MASK_HOUR != 0 {
        fields.push("hour");
    }
    if mask & INTERVAL_MASK_MINUTE != 0 {
        fields.push("minute");
    }
    if mask & INTERVAL_MASK_SECOND != 0 {
        fields.push("second");
    }
    let fields = fields.join(" to ");
    if precision == u16::MAX as i32 {
        fields
    } else if fields.is_empty() {
        format!("({precision})")
    } else {
        format!("{fields}({precision})")
    }
}

/// Applies interval field and precision restrictions.
fn apply_interval_typmod(value: Interval, typmod: i32) -> Result<Interval, TypeIoError> {
    let mask = (typmod >> 16) & 0x7FFF;
    let precision = (typmod & 0xFFFF) as u32;
    let mut result = value;
    if mask & (INTERVAL_MASK_YEAR | INTERVAL_MASK_MONTH) == 0 {
        result.months = 0;
    }
    if mask & INTERVAL_MASK_DAY == 0 {
        result.days = 0;
    }
    let has_time = mask & (INTERVAL_MASK_HOUR | INTERVAL_MASK_MINUTE | INTERVAL_MASK_SECOND) != 0;
    if !has_time {
        result.micros = 0;
    } else if mask & INTERVAL_MASK_SECOND != 0 {
        result.micros = round_micros(result.micros, precision)?;
    } else if mask & INTERVAL_MASK_MINUTE != 0 {
        result.micros = round_micros(result.micros, 0)? / 60_000_000 * 60_000_000;
    } else {
        result.micros = round_micros(result.micros, 0)? / 3_600_000_000 * 3_600_000_000;
    }
    Ok(result)
}

/// Parses a PostgreSQL boolean literal.
fn parse_bool(text: &str) -> Result<bool, TypeIoError> {
    let value = text.trim().to_ascii_lowercase();
    match value.as_str() {
        "t" | "true" | "y" | "yes" | "on" | "1" => Ok(true),
        "f" | "false" | "n" | "no" | "off" | "0" => Ok(false),
        _ => Err(TypeIoError::invalid_input(format!(
            "invalid input syntax for type boolean: {text:?}"
        ))),
    }
}

/// Parses a signed integer and maps overflow to `22003`.
fn parse_int<T>(text: &str, oid: u32) -> Result<T, TypeIoError>
where
    T: FromStr,
{
    let trimmed = text.trim();
    let normalized = normalize_integer_separators(trimmed);
    let candidate = normalized.as_deref().unwrap_or(trimmed);
    candidate.parse::<T>().map_err(|_| {
        let digits = trimmed
            .strip_prefix('+')
            .or_else(|| trimmed.strip_prefix('-'))
            .unwrap_or(trimmed);
        let is_digits = !digits.is_empty()
            && digits.bytes().all(|byte| byte.is_ascii_digit() || byte == b'_');
        if is_digits && has_valid_digit_separators(digits) {
            TypeIoError::out_of_range(format!(
                "value {trimmed:?} is out of range for type {}",
                type_label(oid)
            ))
        } else {
            invalid_for(oid, text)
        }
    })
}

/// Removes valid underscore digit separators from an integer literal.
fn normalize_integer_separators(text: &str) -> Option<String> {
    if !text.as_bytes().contains(&b'_') {
        return None;
    }
    let digits = text
        .strip_prefix('+')
        .or_else(|| text.strip_prefix('-'))
        .unwrap_or(text);
    if !has_valid_digit_separators(digits) {
        return None;
    }
    Some(text.chars().filter(|ch| *ch != '_').collect())
}

/// Validates underscore placement: only between ASCII digits.
fn has_valid_digit_separators(digits: &str) -> bool {
    if digits.is_empty() {
        return false;
    }
    let bytes = digits.as_bytes();
    let mut saw_digit = false;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'0'..=b'9' => {
                saw_digit = true;
                index += 1;
            }
            b'_' => {
                let prev_digit = index > 0 && bytes[index - 1].is_ascii_digit();
                let next_digit = bytes.get(index + 1).is_some_and(|b| b.is_ascii_digit());
                if !prev_digit || !next_digit {
                    return false;
                }
                index += 1;
            }
            _ => return false,
        }
    }
    saw_digit
}

fn is_float_infinity_literal(text: &str) -> bool {
    matches!(
        text.trim().to_ascii_lowercase().as_str(),
        "infinity" | "+infinity" | "-infinity" | "inf" | "+inf" | "-inf"
    )
}

fn is_nonzero_float_literal(text: &str) -> bool {
    let trimmed = text.trim();
    let without_sign = trimmed
        .strip_prefix('+')
        .or_else(|| trimmed.strip_prefix('-'))
        .unwrap_or(trimmed);
    let mantissa = without_sign
        .split_once(['e', 'E'])
        .map_or(without_sign, |(mantissa, _)| mantissa);
    mantissa.bytes().any(|b| matches!(b, b'1'..=b'9'))
}

/// Parses a float4 value.
fn parse_float4(text: &str) -> Result<Datum, TypeIoError> {
    let trimmed = text.trim();
    let value: f32 = trimmed
        .parse()
        .map_err(|_| invalid_for(OID_FLOAT4, text))?;
    if value.is_infinite() && !is_float_infinity_literal(trimmed) {
        return Err(TypeIoError::out_of_range(format!(
            "{trimmed:?} is out of range for type real"
        )));
    }
    if value == 0.0 && is_nonzero_float_literal(trimmed) {
        return Err(TypeIoError::out_of_range(format!(
            "{trimmed:?} is out of range for type real"
        )));
    }
    Ok(Datum::Float4(value))
}

/// Parses a float8 value.
fn parse_float8(text: &str) -> Result<Datum, TypeIoError> {
    let trimmed = text.trim();
    let value: f64 = trimmed
        .parse()
        .map_err(|_| invalid_for(OID_FLOAT8, text))?;
    if value.is_infinite() && !is_float_infinity_literal(trimmed) {
        return Err(TypeIoError::out_of_range(format!(
            "{trimmed:?} is out of range for type double precision"
        )));
    }
    if value == 0.0 && is_nonzero_float_literal(trimmed) {
        return Err(TypeIoError::out_of_range(format!(
            "{trimmed:?} is out of range for type double precision"
        )));
    }
    Ok(Datum::Float8(value))
}

/// Decodes PostgreSQL bytea text in hexadecimal or traditional escape format.
///
/// The caller must validate and convert the client encoding before calling
/// this function. Non-UTF-8 bytes are retained, as required for SQL_ASCII.
///
/// # Errors
///
/// Returns `22021` for a NUL in the input, `22023` for malformed hexadecimal,
/// or `22P02` for a malformed traditional escape.
pub fn decode_bytea_text(input: &[u8]) -> Result<Vec<u8>, TypeIoError> {
    if input.contains(&0) {
        return Err(TypeIoError::new("22021", "NUL byte in bytea text"));
    }

    if let Some(hex) = input.strip_prefix(b"\\x") {
        let mut out = Vec::with_capacity(hex.len() / 2);
        let mut index = 0;
        while index < hex.len() {
            if matches!(hex[index], b' ' | b'\t' | b'\n' | b'\r') {
                index += 1;
                continue;
            }
            let high = bytea_hex_digit(hex[index])
                .ok_or_else(|| TypeIoError::new("22023", "invalid hexadecimal digit"))?;
            index += 1;
            let low = *hex.get(index).ok_or_else(|| {
                TypeIoError::new("22023", "invalid hexadecimal data: odd number of digits")
            })?;
            let low = bytea_hex_digit(low)
                .ok_or_else(|| TypeIoError::new("22023", "invalid hexadecimal digit"))?;
            out.push(high << 4 | low);
            index += 1;
        }
        return Ok(out);
    }

    let mut out = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        if input[index] != b'\\' {
            out.push(input[index]);
            index += 1;
        } else if input.get(index + 1) == Some(&b'\\') {
            out.push(b'\\');
            index += 2;
        } else if let Some(
            &[
                first @ b'0'..=b'3',
                second @ b'0'..=b'7',
                third @ b'0'..=b'7',
            ],
        ) = input.get(index + 1..index + 4)
        {
            out.push((first - b'0') * 64 + (second - b'0') * 8 + (third - b'0'));
            index += 4;
        } else {
            return Err(TypeIoError::invalid_input(
                "invalid input syntax for type bytea",
            ));
        }
    }
    Ok(out)
}

fn bytea_hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Maps a [`JsonError`] to a [`TypeIoError`].
fn convert_json_error(error: JsonError) -> TypeIoError {
    match error {
        JsonError::Parse { position, message } => TypeIoError::invalid_input(format!(
            "invalid input syntax for type json at byte {position}: {message}"
        )),
        JsonError::DepthExceeded => TypeIoError::invalid_input("JSON nesting depth exceeded"),
        JsonError::Unsupported => TypeIoError::new("0A000", "unsupported JSON operation"),
    }
}

/// Maps a [`TypeError`] for `oid` to a [`TypeIoError`].
fn convert_type_error(oid: u32, error: TypeError) -> TypeIoError {
    match error {
        TypeError::InvalidInput(message) => TypeIoError::invalid_input(format!(
            "invalid input syntax for type {}: {message}",
            type_label(oid)
        )),
        TypeError::OutOfRange(message) => TypeIoError::out_of_range(message),
        TypeError::NumericOverflow => TypeIoError::out_of_range("numeric field overflow"),
        TypeError::Scale(message) => TypeIoError::out_of_range(message),
        TypeError::DivisionByZero => TypeIoError::new("22012", "division by zero"),
        TypeError::TimeZoneOutOfRange(message) => TypeIoError::new(
            "22009",
            format!("time zone displacement out of range: \"{message}\""),
        ),
    }
}

/// Maps a text-input [`TypeError`] to PostgreSQL's message and SQLSTATE for
/// `oid`.
fn convert_text_error(oid: u32, text: &str, error: TypeError) -> TypeIoError {
    let label = type_label(oid);
    match oid {
        OID_DATE | OID_TIME | OID_TIMESTAMP | OID_TIMESTAMPTZ => match error {
            TypeError::InvalidInput(_) => TypeIoError::new(
                "22007",
                format!("invalid input syntax for type {label}: {text:?}"),
            ),
            TypeError::OutOfRange(_) => TypeIoError::new(
                "22008",
                format!("date/time field value out of range: {text:?}"),
            ),
            other => convert_type_error(oid, other),
        },
        OID_TIMETZ => match error {
            TypeError::InvalidInput(_) => TypeIoError::new(
                "22007",
                format!("invalid input syntax for type {label}: {text:?}"),
            ),
            TypeError::OutOfRange(_) => TypeIoError::new(
                "22008",
                format!("date/time field value out of range: {text:?}"),
            ),
            TypeError::TimeZoneOutOfRange(_) => TypeIoError::new(
                "22009",
                format!("time zone displacement out of range: {text:?}"),
            ),
            other => convert_type_error(oid, other),
        },
        OID_INTERVAL => match error {
            TypeError::NumericOverflow => TypeIoError::out_of_range("interval out of range"),
            _ => TypeIoError::new(
                "22007",
                format!("invalid input syntax for type {label}: {text:?}"),
            ),
        },
        OID_INET | OID_CIDR | OID_MACADDR | OID_MACADDR8 => match error {
            TypeError::InvalidInput(message)
                if oid == OID_CIDR && message.contains("host bits") =>
            {
                TypeIoError::invalid_input(format!("invalid cidr value: {text:?}"))
            }
            _ => TypeIoError::invalid_input(format!(
                "invalid input syntax for type {label}: {text:?}"
            )),
        },
        OID_MONEY => match error {
            TypeError::NumericOverflow => TypeIoError::out_of_range(format!(
                "value \"{text}\" is out of range for type money"
            )),
            _ => TypeIoError::invalid_input(format!(
                "invalid input syntax for type {label}: {text:?}"
            )),
        },
        OID_UUID | OID_BIT | OID_VARBIT => match error {
            TypeError::OutOfRange(_) | TypeError::NumericOverflow => {
                TypeIoError::out_of_range(format!("{text:?} is out of range for type {label}"))
            }
            _ => TypeIoError::invalid_input(format!(
                "invalid input syntax for type {label}: {text:?}"
            )),
        },
        OID_NUMERIC => match error {
            TypeError::InvalidInput(_) => TypeIoError::invalid_input(format!(
                "invalid input syntax for type {label}: {text:?}"
            )),
            TypeError::OutOfRange(_) => {
                TypeIoError::out_of_range("value overflows numeric format")
            }
            other => convert_type_error(oid, other),
        },
        _ => convert_type_error(oid, error),
    }
}

/// Maps a geometric parser error.
///
/// Line construction reports its own `invalid line specification` message,
/// which PostgreSQL does not wrap in the generic type-input prefix.
fn convert_geometry_error(oid: u32, error: TypeError) -> TypeIoError {
    match error {
        TypeError::InvalidInput(message) if message.starts_with("invalid line specification") => {
            TypeIoError::invalid_input(message)
        }
        other => convert_type_error(oid, other),
    }
}

/// Maps an array parser error.
fn type_error(error: TypeError) -> TypeIoError {
    match error {
        TypeError::InvalidInput(message) => TypeIoError::invalid_input(message),
        TypeError::OutOfRange(message) => TypeIoError::out_of_range(message),
        TypeError::NumericOverflow => TypeIoError::out_of_range("numeric field overflow"),
        TypeError::Scale(message) => TypeIoError::out_of_range(message),
        TypeError::DivisionByZero => TypeIoError::new("22012", "division by zero"),
        TypeError::TimeZoneOutOfRange(message) => TypeIoError::new(
            "22009",
            format!("time zone displacement out of range: {message}"),
        ),
    }
}

/// Truncates a name to PostgreSQL's 63-byte limit on a UTF-8 boundary.
fn truncate_name(text: &str) -> String {
    let mut end = text.len().min(63);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// Builds an invalid input error for `oid`.
fn invalid_for(oid: u32, text: &str) -> TypeIoError {
    TypeIoError::invalid_input(format!(
        "invalid input syntax for type {}: {text:?}",
        type_label(oid)
    ))
}

/// Builds an unknown type error.
fn unknown_oid(oid: u32) -> TypeIoError {
    TypeIoError::new("42704", format!("type with OID {oid} does not exist"))
}

/// Builds a datum/type mismatch error.
fn datum_mismatch(oid: u32, datum: &Datum) -> TypeIoError {
    TypeIoError::new(
        "42804",
        format!(
            "datum of type {} does not match type OID {oid}",
            datum.type_name()
        ),
    )
}

/// Builds an invalid typmod error.
fn invalid_typmod(message: impl Into<String>) -> TypeIoError {
    TypeIoError::new("22023", message)
}

/// Returns a short name for an OID.
fn type_label(oid: u32) -> &'static str {
    match oid {
        OID_BOOL => "boolean",
        OID_INT2 => "smallint",
        OID_INT4 => "integer",
        OID_INT8 => "bigint",
        OID_OID => "oid",
        OID_FLOAT4 => "real",
        OID_FLOAT8 => "double precision",
        OID_NUMERIC => "numeric",
        OID_TEXT => "text",
        OID_VARCHAR => "character varying",
        OID_BPCHAR => "character",
        OID_BYTEA => "bytea",
        OID_DATE => "date",
        OID_TIME => "time",
        OID_TIMETZ => "time with time zone",
        OID_TIMESTAMP => "timestamp",
        OID_TIMESTAMPTZ => "timestamp with time zone",
        OID_INTERVAL => "interval",
        OID_UUID => "uuid",
        OID_JSON => "json",
        OID_JSONB => "jsonb",
        OID_INET => "inet",
        OID_CIDR => "cidr",
        OID_MACADDR => "macaddr",
        OID_POINT => "point",
        OID_LSEG => "lseg",
        OID_PATH => "path",
        OID_BOX => "box",
        OID_POLYGON => "polygon",
        OID_LINE => "line",
        OID_CIRCLE => "circle",
        OID_MONEY => "money",
        OID_MACADDR8 => "macaddr8",
        OID_BIT => "bit",
        OID_VARBIT => "bit varying",
        OID_NAME => "name",
        OID_CHAR => "\"char\"",
        OID_PG_LSN => "pg_lsn",
        OID_TSVECTOR => "tsvector",
        OID_TSQUERY => "tsquery",
        OID_JSONPATH => "jsonpath",
        OID_XML => "xml",
        _ => "unknown",
    }
}

/// Maps an array type OID to its element OID.
#[must_use]
pub fn array_element_oid(oid: u32) -> Option<u32> {
    Some(match oid {
        OID_BOOL_ARRAY => OID_BOOL,
        OID_BYTEA_ARRAY => OID_BYTEA,
        OID_CHAR_ARRAY => OID_CHAR,
        OID_NAME_ARRAY => OID_NAME,
        OID_INT2_ARRAY => OID_INT2,
        OID_INT4_ARRAY => OID_INT4,
        OID_TEXT_ARRAY => OID_TEXT,
        OID_INT8_ARRAY => OID_INT8,
        OID_FLOAT4_ARRAY => OID_FLOAT4,
        OID_FLOAT8_ARRAY => OID_FLOAT8,
        OID_OID_ARRAY => OID_OID,
        OID_JSON_ARRAY => OID_JSON,
        OID_JSONB_ARRAY => OID_JSONB,
        OID_DATE_ARRAY => OID_DATE,
        OID_TIME_ARRAY => OID_TIME,
        OID_TIMETZ_ARRAY => OID_TIMETZ,
        OID_TIMESTAMP_ARRAY => OID_TIMESTAMP,
        OID_TIMESTAMPTZ_ARRAY => OID_TIMESTAMPTZ,
        OID_INTERVAL_ARRAY => OID_INTERVAL,
        OID_NUMERIC_ARRAY => OID_NUMERIC,
        OID_UUID_ARRAY => OID_UUID,
        OID_INET_ARRAY => OID_INET,
        OID_CIDR_ARRAY => OID_CIDR,
        OID_MACADDR_ARRAY => OID_MACADDR,
        OID_INT4RANGE_ARRAY => OID_INT4RANGE,
        OID_INT8RANGE_ARRAY => OID_INT8RANGE,
        OID_NUMRANGE_ARRAY => OID_NUMRANGE,
        OID_DATERANGE_ARRAY => OID_DATERANGE,
        OID_TSRANGE_ARRAY => OID_TSRANGE,
        _ => return None,
    })
}

/// Maps an element type OID to its one-dimensional array type OID.
///
/// Returns `None` when no array type is known for the element.
#[must_use]
pub fn array_type_oid(element: u32) -> Option<u32> {
    Some(match element {
        OID_BOOL => OID_BOOL_ARRAY,
        OID_BYTEA => OID_BYTEA_ARRAY,
        OID_CHAR => OID_CHAR_ARRAY,
        OID_NAME => OID_NAME_ARRAY,
        OID_INT2 => OID_INT2_ARRAY,
        OID_INT4 => OID_INT4_ARRAY,
        OID_TEXT => OID_TEXT_ARRAY,
        OID_INT8 => OID_INT8_ARRAY,
        OID_FLOAT4 => OID_FLOAT4_ARRAY,
        OID_FLOAT8 => OID_FLOAT8_ARRAY,
        OID_OID => OID_OID_ARRAY,
        OID_JSON => OID_JSON_ARRAY,
        OID_JSONB => OID_JSONB_ARRAY,
        OID_DATE => OID_DATE_ARRAY,
        OID_TIME => OID_TIME_ARRAY,
        OID_TIMETZ => OID_TIMETZ_ARRAY,
        OID_TIMESTAMP => OID_TIMESTAMP_ARRAY,
        OID_TIMESTAMPTZ => OID_TIMESTAMPTZ_ARRAY,
        OID_INTERVAL => OID_INTERVAL_ARRAY,
        OID_NUMERIC => OID_NUMERIC_ARRAY,
        OID_UUID => OID_UUID_ARRAY,
        OID_INET => OID_INET_ARRAY,
        OID_CIDR => OID_CIDR_ARRAY,
        OID_MACADDR => OID_MACADDR_ARRAY,
        _ => return None,
    })
}

/// A bounds-checked big-endian binary reader.
struct Reader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    /// Creates a reader over `bytes`.
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    /// Returns whether all bytes were consumed.
    fn is_empty(&self) -> bool {
        self.position == self.bytes.len()
    }

    /// Returns the number of unread bytes.
    fn remaining(&self) -> usize {
        self.bytes.len() - self.position
    }

    /// Reads exactly `length` bytes.
    fn read_exact(&mut self, length: usize) -> Result<&'a [u8], TypeIoError> {
        let end = self
            .position
            .checked_add(length)
            .ok_or_else(|| TypeIoError::invalid_input("binary length overflow"))?;
        let slice = self
            .bytes
            .get(self.position..end)
            .ok_or_else(|| TypeIoError::invalid_input("insufficient binary data"))?;
        self.position = end;
        Ok(slice)
    }

    /// Reads the remaining bytes.
    fn read_remaining(&mut self) -> &'a [u8] {
        let remaining = &self.bytes[self.position..];
        self.position = self.bytes.len();
        remaining
    }

    /// Reads one byte.
    fn read_u8(&mut self) -> Result<u8, TypeIoError> {
        Ok(self.read_exact(1)?[0])
    }

    /// Reads a big-endian signed 16-bit integer.
    fn read_i16(&mut self) -> Result<i16, TypeIoError> {
        let bytes = self.read_exact(2)?;
        Ok(i16::from_be_bytes([bytes[0], bytes[1]]))
    }

    /// Reads a big-endian unsigned 16-bit integer.
    fn read_u16(&mut self) -> Result<u16, TypeIoError> {
        let bytes = self.read_exact(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    /// Reads a big-endian signed 32-bit integer.
    fn read_i32(&mut self) -> Result<i32, TypeIoError> {
        let bytes = self.read_exact(4)?;
        Ok(i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    /// Reads a big-endian unsigned 32-bit integer.
    fn read_u32(&mut self) -> Result<u32, TypeIoError> {
        let bytes = self.read_exact(4)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    /// Reads a big-endian signed 64-bit integer.
    fn read_i64(&mut self) -> Result<i64, TypeIoError> {
        let bytes = self.read_exact(8)?;
        Ok(i64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    /// Reads a big-endian unsigned 64-bit integer.
    fn read_u64(&mut self) -> Result<u64, TypeIoError> {
        let bytes = self.read_exact(8)?;
        Ok(u64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    /// Reads a big-endian IEEE 754 double.
    fn read_f64(&mut self) -> Result<f64, TypeIoError> {
        Ok(f64::from_bits(self.read_u64()?))
    }

    /// Reads UTF-8 text until the end.
    fn read_text(&mut self) -> Result<String, TypeIoError> {
        let bytes = self.read_remaining();
        String::from_utf8(bytes.to_vec())
            .map_err(|_| TypeIoError::invalid_input("invalid UTF-8 in binary text value"))
    }

    /// Reads a NUL-terminated UTF-8 string.
    fn read_cstring(&mut self) -> Result<String, TypeIoError> {
        let rest = &self.bytes[self.position..];
        let end = rest
            .iter()
            .position(|byte| *byte == 0)
            .ok_or_else(|| TypeIoError::invalid_input("unterminated binary string"))?;
        let text = String::from_utf8(rest[..end].to_vec())
            .map_err(|_| TypeIoError::invalid_input("invalid UTF-8 in binary string"))?;
        self.position += end + 1;
        Ok(text)
    }
}

/// Encodes an oidvector as a count followed by OIDs.
fn encode_oid_vector(value: &OidVector) -> Result<Vec<u8>, TypeIoError> {
    let count = i32::try_from(value.0.len())
        .map_err(|_| TypeIoError::out_of_range("oidvector is too long"))?;
    let mut bytes = count.to_be_bytes().to_vec();
    for oid in &value.0 {
        bytes.extend_from_slice(&oid.to_be_bytes());
    }
    Ok(bytes)
}

/// Decodes an oidvector.
fn decode_oid_vector(reader: &mut Reader<'_>) -> Result<OidVector, TypeIoError> {
    let count = reader.read_i32()?;
    if count < 0 {
        return Err(TypeIoError::invalid_input("negative oidvector length"));
    }
    let count = count as usize;
    if count > reader.remaining() / 4 {
        return Err(TypeIoError::invalid_input("truncated oidvector"));
    }
    let mut values = Vec::with_capacity(count);
    for _ in 0..count {
        values.push(reader.read_u32()?);
    }
    Ok(OidVector(values))
}

/// Encodes an int2vector as a count followed by values.
fn encode_int2_vector(value: &Int2Vector) -> Result<Vec<u8>, TypeIoError> {
    let count = i32::try_from(value.0.len())
        .map_err(|_| TypeIoError::out_of_range("int2vector is too long"))?;
    let mut bytes = count.to_be_bytes().to_vec();
    for item in &value.0 {
        bytes.extend_from_slice(&item.to_be_bytes());
    }
    Ok(bytes)
}

/// Decodes an int2vector.
fn decode_int2_vector(reader: &mut Reader<'_>) -> Result<Int2Vector, TypeIoError> {
    let count = reader.read_i32()?;
    if count < 0 {
        return Err(TypeIoError::invalid_input("negative int2vector length"));
    }
    let count = count as usize;
    if count > reader.remaining() / 2 {
        return Err(TypeIoError::invalid_input("truncated int2vector"));
    }
    let mut values = Vec::with_capacity(count);
    for _ in 0..count {
        values.push(reader.read_i16()?);
    }
    Ok(Int2Vector(values))
}

/// Encodes a tsvector in PostgreSQL's binary format.
fn encode_tsvector(value: &TsVector) -> Result<Vec<u8>, TypeIoError> {
    let count = i32::try_from(value.lexemes().len())
        .map_err(|_| TypeIoError::out_of_range("tsvector is too large"))?;
    let mut bytes = count.to_be_bytes().to_vec();
    for lexeme in value.lexemes() {
        bytes.extend_from_slice(lexeme.word.as_bytes());
        bytes.push(0);
        let npos = u16::try_from(lexeme.positions.len())
            .map_err(|_| TypeIoError::out_of_range("tsvector has too many positions"))?;
        bytes.extend_from_slice(&npos.to_be_bytes());
        for (position, weight) in &lexeme.positions {
            let packed = (u16::from(weight_code(*weight)) << 14) | (*position & 0x3fff);
            bytes.extend_from_slice(&packed.to_be_bytes());
        }
    }
    Ok(bytes)
}

/// Decodes a binary tsvector.
fn decode_tsvector(reader: &mut Reader<'_>) -> Result<TsVector, TypeIoError> {
    let count = reader.read_i32()?;
    if count < 0 || count as usize > reader.remaining() {
        return Err(TypeIoError::invalid_input("invalid tsvector size"));
    }
    let mut lexemes = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let word = reader.read_cstring()?;
        if word.is_empty() {
            return Err(TypeIoError::invalid_input("empty tsvector lexeme"));
        }
        let npos = reader.read_u16()? as usize;
        if npos > crate::tsvector::MAX_POSITIONS {
            return Err(TypeIoError::invalid_input(
                "tsvector has too many positions",
            ));
        }
        let mut positions = Vec::with_capacity(npos);
        for _ in 0..npos {
            let packed = reader.read_u16()?;
            let position = packed & 0x3fff;
            if position == 0 {
                return Err(TypeIoError::invalid_input("invalid tsvector position"));
            }
            let weight = weight_from_code((packed >> 14) as u8)
                .ok_or_else(|| TypeIoError::invalid_input("invalid tsvector weight"))?;
            positions.push((position, weight));
        }
        lexemes.push(crate::tsvector::TsLexeme { word, positions });
    }
    Ok(TsVector::from_lexemes(lexemes))
}

/// Returns the binary weight code for a tsvector weight.
fn weight_code(weight: Weight) -> u8 {
    match weight {
        Weight::A => 3,
        Weight::B => 2,
        Weight::C => 1,
        Weight::D => 0,
    }
}

/// Decodes a binary tsvector weight code.
fn weight_from_code(code: u8) -> Option<Weight> {
    match code {
        3 => Some(Weight::A),
        2 => Some(Weight::B),
        1 => Some(Weight::C),
        0 => Some(Weight::D),
        _ => None,
    }
}

/// tsquery item type: operand.
const QI_VAL: u8 = 1;
/// tsquery item type: operator.
const QI_OPR: u8 = 2;
/// tsquery operator: NOT.
const OP_NOT: u8 = 1;
/// tsquery operator: AND.
const OP_AND: u8 = 2;
/// tsquery operator: OR.
const OP_OR: u8 = 3;
/// tsquery operator: phrase.
const OP_PHRASE: u8 = 4;

/// Encodes a tsquery in PostgreSQL's postfix binary format.
fn encode_tsquery(value: &TsQuery) -> Result<Vec<u8>, TypeIoError> {
    if matches!(value, TsQuery::Empty) {
        return Ok(0i32.to_be_bytes().to_vec());
    }
    let mut body = Vec::new();
    let mut count = 0i32;
    encode_tsquery_item(value, &mut body, &mut count)?;
    let mut bytes = count.to_be_bytes().to_vec();
    bytes.extend_from_slice(&body);
    Ok(bytes)
}

/// Encodes one tsquery item in postfix order.
fn encode_tsquery_item(
    value: &TsQuery,
    body: &mut Vec<u8>,
    count: &mut i32,
) -> Result<(), TypeIoError> {
    match value {
        TsQuery::Empty => Err(TypeIoError::invalid_input("empty tsquery cannot be nested")),
        TsQuery::Lexeme(lexeme) => {
            *count += 1;
            body.push(QI_VAL);
            body.push(weight_mask(&lexeme.weights));
            body.push(u8::from(lexeme.prefix));
            body.extend_from_slice(lexeme.word.as_bytes());
            body.push(0);
            Ok(())
        }
        TsQuery::And(left, right) => {
            encode_tsquery_item(left, body, count)?;
            encode_tsquery_item(right, body, count)?;
            *count += 1;
            body.push(QI_OPR);
            body.push(OP_AND);
            Ok(())
        }
        TsQuery::Or(left, right) => {
            encode_tsquery_item(left, body, count)?;
            encode_tsquery_item(right, body, count)?;
            *count += 1;
            body.push(QI_OPR);
            body.push(OP_OR);
            Ok(())
        }
        TsQuery::Not(operand) => {
            encode_tsquery_item(operand, body, count)?;
            *count += 1;
            body.push(QI_OPR);
            body.push(OP_NOT);
            Ok(())
        }
        TsQuery::Phrase {
            distance,
            left,
            right,
        } => {
            encode_tsquery_item(left, body, count)?;
            encode_tsquery_item(right, body, count)?;
            *count += 1;
            body.push(QI_OPR);
            body.push(OP_PHRASE);
            body.extend_from_slice(&distance.to_be_bytes());
            Ok(())
        }
    }
}

/// Encodes a lexeme weight list as PostgreSQL's bit mask.
fn weight_mask(weights: &[Weight]) -> u8 {
    weights.iter().fold(0u8, |mask, weight| {
        mask | match weight {
            Weight::A => 1 << 3,
            Weight::B => 1 << 2,
            Weight::C => 1 << 1,
            Weight::D => 1,
        }
    })
}

/// Decodes PostgreSQL's lexeme weight mask.
fn weights_from_mask(mask: u8) -> Vec<Weight> {
    let mut weights = Vec::new();
    if mask & (1 << 3) != 0 {
        weights.push(Weight::A);
    }
    if mask & (1 << 2) != 0 {
        weights.push(Weight::B);
    }
    if mask & (1 << 1) != 0 {
        weights.push(Weight::C);
    }
    if mask & 1 != 0 {
        weights.push(Weight::D);
    }
    weights
}

/// Decodes a tsquery from PostgreSQL's postfix binary format.
fn decode_tsquery(reader: &mut Reader<'_>) -> Result<TsQuery, TypeIoError> {
    let count = reader.read_i32()?;
    if count < 0 || count as usize > reader.remaining() {
        return Err(TypeIoError::invalid_input("invalid tsquery size"));
    }
    if count == 0 {
        return Ok(TsQuery::Empty);
    }
    let mut stack = Vec::new();
    for _ in 0..count {
        match reader.read_u8()? {
            QI_VAL => {
                let mask = reader.read_u8()?;
                if mask & !0x0f != 0 {
                    return Err(TypeIoError::invalid_input("invalid tsquery weight mask"));
                }
                let prefix = reader.read_u8()?;
                if prefix > 1 {
                    return Err(TypeIoError::invalid_input("invalid tsquery prefix flag"));
                }
                let word = reader.read_cstring()?;
                if word.is_empty() {
                    return Err(TypeIoError::invalid_input("empty tsquery operand"));
                }
                stack.push(TsQuery::Lexeme(TsQueryLexeme {
                    word,
                    weights: weights_from_mask(mask),
                    prefix: prefix == 1,
                }));
            }
            QI_OPR => match reader.read_u8()? {
                OP_NOT => {
                    let operand = stack
                        .pop()
                        .ok_or_else(|| TypeIoError::invalid_input("missing tsquery NOT operand"))?;
                    stack.push(TsQuery::Not(Box::new(operand)));
                }
                OP_AND | OP_OR => {
                    let operator = reader.bytes[reader.position - 1];
                    let right = stack.pop().ok_or_else(|| {
                        TypeIoError::invalid_input("missing tsquery right operand")
                    })?;
                    let left = stack.pop().ok_or_else(|| {
                        TypeIoError::invalid_input("missing tsquery left operand")
                    })?;
                    stack.push(if operator == OP_AND {
                        TsQuery::And(Box::new(left), Box::new(right))
                    } else {
                        TsQuery::Or(Box::new(left), Box::new(right))
                    });
                }
                OP_PHRASE => {
                    let distance = reader.read_i16()?;
                    if distance <= 0 {
                        return Err(TypeIoError::invalid_input(
                            "invalid tsquery phrase distance",
                        ));
                    }
                    let right = stack.pop().ok_or_else(|| {
                        TypeIoError::invalid_input("missing tsquery right operand")
                    })?;
                    let left = stack.pop().ok_or_else(|| {
                        TypeIoError::invalid_input("missing tsquery left operand")
                    })?;
                    stack.push(TsQuery::Phrase {
                        distance: distance as u16,
                        left: Box::new(left),
                        right: Box::new(right),
                    });
                }
                _ => return Err(TypeIoError::invalid_input("invalid tsquery operator")),
            },
            _ => return Err(TypeIoError::invalid_input("invalid tsquery item type")),
        }
    }
    if stack.len() != 1 {
        return Err(TypeIoError::invalid_input(
            "tsquery does not reduce to one expression",
        ));
    }
    Ok(stack.pop().unwrap_or(TsQuery::Empty))
}

/// Encodes a multirange datum.
fn encode_multirange(value: &MultirangeDatum) -> Result<Vec<u8>, TypeIoError> {
    match value {
        MultirangeDatum::Int4(multirange) => encode_multirange_parts(multirange, encode_int4_range),
        MultirangeDatum::Int8(multirange) => encode_multirange_parts(multirange, encode_int8_range),
        MultirangeDatum::Numeric(multirange) => {
            encode_multirange_parts(multirange, encode_numeric_range)
        }
        MultirangeDatum::Date(multirange) => encode_multirange_parts(multirange, encode_date_range),
        MultirangeDatum::Timestamp(multirange) => {
            encode_multirange_parts(multirange, encode_timestamp_range)
        }
        MultirangeDatum::TimestampTz(multirange) => {
            encode_multirange_parts(multirange, encode_timestamp_tz_range)
        }
    }
}

/// Encodes a multirange as a count followed by length-prefixed range values.
fn encode_multirange_parts<T, F>(
    multirange: &Multirange<T>,
    encode_range: F,
) -> Result<Vec<u8>, TypeIoError>
where
    T: Ord + Clone,
    F: Fn(&Range<T>) -> Result<Vec<u8>, TypeIoError>,
{
    let count = i32::try_from(multirange.len())
        .map_err(|_| TypeIoError::out_of_range("multirange is too large"))?;
    let mut bytes = count.to_be_bytes().to_vec();
    for range in multirange.ranges() {
        let range_bytes = encode_range(range)?;
        let length = i32::try_from(range_bytes.len())
            .map_err(|_| TypeIoError::out_of_range("multirange element is too large"))?;
        bytes.extend_from_slice(&length.to_be_bytes());
        bytes.extend_from_slice(&range_bytes);
    }
    Ok(bytes)
}

/// Decodes a multirange datum.
fn decode_multirange(oid: u32, reader: &mut Reader<'_>) -> Result<Datum, TypeIoError> {
    let count = reader.read_i32()?;
    if count < 0 || count as usize > reader.remaining() / 4 {
        return Err(TypeIoError::invalid_input("invalid multirange size"));
    }
    let count = count as usize;
    let datum = match oid {
        OID_INT4MULTIRANGE => Datum::Multirange(Box::new(MultirangeDatum::Int4(
            decode_multirange_typed(count, reader, OID_INT4RANGE, |range| match range {
                RangeDatum::Int4(range) => Ok(range),
                _ => Err(invalid_multirange()),
            })?,
        ))),
        OID_INT8MULTIRANGE => Datum::Multirange(Box::new(MultirangeDatum::Int8(
            decode_multirange_typed(count, reader, OID_INT8RANGE, |range| match range {
                RangeDatum::Int8(range) => Ok(range),
                _ => Err(invalid_multirange()),
            })?,
        ))),
        OID_NUMMULTIRANGE => Datum::Multirange(Box::new(MultirangeDatum::Numeric(
            decode_multirange_typed(count, reader, OID_NUMRANGE, |range| match range {
                RangeDatum::Numeric(range) => Ok(range),
                _ => Err(invalid_multirange()),
            })?,
        ))),
        OID_DATEMULTIRANGE => Datum::Multirange(Box::new(MultirangeDatum::Date(
            decode_multirange_typed(count, reader, OID_DATERANGE, |range| match range {
                RangeDatum::Date(range) => Ok(range),
                _ => Err(invalid_multirange()),
            })?,
        ))),
        OID_TSMULTIRANGE => Datum::Multirange(Box::new(MultirangeDatum::Timestamp(
            decode_multirange_typed(count, reader, OID_TSRANGE, |range| match range {
                RangeDatum::Timestamp(range) => Ok(range),
                _ => Err(invalid_multirange()),
            })?,
        ))),
        _ => return Err(unknown_oid(oid)),
    };
    Ok(datum)
}

/// Decodes length-prefixed range payloads into a multirange.
fn decode_multirange_typed<T, F>(
    count: usize,
    reader: &mut Reader<'_>,
    range_oid: u32,
    extract: F,
) -> Result<Multirange<T>, TypeIoError>
where
    T: Ord + Clone,
    F: Fn(RangeDatum) -> Result<Range<T>, TypeIoError>,
{
    let mut multirange = Multirange::new();
    for _ in 0..count {
        let length = reader.read_i32()?;
        if length < 0 {
            return Err(TypeIoError::invalid_input(
                "negative multirange element length",
            ));
        }
        let data = reader.read_exact(length as usize)?;
        let datum = TypeIo::from_binary(range_oid, data)?;
        let Datum::Range(range) = datum else {
            return Err(invalid_multirange());
        };
        multirange.add(extract(*range)?);
    }
    Ok(multirange)
}

/// Builds an invalid multirange error.
fn invalid_multirange() -> TypeIoError {
    TypeIoError::invalid_input("invalid multirange element type")
}

/// Encodes a bit string as an `i32` bit length followed by packed bytes.
fn encode_bit(value: &BitString) -> Result<Vec<u8>, TypeIoError> {
    let length = i32::try_from(value.length())
        .map_err(|_| TypeIoError::out_of_range("bit string is too long"))?;
    let mut bytes = length.to_be_bytes().to_vec();
    bytes.extend_from_slice(value.as_bytes());
    Ok(bytes)
}

/// Decodes a bit string from an `i32` bit length and packed bytes.
fn decode_bit(reader: &mut Reader<'_>) -> Result<BitString, TypeIoError> {
    let length = reader.read_i32()?;
    if length < 0 {
        return Err(TypeIoError::invalid_input("negative bit string length"));
    }
    let length = length as usize;
    let byte_length = length.div_ceil(8);
    let bytes = reader.read_exact(byte_length)?.to_vec();
    BitString::from_parts(length, bytes).map_err(type_error)
}

/// Appends a big-endian IEEE 754 double.
fn push_f64(output: &mut Vec<u8>, value: f64) {
    output.extend_from_slice(&value.to_bits().to_be_bytes());
}

/// Encodes a point.
fn encode_point(value: Point) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(16);
    push_f64(&mut bytes, value.x);
    push_f64(&mut bytes, value.y);
    bytes
}

/// Encodes a line.
fn encode_line(value: Line) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(24);
    for field in [value.a, value.b, value.c] {
        push_f64(&mut bytes, field);
    }
    bytes
}

/// Encodes a line segment.
fn encode_lseg(value: LineSegment) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(32);
    for point in [value.start, value.end] {
        push_f64(&mut bytes, point.x);
        push_f64(&mut bytes, point.y);
    }
    bytes
}

/// Encodes a box.
fn encode_box(value: GeoBox) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(32);
    for point in [value.high, value.low] {
        push_f64(&mut bytes, point.x);
        push_f64(&mut bytes, point.y);
    }
    bytes
}

/// Encodes a path.
fn encode_path(value: &Path) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(5 + value.points.len() * 16);
    bytes.push(u8::from(value.closed));
    bytes.extend_from_slice(&(value.points.len() as i32).to_be_bytes());
    for point in &value.points {
        push_f64(&mut bytes, point.x);
        push_f64(&mut bytes, point.y);
    }
    bytes
}

/// Encodes a polygon.
fn encode_polygon(value: &Polygon) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(4 + value.0.len() * 16);
    bytes.extend_from_slice(&(value.0.len() as i32).to_be_bytes());
    for point in &value.0 {
        push_f64(&mut bytes, point.x);
        push_f64(&mut bytes, point.y);
    }
    bytes
}

/// Encodes a circle.
fn encode_circle(value: Circle) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(24);
    push_f64(&mut bytes, value.center.x);
    push_f64(&mut bytes, value.center.y);
    push_f64(&mut bytes, value.radius);
    bytes
}

/// Decodes `count` points.
fn decode_points(reader: &mut Reader<'_>, count: i32) -> Result<Vec<Point>, TypeIoError> {
    if count < 0 || count as usize > reader.remaining() / 16 {
        return Err(TypeIoError::invalid_input("invalid number of points"));
    }
    let mut points = Vec::with_capacity(count as usize);
    for _ in 0..count {
        points.push(Point::new(reader.read_f64()?, reader.read_f64()?));
    }
    Ok(points)
}

/// Decodes a path.
fn decode_path(reader: &mut Reader<'_>) -> Result<Path, TypeIoError> {
    let closed = reader.read_u8()?;
    if closed > 1 {
        return Err(TypeIoError::invalid_input("invalid path closed flag"));
    }
    let count = reader.read_i32()?;
    Ok(Path::new(decode_points(reader, count)?, closed == 1))
}

/// Decodes a polygon.
fn decode_polygon(reader: &mut Reader<'_>) -> Result<Polygon, TypeIoError> {
    let count = reader.read_i32()?;
    Ok(Polygon(decode_points(reader, count)?))
}

/// Maximum nesting depth accepted by the JSONPath binary decoder.
const MAX_JSONPATH_DEPTH: usize = 256;

/// Encodes a JSONPath as a versioned node tree.
fn encode_jsonpath(value: &JsonPath) -> Result<Vec<u8>, TypeIoError> {
    let mut output = vec![
        1u8,
        match value.mode() {
            JsonPathMode::Lax => 0,
            JsonPathMode::Strict => 1,
        },
    ];
    let count = u16::try_from(value.steps().len())
        .map_err(|_| TypeIoError::out_of_range("JSONPath has too many steps"))?;
    output.extend_from_slice(&count.to_be_bytes());
    for step in value.steps() {
        encode_jsonpath_step(step, &mut output)?;
    }
    Ok(output)
}

/// Encodes one JSONPath step.
fn encode_jsonpath_step(step: &JsonPathStep, output: &mut Vec<u8>) -> Result<(), TypeIoError> {
    match step {
        JsonPathStep::Member(name) => {
            output.push(0);
            write_binary_string(output, name)?;
        }
        JsonPathStep::MemberWildcard => output.push(1),
        JsonPathStep::ArrayIndex(index) => {
            output.push(2);
            output.extend_from_slice(&index.to_be_bytes());
        }
        JsonPathStep::ArrayIndexes(indexes) => {
            output.push(3);
            let count = u16::try_from(indexes.len())
                .map_err(|_| TypeIoError::out_of_range("too many JSONPath indexes"))?;
            output.extend_from_slice(&count.to_be_bytes());
            for index in indexes {
                output.extend_from_slice(&index.to_be_bytes());
            }
        }
        JsonPathStep::ArrayWildcard => output.push(4),
        JsonPathStep::Recursive => output.push(5),
        JsonPathStep::Filter(expression) => {
            output.push(6);
            encode_jsonpath_expr(expression, output)?;
        }
        JsonPathStep::Method(method) => {
            output.push(7);
            output.push(match method {
                JsonPathMethod::Type => 0,
                JsonPathMethod::Size => 1,
                JsonPathMethod::Double => 2,
                JsonPathMethod::KeyValue => 3,
            });
        }
    }
    Ok(())
}

/// Encodes a JSONPath filter expression.
fn encode_jsonpath_expr(
    expression: &JsonPathExpr,
    output: &mut Vec<u8>,
) -> Result<(), TypeIoError> {
    match expression {
        JsonPathExpr::Exists(operand) => {
            output.push(0);
            encode_jsonpath_operand(operand, output)?;
        }
        JsonPathExpr::Comparison {
            left,
            operator,
            right,
        } => {
            output.push(1);
            encode_jsonpath_operand(left, output)?;
            output.push(compare_op_code(*operator));
            encode_jsonpath_operand(right, output)?;
        }
        JsonPathExpr::And(left, right) => {
            output.push(2);
            encode_jsonpath_expr(left, output)?;
            encode_jsonpath_expr(right, output)?;
        }
        JsonPathExpr::Or(left, right) => {
            output.push(3);
            encode_jsonpath_expr(left, output)?;
            encode_jsonpath_expr(right, output)?;
        }
        JsonPathExpr::Not(operand) => {
            output.push(4);
            encode_jsonpath_expr(operand, output)?;
        }
        JsonPathExpr::StartsWith { left, right } => {
            output.push(5);
            encode_jsonpath_operand(left, output)?;
            encode_jsonpath_operand(right, output)?;
        }
        JsonPathExpr::LikeRegex {
            left,
            pattern,
            flags,
        } => {
            output.push(6);
            encode_jsonpath_operand(left, output)?;
            write_binary_string(output, pattern)?;
            write_binary_string(output, flags)?;
        }
        JsonPathExpr::Literal(value) => {
            output.push(7);
            write_binary_string(output, &value.to_string())?;
        }
    }
    Ok(())
}

/// Encodes a JSONPath operand.
fn encode_jsonpath_operand(
    operand: &JsonPathOperand,
    output: &mut Vec<u8>,
) -> Result<(), TypeIoError> {
    match operand {
        JsonPathOperand::Path(path) => {
            output.push(0);
            output.push(u8::from(path.from_root));
            let count = u16::try_from(path.steps.len())
                .map_err(|_| TypeIoError::out_of_range("JSONPath reference is too long"))?;
            output.extend_from_slice(&count.to_be_bytes());
            for step in &path.steps {
                encode_jsonpath_step(step, output)?;
            }
        }
        JsonPathOperand::Literal(value) => {
            output.push(1);
            write_binary_string(output, &value.to_string())?;
        }
    }
    Ok(())
}

/// Returns the binary code for a comparison operator.
fn compare_op_code(operator: CompareOp) -> u8 {
    match operator {
        CompareOp::Equal => 0,
        CompareOp::NotEqual => 1,
        CompareOp::Less => 2,
        CompareOp::LessEqual => 3,
        CompareOp::Greater => 4,
        CompareOp::GreaterEqual => 5,
    }
}

/// Decodes a comparison operator code.
fn compare_op_from(code: u8) -> Option<CompareOp> {
    match code {
        0 => Some(CompareOp::Equal),
        1 => Some(CompareOp::NotEqual),
        2 => Some(CompareOp::Less),
        3 => Some(CompareOp::LessEqual),
        4 => Some(CompareOp::Greater),
        5 => Some(CompareOp::GreaterEqual),
        _ => None,
    }
}

/// Decodes a JSONPath node tree.
fn decode_jsonpath(reader: &mut Reader<'_>) -> Result<JsonPath, TypeIoError> {
    let version = reader.read_u8()?;
    if version != 1 {
        return Err(TypeIoError::invalid_input("invalid jsonpath version"));
    }
    let mode = match reader.read_u8()? {
        0 => JsonPathMode::Lax,
        1 => JsonPathMode::Strict,
        _ => return Err(TypeIoError::invalid_input("invalid jsonpath mode")),
    };
    let count = reader.read_u16()? as usize;
    if count > reader.remaining() {
        return Err(TypeIoError::invalid_input("truncated jsonpath steps"));
    }
    let mut steps = Vec::with_capacity(count);
    for _ in 0..count {
        steps.push(decode_jsonpath_step(reader, 0)?);
    }
    Ok(JsonPath::from_steps(mode, steps))
}

/// Decodes one JSONPath step.
fn decode_jsonpath_step(
    reader: &mut Reader<'_>,
    depth: usize,
) -> Result<JsonPathStep, TypeIoError> {
    if depth > MAX_JSONPATH_DEPTH {
        return Err(TypeIoError::invalid_input("jsonpath nesting is too deep"));
    }
    match reader.read_u8()? {
        0 => Ok(JsonPathStep::Member(read_binary_string(reader)?)),
        1 => Ok(JsonPathStep::MemberWildcard),
        2 => Ok(JsonPathStep::ArrayIndex(reader.read_i32()?)),
        3 => {
            let count = reader.read_u16()? as usize;
            if count > reader.remaining() / 4 {
                return Err(TypeIoError::invalid_input("truncated jsonpath indexes"));
            }
            let mut indexes = Vec::with_capacity(count);
            for _ in 0..count {
                indexes.push(reader.read_i32()?);
            }
            Ok(JsonPathStep::ArrayIndexes(indexes))
        }
        4 => Ok(JsonPathStep::ArrayWildcard),
        5 => Ok(JsonPathStep::Recursive),
        6 => Ok(JsonPathStep::Filter(decode_jsonpath_expr(
            reader,
            depth + 1,
        )?)),
        7 => Ok(JsonPathStep::Method(match reader.read_u8()? {
            0 => JsonPathMethod::Type,
            1 => JsonPathMethod::Size,
            2 => JsonPathMethod::Double,
            3 => JsonPathMethod::KeyValue,
            _ => return Err(TypeIoError::invalid_input("invalid jsonpath method")),
        })),
        _ => Err(TypeIoError::invalid_input("invalid jsonpath step")),
    }
}

/// Decodes a JSONPath filter expression.
fn decode_jsonpath_expr(
    reader: &mut Reader<'_>,
    depth: usize,
) -> Result<JsonPathExpr, TypeIoError> {
    if depth > MAX_JSONPATH_DEPTH {
        return Err(TypeIoError::invalid_input("jsonpath nesting is too deep"));
    }
    match reader.read_u8()? {
        0 => Ok(JsonPathExpr::Exists(decode_jsonpath_operand(
            reader, depth,
        )?)),
        1 => {
            let left = decode_jsonpath_operand(reader, depth)?;
            let operator = compare_op_from(reader.read_u8()?)
                .ok_or_else(|| TypeIoError::invalid_input("invalid jsonpath comparison"))?;
            let right = decode_jsonpath_operand(reader, depth)?;
            Ok(JsonPathExpr::Comparison {
                left,
                operator,
                right,
            })
        }
        2 => Ok(JsonPathExpr::And(
            Box::new(decode_jsonpath_expr(reader, depth + 1)?),
            Box::new(decode_jsonpath_expr(reader, depth + 1)?),
        )),
        3 => Ok(JsonPathExpr::Or(
            Box::new(decode_jsonpath_expr(reader, depth + 1)?),
            Box::new(decode_jsonpath_expr(reader, depth + 1)?),
        )),
        4 => Ok(JsonPathExpr::Not(Box::new(decode_jsonpath_expr(
            reader,
            depth + 1,
        )?))),
        5 => Ok(JsonPathExpr::StartsWith {
            left: decode_jsonpath_operand(reader, depth)?,
            right: decode_jsonpath_operand(reader, depth)?,
        }),
        6 => Ok(JsonPathExpr::LikeRegex {
            left: decode_jsonpath_operand(reader, depth)?,
            pattern: read_binary_string(reader)?,
            flags: read_binary_string(reader)?,
        }),
        7 => {
            let text = read_binary_string(reader)?;
            let value = JsonValue::parse(&text).map_err(convert_json_error)?;
            Ok(JsonPathExpr::Literal(value))
        }
        _ => Err(TypeIoError::invalid_input("invalid jsonpath expression")),
    }
}

/// Decodes a JSONPath operand.
fn decode_jsonpath_operand(
    reader: &mut Reader<'_>,
    depth: usize,
) -> Result<JsonPathOperand, TypeIoError> {
    match reader.read_u8()? {
        0 => {
            let from_root = match reader.read_u8()? {
                0 => false,
                1 => true,
                _ => return Err(TypeIoError::invalid_input("invalid jsonpath reference")),
            };
            let count = reader.read_u16()? as usize;
            if count > reader.remaining() {
                return Err(TypeIoError::invalid_input("truncated jsonpath reference"));
            }
            let mut steps = Vec::with_capacity(count);
            for _ in 0..count {
                steps.push(decode_jsonpath_step(reader, depth)?);
            }
            Ok(JsonPathOperand::Path(JsonPathRef { from_root, steps }))
        }
        1 => {
            let text = read_binary_string(reader)?;
            let value = JsonValue::parse(&text).map_err(convert_json_error)?;
            Ok(JsonPathOperand::Literal(value))
        }
        _ => Err(TypeIoError::invalid_input("invalid jsonpath operand")),
    }
}

/// Writes a length-prefixed UTF-8 string.
fn write_binary_string(output: &mut Vec<u8>, text: &str) -> Result<(), TypeIoError> {
    let length =
        u32::try_from(text.len()).map_err(|_| TypeIoError::out_of_range("string is too long"))?;
    output.extend_from_slice(&length.to_be_bytes());
    output.extend_from_slice(text.as_bytes());
    Ok(())
}

/// Reads a length-prefixed UTF-8 string.
fn read_binary_string(reader: &mut Reader<'_>) -> Result<String, TypeIoError> {
    let length = reader.read_u32()? as usize;
    let bytes = reader.read_exact(length)?;
    String::from_utf8(bytes.to_vec())
        .map_err(|_| TypeIoError::invalid_input("invalid UTF-8 in binary string"))
}

/// Encodes a numeric in PostgreSQL's base-10000 binary format.
fn encode_numeric(value: &Numeric) -> Result<Vec<u8>, TypeIoError> {
    let (sign, digits, weight, dscale) = match value.sign() {
        NumericSign::NaN => (0xC000u16, &[][..], 0i16, 0u16),
        NumericSign::PositiveInfinity => (0xD000u16, &[][..], 0i16, 0u16),
        NumericSign::NegativeInfinity => (0xF000u16, &[][..], 0i16, 0u16),
        NumericSign::Positive => (0u16, value.digits(), value.weight(), value.dscale()),
        NumericSign::Negative => (0x4000u16, value.digits(), value.weight(), value.dscale()),
    };
    let ndigits = i16::try_from(digits.len())
        .map_err(|_| TypeIoError::out_of_range("numeric has too many digits"))?;
    let mut bytes = Vec::with_capacity(8 + digits.len() * 2);
    bytes.extend_from_slice(&ndigits.to_be_bytes());
    bytes.extend_from_slice(&weight.to_be_bytes());
    bytes.extend_from_slice(&sign.to_be_bytes());
    bytes.extend_from_slice(&dscale.to_be_bytes());
    for digit in digits {
        bytes.extend_from_slice(&digit.to_be_bytes());
    }
    Ok(bytes)
}

/// Decodes PostgreSQL's base-10000 numeric binary format.
fn decode_numeric(reader: &mut Reader<'_>) -> Result<Numeric, TypeIoError> {
    let ndigits = reader.read_i16()?;
    let weight = reader.read_i16()?;
    let sign = reader.read_u16()?;
    let dscale = reader.read_u16()?;
    if ndigits < 0 {
        return Err(TypeIoError::invalid_input("negative numeric digit count"));
    }
    let mut digits = Vec::with_capacity(ndigits as usize);
    for _ in 0..ndigits {
        let digit = reader.read_i16()?;
        if !(0..=9999).contains(&digit) {
            return Err(TypeIoError::invalid_input("numeric digit out of range"));
        }
        digits.push(digit as u16);
    }
    let sign = match sign {
        0x0000 => NumericSign::Positive,
        0x4000 => NumericSign::Negative,
        0xC000 => return Ok(Numeric::nan()),
        0xD000 => return Ok(Numeric::infinity()),
        0xF000 => return Ok(Numeric::neg_infinity()),
        _ => return Err(TypeIoError::invalid_input("invalid numeric sign")),
    };
    Numeric::from_digits(digits, weight, dscale, sign).map_err(type_error)
}

/// Encodes a range with a value encoder.
fn encode_range<T, F>(range: &Range<T>, encode_value: F) -> Result<Vec<u8>, TypeIoError>
where
    T: Ord,
    F: Fn(&T) -> Result<Vec<u8>, TypeIoError>,
{
    if range.is_empty() {
        return Ok(vec![RANGE_EMPTY]);
    }
    let mut flags = 0u8;
    match &range.lower {
        crate::range::Bound::Unbounded => flags |= RANGE_LB_INF,
        crate::range::Bound::Included(_) => flags |= RANGE_LB_INC,
        crate::range::Bound::Excluded(_) => {}
    }
    match &range.upper {
        crate::range::Bound::Unbounded => flags |= RANGE_UB_INF,
        crate::range::Bound::Included(_) => flags |= RANGE_UB_INC,
        crate::range::Bound::Excluded(_) => {}
    }
    let mut bytes = vec![flags];
    if let crate::range::Bound::Included(value) | crate::range::Bound::Excluded(value) =
        &range.lower
    {
        bytes.extend_from_slice(&encode_value(value)?);
    }
    if let crate::range::Bound::Included(value) | crate::range::Bound::Excluded(value) =
        &range.upper
    {
        bytes.extend_from_slice(&encode_value(value)?);
    }
    Ok(bytes)
}

/// Decodes a range with a value decoder.
fn decode_range<T, F>(reader: &mut Reader<'_>, decode_value: F) -> Result<Range<T>, TypeIoError>
where
    T: Ord + Clone + Default,
    F: Fn(&mut Reader<'_>) -> Result<T, TypeIoError>,
{
    let flags = reader.read_u8()?;
    if flags & RANGE_EMPTY != 0 {
        if !reader.is_empty() {
            return Err(TypeIoError::invalid_input("empty range has trailing bytes"));
        }
        let empty = T::default();
        return Ok(Range::new(
            crate::range::Bound::Included(empty.clone()),
            crate::range::Bound::Excluded(empty),
        ));
    }
    let lower = if flags & RANGE_LB_INF != 0 {
        crate::range::Bound::Unbounded
    } else {
        let value = decode_value(reader)?;
        if flags & RANGE_LB_INC != 0 {
            crate::range::Bound::Included(value)
        } else {
            crate::range::Bound::Excluded(value)
        }
    };
    let upper = if flags & RANGE_UB_INF != 0 {
        crate::range::Bound::Unbounded
    } else {
        let value = decode_value(reader)?;
        if flags & RANGE_UB_INC != 0 {
            crate::range::Bound::Included(value)
        } else {
            crate::range::Bound::Excluded(value)
        }
    };
    Ok(Range::new(lower, upper).canonical())
}

/// Encodes an `int4range`.
fn encode_int4_range(range: &Int4Range) -> Result<Vec<u8>, TypeIoError> {
    encode_range(range, |value| Ok(value.to_be_bytes().to_vec()))
}

/// Decodes an `int4range`.
fn decode_int4_range(reader: &mut Reader<'_>) -> Result<Int4Range, TypeIoError> {
    decode_range(reader, |reader| reader.read_i32())
}

/// Encodes an `int8range`.
fn encode_int8_range(range: &Int8Range) -> Result<Vec<u8>, TypeIoError> {
    encode_range(range, |value| Ok(value.to_be_bytes().to_vec()))
}

/// Decodes an `int8range`.
fn decode_int8_range(reader: &mut Reader<'_>) -> Result<Int8Range, TypeIoError> {
    decode_range(reader, |reader| reader.read_i64())
}

/// Encodes a `numrange`.
fn encode_numeric_range(range: &NumericRange) -> Result<Vec<u8>, TypeIoError> {
    encode_range(range, encode_numeric)
}

/// Decodes a `numrange`.
fn decode_numeric_range(reader: &mut Reader<'_>) -> Result<NumericRange, TypeIoError> {
    decode_range(reader, decode_numeric)
}

/// Encodes a `daterange`.
fn encode_date_range(range: &DateRange) -> Result<Vec<u8>, TypeIoError> {
    encode_range(range, |value| Ok(value.days().to_be_bytes().to_vec()))
}

/// Decodes a `daterange`.
fn decode_date_range(reader: &mut Reader<'_>) -> Result<DateRange, TypeIoError> {
    decode_range(reader, |reader| Ok(Date::from_days(reader.read_i32()?)))
}

/// Encodes a `tsrange`.
fn encode_timestamp_range(range: &TimestampRange) -> Result<Vec<u8>, TypeIoError> {
    encode_range(range, |value| Ok(value.micros().to_be_bytes().to_vec()))
}

/// Decodes a `tsrange`.
fn decode_timestamp_range(reader: &mut Reader<'_>) -> Result<TimestampRange, TypeIoError> {
    decode_range(reader, |reader| {
        Ok(Timestamp::from_micros(reader.read_i64()?))
    })
}

/// Encodes a `tstzrange`.
fn encode_timestamp_tz_range(range: &TimestampTzRange) -> Result<Vec<u8>, TypeIoError> {
    encode_range(range, |value| Ok(value.micros().to_be_bytes().to_vec()))
}

/// Decodes a `tstzrange`.
fn decode_timestamp_tz_range(reader: &mut Reader<'_>) -> Result<TimestampTzRange, TypeIoError> {
    decode_range(reader, |reader| {
        Ok(TimestampTz::from_micros(reader.read_i64()?))
    })
}

/// Encodes a [`RangeDatum`].
fn encode_range_datum(value: &RangeDatum) -> Result<Vec<u8>, TypeIoError> {
    match value {
        RangeDatum::Int4(range) => encode_int4_range(range),
        RangeDatum::Int8(range) => encode_int8_range(range),
        RangeDatum::Numeric(range) => encode_numeric_range(range),
        RangeDatum::Date(range) => encode_date_range(range),
        RangeDatum::Timestamp(range) => encode_timestamp_range(range),
        RangeDatum::TimestampTz(range) => encode_timestamp_tz_range(range),
    }
}

/// Encodes an array datum, optionally with an expected element OID.
fn encode_array(datum: &Datum, expected_element_oid: Option<u32>) -> Result<Vec<u8>, TypeIoError> {
    let Datum::Array(values) = datum else {
        return Err(datum_mismatch(OID_INT4_ARRAY, datum));
    };
    let shape = array_shape(values)?;
    let mut flat = Vec::new();
    flatten_array(values, &mut flat);
    let product = shape
        .iter()
        .try_fold(1usize, |product, length| product.checked_mul(*length))
        .ok_or_else(|| TypeIoError::out_of_range("array size overflow"))?;
    if (!shape.is_empty() && product != flat.len()) || (shape.is_empty() && !flat.is_empty()) {
        return Err(TypeIoError::invalid_input(
            "array dimensions do not match its elements",
        ));
    }
    let has_null = flat.iter().any(|value| matches!(value, Datum::Null));
    let element_oid = expected_element_oid
        .or_else(|| {
            flat.iter().find_map(|value| {
                let oid = value.type_oid();
                if oid == 0 { None } else { Some(oid) }
            })
        })
        .unwrap_or(OID_TEXT);
    let ndim = i32::try_from(shape.len())
        .map_err(|_| TypeIoError::out_of_range("too many array dimensions"))?;
    if ndim > MAX_ARRAY_DIMENSIONS {
        return Err(TypeIoError::out_of_range("too many array dimensions"));
    }
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&ndim.to_be_bytes());
    bytes.extend_from_slice(&i32::from(has_null).to_be_bytes());
    bytes.extend_from_slice(&element_oid.to_be_bytes());
    for length in &shape {
        let length = i32::try_from(*length)
            .map_err(|_| TypeIoError::out_of_range("array dimension too large"))?;
        bytes.extend_from_slice(&length.to_be_bytes());
        bytes.extend_from_slice(&1i32.to_be_bytes());
    }
    for value in flat {
        if matches!(value, Datum::Null) {
            bytes.extend_from_slice(&(-1i32).to_be_bytes());
        } else {
            let encoded = TypeIo::to_binary_oid(element_oid, value)?;
            let length = i32::try_from(encoded.len())
                .map_err(|_| TypeIoError::out_of_range("array element too large"))?;
            bytes.extend_from_slice(&length.to_be_bytes());
            bytes.extend_from_slice(&encoded);
        }
    }
    Ok(bytes)
}

/// Decodes a binary array.
fn decode_array(bytes: &[u8], expected_element_oid: Option<u32>) -> Result<Datum, TypeIoError> {
    let mut reader = Reader::new(bytes);
    let ndim = reader.read_i32()?;
    if !(0..=MAX_ARRAY_DIMENSIONS).contains(&ndim) {
        return Err(TypeIoError::out_of_range(
            "invalid number of array dimensions",
        ));
    }
    let flags = reader.read_i32()?;
    let has_null = flags & 1 != 0;
    let element_oid = reader.read_u32()?;
    if let Some(expected) = expected_element_oid {
        if expected != element_oid {
            return Err(TypeIoError::invalid_input(format!(
                "array element OID {element_oid} does not match expected {expected}"
            )));
        }
    }
    if ndim == 0 {
        if !reader.is_empty() {
            return Err(TypeIoError::invalid_input("empty array has trailing bytes"));
        }
        return Ok(Datum::Array(Vec::new()));
    }
    let mut dimensions = Vec::with_capacity(ndim as usize);
    let mut total: usize = 1;
    for _ in 0..ndim {
        let length = reader.read_i32()?;
        let _lower = reader.read_i32()?;
        if length < 0 {
            return Err(TypeIoError::out_of_range("negative array dimension"));
        }
        total = total
            .checked_mul(length as usize)
            .ok_or_else(|| TypeIoError::out_of_range("array size overflow"))?;
        dimensions.push(length as usize);
    }
    let mut elements = Vec::with_capacity(total);
    let mut saw_null = false;
    for _ in 0..total {
        let length = reader.read_i32()?;
        if length == -1 {
            saw_null = true;
            elements.push(Datum::Null);
        } else if length < 0 {
            return Err(TypeIoError::invalid_input("invalid array element length"));
        } else {
            let data = reader.read_exact(length as usize)?;
            elements.push(TypeIo::from_binary(element_oid, data)?);
        }
    }
    if has_null != saw_null {
        return Err(TypeIoError::invalid_input(
            "array null flag does not match its elements",
        ));
    }
    if !reader.is_empty() {
        return Err(TypeIoError::invalid_input("array has trailing bytes"));
    }
    let mut elements = elements.into_iter();
    build_array_datum(&dimensions, &mut elements)
}

/// Computes the rectangular shape of nested array datums.
fn array_shape(values: &[Datum]) -> Result<Vec<usize>, TypeIoError> {
    if values.is_empty() {
        return Ok(Vec::new());
    }
    match &values[0] {
        Datum::Array(first) => {
            let child_shape = array_shape(first)?;
            for value in values {
                let Datum::Array(items) = value else {
                    return Err(TypeIoError::invalid_input(
                        "multidimensional array has mixed nesting",
                    ));
                };
                if array_shape(items)? != child_shape {
                    return Err(TypeIoError::invalid_input(
                        "multidimensional array is not rectangular",
                    ));
                }
            }
            let mut shape = vec![values.len()];
            shape.extend(child_shape);
            Ok(shape)
        }
        _ => {
            if values.iter().any(|value| matches!(value, Datum::Array(_))) {
                return Err(TypeIoError::invalid_input(
                    "multidimensional array has mixed nesting",
                ));
            }
            Ok(vec![values.len()])
        }
    }
}

/// Flattens nested array datums into the innermost elements.
fn flatten_array<'a>(values: &'a [Datum], output: &mut Vec<&'a Datum>) {
    for value in values {
        match value {
            Datum::Array(items) => flatten_array(items, output),
            other => output.push(other),
        }
    }
}

/// Builds nested array datums from dimensions and flat elements.
fn build_array_datum(
    dimensions: &[usize],
    elements: &mut impl Iterator<Item = Datum>,
) -> Result<Datum, TypeIoError> {
    let Some((&length, rest)) = dimensions.split_first() else {
        return Ok(Datum::Array(Vec::new()));
    };
    let mut items = Vec::with_capacity(length);
    if rest.is_empty() {
        for _ in 0..length {
            items.push(
                elements
                    .next()
                    .ok_or_else(|| TypeIoError::invalid_input("missing array element"))?,
            );
        }
    } else {
        for _ in 0..length {
            items.push(build_array_datum(rest, elements)?);
        }
    }
    Ok(Datum::Array(items))
}

/// Encodes a `Jsonb` datum stored as text.
fn encode_jsonb_text(text: &str) -> Result<Vec<u8>, TypeIoError> {
    let value = Jsonb::parse(text).map_err(convert_json_error)?;
    let mut bytes = vec![JSONB_VERSION];
    encode_jsonb_node(value.as_value(), &mut bytes)?;
    Ok(bytes)
}

/// Encodes one JSONB binary node.
fn encode_jsonb_node(value: &JsonValue, output: &mut Vec<u8>) -> Result<(), TypeIoError> {
    match value {
        JsonValue::Null => {
            push_jsonb_header(output, JB_NULL, 0)?;
        }
        JsonValue::Bool(value) => {
            push_jsonb_header(output, JB_BOOL, 1)?;
            output.push(u8::from(*value));
        }
        JsonValue::String(text) => {
            push_jsonb_header(output, JB_STRING, text.len())?;
            output.extend_from_slice(text.as_bytes());
        }
        JsonValue::Number(text) => {
            let numeric = Numeric::parse(text).map_err(type_error)?;
            let encoded = encode_numeric(&numeric)?;
            push_jsonb_header(output, JB_NUMERIC, encoded.len())?;
            output.extend_from_slice(&encoded);
        }
        JsonValue::Array(items) => {
            push_jsonb_header(output, JB_ARRAY, items.len())?;
            for item in items {
                encode_jsonb_node(item, output)?;
            }
        }
        JsonValue::Object(entries) => {
            push_jsonb_header(output, JB_OBJECT, entries.len())?;
            for (key, value) in entries {
                push_jsonb_header(output, JB_STRING, key.len())?;
                output.extend_from_slice(key.as_bytes());
                encode_jsonb_node(value, output)?;
            }
        }
    }
    Ok(())
}

/// Appends a JSONB node header.
fn push_jsonb_header(output: &mut Vec<u8>, kind: u32, length: usize) -> Result<(), TypeIoError> {
    let length =
        u32::try_from(length).map_err(|_| TypeIoError::out_of_range("JSONB node too large"))?;
    if length >= 1 << 28 {
        return Err(TypeIoError::out_of_range("JSONB node too large"));
    }
    output.extend_from_slice(&((kind << 28) | length).to_be_bytes());
    Ok(())
}

/// Decodes a JSONB binary value.
fn decode_jsonb(reader: &mut Reader<'_>) -> Result<Datum, TypeIoError> {
    let version = reader.read_u8()?;
    if version != JSONB_VERSION {
        return Err(TypeIoError::invalid_input(format!(
            "unsupported JSONB version {version}"
        )));
    }
    let value = decode_jsonb_node(reader)?;
    let value = Jsonb::from_value(value).map_err(convert_json_error)?;
    Ok(Datum::Jsonb(value.to_string()))
}

/// Decodes one JSONB binary node.
fn decode_jsonb_node(reader: &mut Reader<'_>) -> Result<JsonValue, TypeIoError> {
    let header = reader.read_u32()?;
    let kind = header >> 28;
    let length = (header & 0x0fff_ffff) as usize;
    match kind {
        JB_ARRAY => {
            let mut items = Vec::with_capacity(length);
            for _ in 0..length {
                items.push(decode_jsonb_node(reader)?);
            }
            Ok(JsonValue::Array(items))
        }
        JB_OBJECT => {
            let mut entries = Vec::with_capacity(length);
            for _ in 0..length {
                let key = match decode_jsonb_node(reader)? {
                    JsonValue::String(key) => key,
                    _ => {
                        return Err(TypeIoError::invalid_input(
                            "JSONB object key is not a string",
                        ));
                    }
                };
                entries.push((key, decode_jsonb_node(reader)?));
            }
            Ok(JsonValue::Object(entries))
        }
        JB_STRING => {
            let bytes = reader.read_exact(length)?;
            let text = String::from_utf8(bytes.to_vec())
                .map_err(|_| TypeIoError::invalid_input("invalid UTF-8 in JSONB string"))?;
            Ok(JsonValue::String(text))
        }
        JB_NUMERIC => {
            let numeric = decode_numeric(reader)?;
            Ok(JsonValue::Number(numeric.to_string()))
        }
        JB_BOOL => {
            if length != 1 {
                return Err(TypeIoError::invalid_input("invalid JSONB boolean length"));
            }
            Ok(JsonValue::Bool(reader.read_u8()? != 0))
        }
        JB_NULL => {
            if length != 0 {
                return Err(TypeIoError::invalid_input("invalid JSONB null length"));
            }
            Ok(JsonValue::Null)
        }
        _ => Err(TypeIoError::invalid_input("unknown JSONB node type")),
    }
}

/// Encodes an inet/cidr address.
fn encode_inet(address: std::net::IpAddr, bits: u8, is_cidr: bool) -> Vec<u8> {
    let (family, bytes) = match address {
        std::net::IpAddr::V4(address) => (2u8, address.octets().to_vec()),
        std::net::IpAddr::V6(address) => (3u8, address.octets().to_vec()),
    };
    let mut output = vec![family, bits, u8::from(is_cidr), bytes.len() as u8];
    output.extend_from_slice(&bytes);
    output
}

/// Decodes an inet/cidr address.
fn decode_inet(reader: &mut Reader<'_>, as_cidr: bool) -> Result<Datum, TypeIoError> {
    let family = reader.read_u8()?;
    let bits = reader.read_u8()?;
    let is_cidr = reader.read_u8()?;
    let length = reader.read_u8()?;
    let address = match (family, length) {
        (2, 4) => {
            let bytes = reader.read_exact(4)?;
            std::net::IpAddr::V4(std::net::Ipv4Addr::new(
                bytes[0], bytes[1], bytes[2], bytes[3],
            ))
        }
        (3, 16) => {
            let bytes = reader.read_exact(16)?;
            let mut octets = [0u8; 16];
            octets.copy_from_slice(bytes);
            std::net::IpAddr::V6(std::net::Ipv6Addr::from(octets))
        }
        _ => {
            return Err(TypeIoError::invalid_input(
                "invalid inet address family or length",
            ));
        }
    };
    if is_cidr > 1 {
        return Err(TypeIoError::invalid_input("invalid inet is_cidr flag"));
    }
    if as_cidr {
        Cidr::new(address, bits)
            .map(Datum::Cidr)
            .map_err(type_error)
    } else {
        Inet::new(address, bits)
            .map(Datum::Inet)
            .map_err(type_error)
    }
}
