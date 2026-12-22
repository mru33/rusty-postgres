//! PostgreSQL type names used in error messages.

use rusty_types::oid::{
    OID_BOOL, OID_BYTEA, OID_CHAR, OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8,
    OID_INTERVAL, OID_INVALID, OID_JSON, OID_JSONB, OID_NAME, OID_NUMERIC, OID_OID, OID_TEXT,
    OID_TIME, OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_UUID,
};

/// `text[]`, the array type used by JSON path and key-set arguments.
pub const OID_TEXT_ARRAY: u32 = 1009;

/// `jsonb[]`, the array type returned by the jsonb set-returning stubs.
pub const OID_JSONB_ARRAY: u32 = 3807;

/// The SQL name of a type OID, as shown in PostgreSQL error messages.
///
/// Unknown OIDs render as `unknown`, matching how PostgreSQL names the
/// untyped literal type.
pub const fn type_name(oid: u32) -> &'static str {
    match oid {
        OID_BOOL => "boolean",
        OID_BYTEA => "bytea",
        OID_CHAR => "\"char\"",
        OID_NAME => "name",
        OID_INT8 => "bigint",
        OID_INT2 => "smallint",
        OID_INT4 => "integer",
        OID_TEXT => "text",
        OID_OID => "oid",
        OID_JSON => "json",
        OID_JSONB => "jsonb",
        OID_FLOAT4 => "real",
        OID_FLOAT8 => "double precision",
        OID_DATE => "date",
        OID_TIME => "time without time zone",
        OID_TIMESTAMP => "timestamp without time zone",
        OID_TIMESTAMPTZ => "timestamp with time zone",
        OID_INTERVAL => "interval",
        OID_NUMERIC => "numeric",
        OID_UUID => "uuid",
        OID_TEXT_ARRAY => "text[]",
        OID_JSONB_ARRAY => "jsonb[]",
        OID_INVALID => "unknown",
        _ => "unknown",
    }
}
