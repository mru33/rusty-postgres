//! PostgreSQL type OID constants.
//!
//! The numeric values match PostgreSQL's `pg_type.oid` assignments so that
//! wire-protocol messages and catalog rows can be produced without a lookup
//! table. Only the types needed by the current type system are listed.

/// Invalid OID (`InvalidOid`), used when a value has no assigned type OID.
pub const OID_INVALID: u32 = 0;

/// `bool` (`boolean`).
pub const OID_BOOL: u32 = 16;

/// `bytea`.
pub const OID_BYTEA: u32 = 17;

/// `char` (`"char"`, a single byte).
pub const OID_CHAR: u32 = 18;

/// `name`.
pub const OID_NAME: u32 = 19;

/// `int8` (`bigint`).
pub const OID_INT8: u32 = 20;

/// `int2` (`smallint`).
pub const OID_INT2: u32 = 21;

/// `int4` (`integer`).
pub const OID_INT4: u32 = 23;

/// `text`.
pub const OID_TEXT: u32 = 25;

/// `oid`.
pub const OID_OID: u32 = 26;

/// `json`.
pub const OID_JSON: u32 = 114;

/// `float4` (`real`).
pub const OID_FLOAT4: u32 = 700;

/// `float8` (`double precision`).
pub const OID_FLOAT8: u32 = 701;

/// `date`.
pub const OID_DATE: u32 = 1082;

/// `time` (`time without time zone`).
pub const OID_TIME: u32 = 1083;

/// `timestamp` (`timestamp without time zone`).
pub const OID_TIMESTAMP: u32 = 1114;

/// `timestamptz` (`timestamp with time zone`).
pub const OID_TIMESTAMPTZ: u32 = 1184;

/// `interval`.
pub const OID_INTERVAL: u32 = 1186;

/// `numeric` (`decimal`).
pub const OID_NUMERIC: u32 = 1700;

/// `uuid`.
pub const OID_UUID: u32 = 2950;

/// `jsonb`.
pub const OID_JSONB: u32 = 3802;
