//! PostgreSQL type names used in error messages.

use rusty_types::oid::{
    OID_BOOL, OID_BPCHAR, OID_BYTEA, OID_CHAR, OID_CIDR, OID_DATE, OID_DATEMULTIRANGE,
    OID_DATERANGE, OID_FLOAT4, OID_FLOAT8, OID_INET, OID_INT2, OID_INT4, OID_INT4MULTIRANGE,
    OID_INT4RANGE, OID_INT8, OID_INT8MULTIRANGE, OID_INT8RANGE, OID_INTERVAL, OID_INVALID,
    OID_JSON, OID_JSONB, OID_JSONPATH, OID_MACADDR, OID_MONEY, OID_NAME, OID_NUMERIC,
    OID_NUMMULTIRANGE, OID_NUMRANGE, OID_OID, OID_PG_LSN, OID_TEXT, OID_TIME, OID_TIMESTAMP,
    OID_TIMESTAMPTZ, OID_TIMETZ, OID_TSMULTIRANGE, OID_TSQUERY, OID_TSRANGE, OID_TSTZRANGE,
    OID_TSVECTOR, OID_RECORD, OID_UUID, OID_VARCHAR, OID_XID8, OID_XML,
};

use rusty_types::oid::{
    OID_BIT, OID_BOX, OID_CID, OID_CIRCLE, OID_INT2VECTOR, OID_LINE, OID_LSEG, OID_MACADDR8,
    OID_OIDVECTOR, OID_PATH, OID_POINT, OID_POLYGON, OID_REGCLASS, OID_REGCLASS_ARRAY,
    OID_REGCOLLATION, OID_REGCONFIG, OID_REGDICTIONARY, OID_REGNAMESPACE, OID_REGOPER,
    OID_REGOPERATOR, OID_REGPROC, OID_REGPROCEDURE, OID_REGROLE, OID_REGTYPE, OID_TID,
    OID_VARBIT, OID_XID,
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
        OID_TIMETZ => "time with time zone",
        OID_TIMESTAMP => "timestamp without time zone",
        OID_TIMESTAMPTZ => "timestamp with time zone",
        OID_INTERVAL => "interval",
        OID_NUMERIC => "numeric",
        OID_UUID => "uuid",
        OID_INET => "inet",
        OID_CIDR => "cidr",
        OID_MACADDR => "macaddr",
        OID_MONEY => "money",
        OID_XML => "xml",
        OID_TSVECTOR => "tsvector",
        OID_TSQUERY => "tsquery",
        OID_RECORD => "record",
        OID_JSONPATH => "jsonpath",
        OID_VARCHAR => "character varying",
        OID_BPCHAR => "character",
        OID_PG_LSN => "pg_lsn",
        OID_XID8 => "xid8",
        OID_INT4RANGE => "int4range",
        OID_INT8RANGE => "int8range",
        OID_NUMRANGE => "numrange",
        OID_TSRANGE => "tsrange",
        OID_TSTZRANGE => "tstzrange",
        OID_DATERANGE => "daterange",
        OID_INT4MULTIRANGE => "int4multirange",
        OID_INT8MULTIRANGE => "int8multirange",
        OID_NUMMULTIRANGE => "nummultirange",
        OID_TSMULTIRANGE => "tsmultirange",
        OID_DATEMULTIRANGE => "datemultirange",
        OID_TEXT_ARRAY => "text[]",
        OID_JSONB_ARRAY => "jsonb[]",
        OID_POINT => "point",
        OID_LSEG => "lseg",
        OID_PATH => "path",
        OID_BOX => "box",
        OID_POLYGON => "polygon",
        OID_LINE => "line",
        OID_CIRCLE => "circle",
        OID_REGPROC => "regproc",
        OID_REGCLASS => "regclass",
        OID_REGTYPE => "regtype",
        OID_REGPROCEDURE => "regprocedure",
        OID_REGOPER => "regoper",
        OID_REGOPERATOR => "regoperator",
        OID_REGCONFIG => "regconfig",
        OID_REGDICTIONARY => "regdictionary",
        OID_REGNAMESPACE => "regnamespace",
        OID_REGROLE => "regrole",
        OID_REGCOLLATION => "regcollation",
        OID_REGCLASS_ARRAY => "regclass[]",
        OID_BIT => "bit",
        OID_VARBIT => "bit varying",
        OID_MACADDR8 => "macaddr8",
        OID_TID => "tid",
        OID_XID => "xid",
        OID_CID => "cid",
        OID_OIDVECTOR => "oidvector",
        OID_INT2VECTOR => "int2vector",
        2278 => "void",
        OID_INVALID => "unknown",
        _ => "unknown",
    }
}
