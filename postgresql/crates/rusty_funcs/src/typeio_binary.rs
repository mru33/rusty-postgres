//! PostgreSQL type binary receive and send functions.
//!
//! PostgreSQL registers `<type>recv` and `<type>send` functions in `pg_proc`
//! for every type with a binary wire format. The implementations delegate to
//! [`TypeIo::from_binary`] and [`TypeIo::to_binary_oid`] and use the exact
//! PostgreSQL 18 function names from `pg_proc.dat`.
//!
//! PostgreSQL declares the receive functions as taking `internal` (the
//! `StringInfo` buffer). [`Datum`] has no `internal` variant, so these
//! functions take `bytea` instead. Send functions return `bytea` as in
//! PostgreSQL.
//!
//! Polymorphic binary functions (`array_recv`/`array_send`,
//! `range_recv`/`range_send`, `multirange_recv`/`multirange_send`) are not
//! registered: their PostgreSQL signatures pass a type OID or use `anyarray`
//! / `anyrange` pseudo-types, which the registry does not model.

use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BIT, OID_BOOL, OID_BOX, OID_BPCHAR, OID_BYTEA, OID_CHAR, OID_CID, OID_CIDR, OID_CIRCLE,
    OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INET, OID_INT2, OID_INT2VECTOR, OID_INT4, OID_INT8,
    OID_INTERVAL, OID_JSON, OID_JSONB, OID_JSONPATH, OID_LINE, OID_LSEG, OID_MACADDR, OID_MACADDR8,
    OID_MONEY, OID_NAME, OID_NUMERIC, OID_OID, OID_OIDVECTOR, OID_PATH, OID_PG_LSN, OID_POINT,
    OID_POLYGON, OID_REGCLASS, OID_REGNAMESPACE, OID_REGPROC, OID_REGROLE, OID_REGTYPE, OID_TEXT,
    OID_TID, OID_TIME, OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_TIMETZ, OID_TSQUERY, OID_TSVECTOR,
    OID_UUID, OID_VARBIT, OID_VARCHAR, OID_XID, OID_XID8, OID_XML,
};
use rusty_types::typeio::{TypeIo, TypeIoError};

use crate::error::FuncError;
use crate::registry::{Registry, scalar};

/// The single `bytea` argument of every registered receive function.
const ARG_BYTEA: &[u32] = &[OID_BYTEA];

/// The `text` argument used by the `text`-backed send functions.
const ARG_TEXT: &[u32] = &[OID_TEXT];

/// Registers one `<type>recv`/`<type>send` pair.
macro_rules! register_pair {
    ($registry:expr, $recv:literal, $send:literal, $oid:expr, $send_arg:expr) => {{
        scalar($registry, $recv, ARG_BYTEA, $oid, true, receive::<$oid>)?;
        let send_arg: &'static [u32] = if $send_arg == OID_TEXT {
            ARG_TEXT
        } else {
            &[$send_arg]
        };
        scalar($registry, $send, send_arg, OID_BYTEA, true, send::<$oid>)?;
    }};
}

