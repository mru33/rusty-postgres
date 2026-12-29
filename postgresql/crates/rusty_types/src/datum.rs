//! The dynamically typed [`Datum`] value.

use std::fmt;

use crate::array;
use crate::bitstring::BitString;
use crate::catalog::{
    Cid, Int2Vector, OidVector, PgLsn, RegClass, RegNamespace, RegProc, RegRole, RegType, Tid, Xid,
    Xid8,
};
use crate::datetime::{Date, Interval, Time, TimeTz, Timestamp, TimestampTz};
use crate::geometry::{Box as GeoBox, Circle, Line, LineSegment, Path, Point, Polygon};
use crate::json::{JsonError, JsonValue};
use crate::jsonb::Jsonb;
use crate::jsonpath::JsonPath;
use crate::money::Money;
use crate::network::{Cidr, Inet, MacAddr, MacAddr8};
use crate::numeric::Numeric;
use crate::oid::{
    OID_BIT, OID_BOOL, OID_BOX, OID_BYTEA, OID_CID, OID_CIDR, OID_CIRCLE, OID_DATE, OID_FLOAT4,
    OID_FLOAT8, OID_INET, OID_INT2, OID_INT2VECTOR, OID_INT4, OID_INT8, OID_INTERVAL, OID_INVALID,
    OID_JSON, OID_JSONB, OID_JSONPATH, OID_LINE, OID_LSEG, OID_MACADDR, OID_MACADDR8, OID_MONEY,
    OID_NUMERIC, OID_OID, OID_OIDVECTOR, OID_PATH, OID_PG_LSN, OID_POINT, OID_POLYGON,
    OID_REGCLASS, OID_REGNAMESPACE, OID_REGPROC, OID_REGROLE, OID_REGTYPE, OID_TEXT, OID_TID,
    OID_TIME, OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_TIMETZ, OID_TSQUERY, OID_TSVECTOR, OID_UUID,
    OID_VARBIT, OID_XID, OID_XID8, OID_XML,
};
use crate::range::{MultirangeDatum, RangeDatum};
use crate::tsquery::TsQuery;
use crate::tsvector::TsVector;
use crate::uuid::Uuid;
use crate::xml::Xml;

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
    /// `oid`.
    Oid(u32),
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
    /// `timetz` (`time with time zone`).
    TimeTz(TimeTz),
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
    /// `jsonpath`.
    JsonPath(JsonPath),
    /// An array of datums.
    Array(Vec<Datum>),
    /// A range value.
    Range(Box<RangeDatum>),
    /// A multirange value.
    Multirange(Box<MultirangeDatum>),
    /// `uuid`.
    Uuid(Uuid),
    /// `inet`.
    Inet(Inet),
    /// `cidr`.
    Cidr(Cidr),
    /// `macaddr`.
    MacAddr(MacAddr),
    /// `tsvector`.
    TsVector(TsVector),
    /// `tsquery`.
    TsQuery(TsQuery),
    /// `money`.
    Money(Money),
    /// `xml`.
    Xml(Xml),
    /// `tid`.
    Tid(Tid),
    /// `xid`.
    Xid(Xid),
    /// `xid8`.
    Xid8(Xid8),
    /// `cid`.
    Cid(Cid),
    /// `oidvector`.
    OidVector(OidVector),
    /// `int2vector`.
    Int2Vector(Int2Vector),
    /// `pg_lsn`.
    PgLsn(PgLsn),
    /// `regclass`.
    RegClass(RegClass),
    /// `regtype`.
    RegType(RegType),
    /// `regproc`.
    RegProc(RegProc),
    /// `regnamespace`.
    RegNamespace(RegNamespace),
    /// `regrole`.
    RegRole(RegRole),
    /// A value of a user-defined enum type.
    Enum {
        /// Enum type OID.
        oid: u32,
        /// Selected label.
        label: String,
    },
    /// `bit(n)`.
    Bit(BitString),
    /// `varbit(n)`.
    VarBit(BitString),
    /// `macaddr8`.
    MacAddr8(MacAddr8),
    /// `point`.
    Point(Point),
    /// `line`.
    Line(Line),
    /// `lseg`.
    LineSegment(LineSegment),
    /// `box`.
    Box(GeoBox),
    /// `path`.
    Path(Path),
    /// `polygon`.
    Polygon(Polygon),
    /// `circle`.
    Circle(Circle),
}

