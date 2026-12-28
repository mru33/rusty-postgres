//! Foundation type system for Rusty PostgreSQL.
//!
//! This crate provides the owned, safe value types shared by parser
//! analysis, the executor, and storage:
//!
//! * [`Datum`] - a dynamically typed value together with its PostgreSQL
//!   text output format.
//! * [`oid`] - PostgreSQL type OID constants.
//! * [`Numeric`] - an arbitrary-precision decimal placeholder backed by an
//!   `i128` coefficient and an `i16` scale.
//! * [`json`] - text JSON parsing and rendering.
//! * [`jsonb`] - canonical JSON values and PostgreSQL JSON operators.
//! * [`datetime`] - date, time, timetz, timestamp, timestamptz and interval
//!   values using PostgreSQL's 2000-01-01 epoch.
//! * [`TypeError`] - the error type returned by all fallible conversions.
//!
//! The crate is `std`-only, has no dependencies, and forbids unsafe code.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod array;
pub mod bitstring;
pub mod catalog;
pub mod composite;
pub mod datetime;
pub mod datum;
pub mod embedded_tz;
pub mod error;
pub mod geometry;
pub mod json;
pub mod jsonb;
pub mod jsonpath;
pub mod money;
pub mod network;
pub mod numeric;
pub mod oid;
pub mod output;
pub mod range;
pub mod timezone;
pub mod tsquery;
pub mod tsvector;
pub mod typeio;
pub mod uuid;
pub mod xml;

pub use array::{ArrayDimension, ParsedArray};
pub use bitstring::BitString;
pub use catalog::{
    Cid, DomainType, EnumType, Int2Vector, NameRegistry, OidVector, PgLsn, RegClass, RegKind,
    RegNamespace, RegProc, RegRole, RegType, Tid, Xid, Xid8,
};
pub use datetime::{Date, Interval, Time, TimeTz, Timestamp, TimestampTz};
pub use datum::Datum;
pub use error::TypeError;
pub use geometry::{Box as GeoBox, Circle, Line, LineSegment, Path, Point, Polygon};
pub use json::{JsonError, JsonValue};
pub use jsonb::Jsonb;
pub use jsonpath::{JsonPath, JsonPathError};
pub use money::Money;
pub use network::{Cidr, Inet, MacAddr, MacAddr8};
pub use numeric::Numeric;
pub use output::{ByteaOutput, DateOrder, DateStyle, IntervalStyle, OutputStyle};
pub use range::{
    Bound, DateMultirange, DateRange, Int4Multirange, Int4Range, Int8Multirange, Int8Range,
    Multirange, MultirangeDatum, NumericMultirange, NumericRange, Range, RangeDatum,
    TimestampMultirange, TimestampRange, TimestampTzRange,
};
pub use timezone::{
    LocalTimeError, LocalTimeType, TimeZone, TimeZoneDatabase, TimeZoneError, TzifZone,
};
pub use tsquery::{TsQuery, TsQueryLexeme};
pub use tsvector::{TsLexeme, TsVector, Weight};
pub use typeio::{TypeIo, TypeIoError};
pub use uuid::Uuid;
pub use xml::{Xml, XmlError};