/// Registers the type binary receive and send functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    register_pair!(registry, "boolrecv", "boolsend", OID_BOOL, OID_BOOL);
    register_pair!(registry, "int2recv", "int2send", OID_INT2, OID_INT2);
    register_pair!(registry, "int4recv", "int4send", OID_INT4, OID_INT4);
    register_pair!(registry, "int8recv", "int8send", OID_INT8, OID_INT8);
    register_pair!(registry, "oidrecv", "oidsend", OID_OID, OID_OID);
    register_pair!(registry, "tidrecv", "tidsend", OID_TID, OID_TID);
    register_pair!(registry, "xidrecv", "xidsend", OID_XID, OID_XID);
    register_pair!(registry, "xid8recv", "xid8send", OID_XID8, OID_XID8);
    register_pair!(registry, "cidrecv", "cidsend", OID_CID, OID_CID);
    register_pair!(
        registry,
        "int2vectorrecv",
        "int2vectorsend",
        OID_INT2VECTOR,
        OID_INT2VECTOR
    );
    register_pair!(
        registry,
        "oidvectorrecv",
        "oidvectorsend",
        OID_OIDVECTOR,
        OID_OIDVECTOR
    );
    register_pair!(registry, "float4recv", "float4send", OID_FLOAT4, OID_FLOAT4);
    register_pair!(registry, "float8recv", "float8send", OID_FLOAT8, OID_FLOAT8);
    register_pair!(
        registry,
        "numeric_recv",
        "numeric_send",
        OID_NUMERIC,
        OID_NUMERIC
    );
    register_pair!(registry, "textrecv", "textsend", OID_TEXT, OID_TEXT);
    register_pair!(
        registry,
        "varcharrecv",
        "varcharsend",
        OID_VARCHAR,
        OID_TEXT
    );
    register_pair!(registry, "bpcharrecv", "bpcharsend", OID_BPCHAR, OID_TEXT);
    register_pair!(registry, "namerecv", "namesend", OID_NAME, OID_TEXT);
    register_pair!(registry, "charrecv", "charsend", OID_CHAR, OID_TEXT);
    register_pair!(registry, "bytearecv", "byteasend", OID_BYTEA, OID_BYTEA);
    register_pair!(registry, "date_recv", "date_send", OID_DATE, OID_DATE);
    register_pair!(registry, "time_recv", "time_send", OID_TIME, OID_TIME);
    register_pair!(
        registry,
        "timetz_recv",
        "timetz_send",
        OID_TIMETZ,
        OID_TIMETZ
    );
    register_pair!(
        registry,
        "timestamp_recv",
        "timestamp_send",
        OID_TIMESTAMP,
        OID_TIMESTAMP
    );
    register_pair!(
        registry,
        "timestamptz_recv",
        "timestamptz_send",
        OID_TIMESTAMPTZ,
        OID_TIMESTAMPTZ
    );
    register_pair!(
        registry,
        "interval_recv",
        "interval_send",
        OID_INTERVAL,
        OID_INTERVAL
    );
    register_pair!(registry, "uuid_recv", "uuid_send", OID_UUID, OID_UUID);
    register_pair!(registry, "json_recv", "json_send", OID_JSON, OID_JSON);
    register_pair!(registry, "jsonb_recv", "jsonb_send", OID_JSONB, OID_JSONB);
    register_pair!(registry, "inet_recv", "inet_send", OID_INET, OID_INET);
    register_pair!(registry, "cidr_recv", "cidr_send", OID_CIDR, OID_CIDR);
    register_pair!(
        registry,
        "macaddr_recv",
        "macaddr_send",
        OID_MACADDR,
        OID_MACADDR
    );
    register_pair!(
        registry,
        "macaddr8_recv",
        "macaddr8_send",
        OID_MACADDR8,
        OID_MACADDR8
    );
    register_pair!(registry, "bit_recv", "bit_send", OID_BIT, OID_BIT);
    register_pair!(
        registry,
        "varbit_recv",
        "varbit_send",
        OID_VARBIT,
        OID_VARBIT
    );
    register_pair!(registry, "point_recv", "point_send", OID_POINT, OID_POINT);
    register_pair!(registry, "line_recv", "line_send", OID_LINE, OID_LINE);
    register_pair!(registry, "lseg_recv", "lseg_send", OID_LSEG, OID_LSEG);
    register_pair!(registry, "box_recv", "box_send", OID_BOX, OID_BOX);
    register_pair!(registry, "path_recv", "path_send", OID_PATH, OID_PATH);
    register_pair!(registry, "poly_recv", "poly_send", OID_POLYGON, OID_POLYGON);
    register_pair!(
        registry,
        "circle_recv",
        "circle_send",
        OID_CIRCLE,
        OID_CIRCLE
    );
    register_pair!(
        registry,
        "pg_lsn_recv",
        "pg_lsn_send",
        OID_PG_LSN,
        OID_PG_LSN
    );
    register_pair!(
        registry,
        "regclassrecv",
        "regclasssend",
        OID_REGCLASS,
        OID_REGCLASS
    );
    register_pair!(
        registry,
        "regtyperecv",
        "regtypesend",
        OID_REGTYPE,
        OID_REGTYPE
    );
    register_pair!(
        registry,
        "regprocrecv",
        "regprocsend",
        OID_REGPROC,
        OID_REGPROC
    );
    register_pair!(
        registry,
        "regnamespacerecv",
        "regnamespacesend",
        OID_REGNAMESPACE,
        OID_REGNAMESPACE
    );
    register_pair!(
        registry,
        "regrolerecv",
        "regrolesend",
        OID_REGROLE,
        OID_REGROLE
    );
    register_pair!(
        registry,
        "tsvectorrecv",
        "tsvectorsend",
        OID_TSVECTOR,
        OID_TSVECTOR
    );
    register_pair!(
        registry,
        "tsqueryrecv",
        "tsquerysend",
        OID_TSQUERY,
        OID_TSQUERY
    );
    register_pair!(registry, "cash_recv", "cash_send", OID_MONEY, OID_MONEY);
    register_pair!(registry, "xml_recv", "xml_send", OID_XML, OID_XML);
    register_pair!(
        registry,
        "jsonpath_recv",
        "jsonpath_send",
        OID_JSONPATH,
        OID_JSONPATH
    );
    Ok(())
}

/// `*recv(bytea)`: decodes a binary value for `OID`.
fn receive<const OID: u32>(args: &[Datum]) -> Result<Datum, FuncError> {
    let Some(Datum::Bytea(bytes)) = args.first() else {
        return Err(FuncError::InvalidArgument(
            "expected bytea argument for type receive function".to_owned(),
        ));
    };
    TypeIo::from_binary(OID, bytes).map_err(convert_type_io_error)
}

/// `*send(<type>)`: encodes a datum in binary format for `OID`.
fn send<const OID: u32>(args: &[Datum]) -> Result<Datum, FuncError> {
    let Some(value) = args.first() else {
        return Err(FuncError::InvalidArgument(
            "missing argument for type send function".to_owned(),
        ));
    };
    TypeIo::to_binary_oid(OID, value)
        .map(Datum::Bytea)
        .map_err(convert_type_io_error)
}

/// Maps a [`TypeIoError`] onto the matching [`FuncError`].
fn convert_type_io_error(error: TypeIoError) -> FuncError {
    match error.sqlstate() {
        "22P02" => FuncError::InvalidTextRepresentation(error.to_string()),
        "22003" => FuncError::OutOfRange(error.to_string()),
        _ => FuncError::InvalidArgument(error.to_string()),
    }
}