impl Datum {
    /// Returns `true` for [`Datum::Null`] and for a typed null enum (an
    /// [`Datum::Enum`] with an empty label).
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
            || matches!(self, Self::Enum { label, .. } if label.is_empty())
    }

    /// Returns the PostgreSQL type OID of this value.
    ///
    /// [`Datum::Null`] and [`Datum::Array`] return [`OID_INVALID`]: a bare
    /// null has no concrete type, and array OIDs depend on the element type
    /// and are not modelled yet.
    pub fn type_oid(&self) -> u32 {
        match self {
            Self::Null => OID_INVALID,
            Self::Array(values) => values
                .iter()
                .find(|value| !value.is_null())
                .and_then(|value| crate::typeio::array_type_oid(value.type_oid()))
                .unwrap_or(OID_INVALID),
            Self::Bool(_) => OID_BOOL,
            Self::Int2(_) => OID_INT2,
            Self::Int4(_) => OID_INT4,
            Self::Int8(_) => OID_INT8,
            Self::Oid(_) => OID_OID,
            Self::Float4(_) => OID_FLOAT4,
            Self::Float8(_) => OID_FLOAT8,
            Self::Numeric(_) => OID_NUMERIC,
            Self::Text(_) => OID_TEXT,
            Self::Bytea(_) => OID_BYTEA,
            Self::Date(_) => OID_DATE,
            Self::Time(_) => OID_TIME,
            Self::TimeTz(_) => OID_TIMETZ,
            Self::Timestamp(_) => OID_TIMESTAMP,
            Self::TimestampTz(_) => OID_TIMESTAMPTZ,
            Self::Interval(_) => OID_INTERVAL,
            Self::Json(_) => OID_JSON,
            Self::Jsonb(_) => OID_JSONB,
            Self::JsonPath(_) => OID_JSONPATH,
            Self::Range(value) => value.type_oid(),
            Self::Multirange(value) => value.type_oid(),
            Self::Uuid(_) => OID_UUID,
            Self::Inet(_) => OID_INET,
            Self::Cidr(_) => OID_CIDR,
            Self::MacAddr(_) => OID_MACADDR,
            Self::TsVector(_) => OID_TSVECTOR,
            Self::TsQuery(_) => OID_TSQUERY,
            Self::Money(_) => OID_MONEY,
            Self::Xml(_) => OID_XML,
            Self::Tid(_) => OID_TID,
            Self::Xid(_) => OID_XID,
            Self::Xid8(_) => OID_XID8,
            Self::Cid(_) => OID_CID,
            Self::OidVector(_) => OID_OIDVECTOR,
            Self::Int2Vector(_) => OID_INT2VECTOR,
            Self::PgLsn(_) => OID_PG_LSN,
            Self::RegClass(_) => OID_REGCLASS,
            Self::RegType(_) => OID_REGTYPE,
            Self::RegProc(_) => OID_REGPROC,
            Self::RegNamespace(_) => OID_REGNAMESPACE,
            Self::RegRole(_) => OID_REGROLE,
            Self::Enum { oid, .. } => *oid,
            Self::Bit(_) => OID_BIT,
            Self::VarBit(_) => OID_VARBIT,
            Self::MacAddr8(_) => OID_MACADDR8,
            Self::Point(_) => OID_POINT,
            Self::Line(_) => OID_LINE,
            Self::LineSegment(_) => OID_LSEG,
            Self::Box(_) => OID_BOX,
            Self::Path(_) => OID_PATH,
            Self::Polygon(_) => OID_POLYGON,
            Self::Circle(_) => OID_CIRCLE,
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
            Self::Oid(_) => "oid",
            Self::Float4(_) => "float4",
            Self::Float8(_) => "float8",
            Self::Numeric(_) => "numeric",
            Self::Text(_) => "text",
            Self::Bytea(_) => "bytea",
            Self::Date(_) => "date",
            Self::Time(_) => "time",
            Self::TimeTz(_) => "timetz",
            Self::Timestamp(_) => "timestamp",
            Self::TimestampTz(_) => "timestamptz",
            Self::Interval(_) => "interval",
            Self::Json(_) => "json",
            Self::Jsonb(_) => "jsonb",
            Self::JsonPath(_) => "jsonpath",
            Self::Array(_) => "array",
            Self::Range(value) => value.type_name(),
            Self::Multirange(value) => value.type_name(),
            Self::Uuid(_) => "uuid",
            Self::Inet(_) => "inet",
            Self::Cidr(_) => "cidr",
            Self::MacAddr(_) => "macaddr",
            Self::TsVector(_) => "tsvector",
            Self::TsQuery(_) => "tsquery",
            Self::Money(_) => "money",
            Self::Xml(_) => "xml",
            Self::Tid(_) => "tid",
            Self::Xid(_) => "xid",
            Self::Xid8(_) => "xid8",
            Self::Cid(_) => "cid",
            Self::OidVector(_) => "oidvector",
            Self::Int2Vector(_) => "int2vector",
            Self::PgLsn(_) => "pg_lsn",
            Self::RegClass(_) => "regclass",
            Self::RegType(_) => "regtype",
            Self::RegProc(_) => "regproc",
            Self::RegNamespace(_) => "regnamespace",
            Self::RegRole(_) => "regrole",
            Self::Enum { .. } => "enum",
            Self::Bit(_) => "bit",
            Self::VarBit(_) => "varbit",
            Self::MacAddr8(_) => "macaddr8",
            Self::Point(_) => "point",
            Self::Line(_) => "line",
            Self::LineSegment(_) => "lseg",
            Self::Box(_) => "box",
            Self::Path(_) => "path",
            Self::Polygon(_) => "polygon",
            Self::Circle(_) => "circle",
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
            Self::Oid(value) => write!(f, "{value}"),
            Self::Float4(value) => format_float(f, f64::from(*value), true),
            Self::Float8(value) => format_float(f, *value, false),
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
            Self::TimeTz(value) => write!(f, "{value}"),
            Self::Timestamp(value) => write!(f, "{value}"),
            Self::TimestampTz(value) => write!(f, "{value}"),
            Self::Interval(value) => write!(f, "{value}"),
            Self::Json(value) => f.write_str(value),
            Self::Jsonb(value) => match Jsonb::parse(value) {
                Ok(value) => write!(f, "{value}"),
                Err(_) => f.write_str(value),
            },
            Self::JsonPath(value) => write!(f, "{value}"),
            Self::Array(values) => array::fmt_into(f, values),
            Self::Range(value) => write!(f, "{value}"),
            Self::Multirange(value) => write!(f, "{value}"),
            Self::Uuid(value) => write!(f, "{value}"),
            Self::Inet(value) => write!(f, "{value}"),
            Self::Cidr(value) => write!(f, "{value}"),
            Self::MacAddr(value) => write!(f, "{value}"),
            Self::TsVector(value) => write!(f, "{value}"),
            Self::TsQuery(value) => write!(f, "{value}"),
            Self::Money(value) => write!(f, "{value}"),
            Self::Xml(value) => write!(f, "{value}"),
            Self::Tid(value) => write!(f, "{value}"),
            Self::Xid(value) => write!(f, "{value}"),
            Self::Xid8(value) => write!(f, "{value}"),
            Self::Cid(value) => write!(f, "{value}"),
            Self::OidVector(value) => write!(f, "{value}"),
            Self::Int2Vector(value) => write!(f, "{value}"),
            Self::PgLsn(value) => write!(f, "{value}"),
            Self::RegClass(value) => write!(f, "{value}"),
            Self::RegType(value) => write!(f, "{value}"),
            Self::RegProc(value) => write!(f, "{value}"),
            Self::RegNamespace(value) => write!(f, "{value}"),
            Self::RegRole(value) => write!(f, "{value}"),
            Self::Enum { label, .. } => f.write_str(label),
            Self::Bit(value) | Self::VarBit(value) => write!(f, "{value}"),
            Self::MacAddr8(value) => write!(f, "{value}"),
            Self::Point(value) => write!(f, "{value}"),
            Self::Line(value) => write!(f, "{value}"),
            Self::LineSegment(value) => write!(f, "{value}"),
            Self::Box(value) => write!(f, "{value}"),
            Self::Path(value) => write!(f, "{value}"),
            Self::Polygon(value) => write!(f, "{value}"),
            Self::Circle(value) => write!(f, "{value}"),
        }
    }
}

/// Formats a floating-point value the way PostgreSQL's output functions do.
fn format_float(f: &mut fmt::Formatter<'_>, value: f64, single_precision: bool) -> fmt::Result {
    if value.is_nan() {
        return f.write_str("NaN");
    }
    if value.is_infinite() {
        return f.write_str(if value.is_sign_negative() {
            "-Infinity"
        } else {
            "Infinity"
        });
    }
    if single_precision {
        write!(f, "{}", value as f32)
    } else {
        write!(f, "{value}")
    }
}
