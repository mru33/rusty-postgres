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
//! `range_recv`/`range_send`, `multirange_recv`/`multirange_send`,
//! `enum_recv`/`enum_send`, `domain_recv`) use `OID_ANY` for the polymorphic
//! pseudo-types and take the type OID as an explicit `oid` argument where
//! PostgreSQL does.

use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BIT, OID_BOOL, OID_BOX, OID_BPCHAR, OID_BYTEA, OID_CHAR, OID_CID, OID_CIDR, OID_CIRCLE,
    OID_CSTRING, OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INET, OID_INT2, OID_INT2VECTOR, OID_INT4,
    OID_INT8, OID_INTERVAL, OID_JSON, OID_JSONB, OID_JSONPATH, OID_LINE, OID_LSEG, OID_MACADDR,
    OID_MACADDR8, OID_MONEY, OID_NAME, OID_NUMERIC, OID_OID, OID_OIDVECTOR, OID_PATH,
    OID_PG_DDL_COMMAND, OID_PG_DEPENDENCIES, OID_PG_LSN, OID_PG_MCV_LIST, OID_PG_NDISTINCT,
    OID_PG_NODE_TREE, OID_PG_SNAPSHOT, OID_POINT, OID_POLYGON, OID_REGCLASS, OID_REGCOLLATION,
    OID_REGCONFIG, OID_REGDICTIONARY, OID_REGNAMESPACE, OID_REGOPER, OID_REGOPERATOR, OID_REGPROC,
    OID_REGPROCEDURE, OID_REGROLE, OID_REGTYPE, OID_TEXT, OID_TID, OID_TIME, OID_TIMESTAMP,
    OID_TIMESTAMPTZ, OID_TIMETZ, OID_TSQUERY, OID_TSVECTOR, OID_TXID_SNAPSHOT, OID_UNKNOWN,
    OID_UUID, OID_VARBIT, OID_VARCHAR, OID_VOID, OID_XID, OID_XID8, OID_XML,
};
use rusty_types::typeio::{TypeIo, TypeIoError};

use crate::error::FuncError;
use crate::hooks::{cast_to_domain, enum_from_label, lookup_domain, resolve_domain};
use crate::registry::{OID_ANY, Registry, scalar};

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

fn passthrough_recv(args: &[Datum]) -> Result<Datum, FuncError> {
    let bytes = bytea_arg(args, 0)?;
    let text = std::str::from_utf8(bytes)
        .map_err(|_| FuncError::InvalidTextRepresentation("invalid input syntax".into()))?;
    Ok(Datum::Text(text.to_owned()))
}

fn passthrough_send(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.first() {
        Some(Datum::Text(v)) => Ok(Datum::Bytea(v.as_bytes().to_vec())),
        Some(Datum::Bytea(v)) => Ok(Datum::Bytea(v.clone())),
        Some(Datum::Null) => Ok(Datum::Null),
        Some(other) => Ok(Datum::Bytea(other.to_string().into_bytes())),
        None => Err(FuncError::InvalidArgument("missing argument".into())),
    }
}

fn void_recv_fn(_args: &[Datum]) -> Result<Datum, FuncError> {
    // Consumes no bytes; returns void.
    Ok(Datum::Null)
}

fn void_send_fn(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bytea(Vec::new()))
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
        "regprocedurerecv",
        "regproceduresend",
        OID_REGPROCEDURE,
        OID_REGPROCEDURE
    );
    register_pair!(
        registry,
        "regoperrecv",
        "regopersend",
        OID_REGOPER,
        OID_REGOPER
    );
    register_pair!(
        registry,
        "regoperatorrecv",
        "regoperatorsend",
        OID_REGOPERATOR,
        OID_REGOPERATOR
    );
    register_pair!(
        registry,
        "regconfigrecv",
        "regconfigsend",
        OID_REGCONFIG,
        OID_REGCONFIG
    );
    register_pair!(
        registry,
        "regdictionaryrecv",
        "regdictionarysend",
        OID_REGDICTIONARY,
        OID_REGDICTIONARY
    );
    register_pair!(
        registry,
        "regcollationrecv",
        "regcollationsend",
        OID_REGCOLLATION,
        OID_REGCOLLATION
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

    // Polymorphic binary receive and send functions.
    scalar(
        registry,
        "array_recv",
        &[OID_BYTEA, OID_OID, OID_INT4],
        OID_ANY,
        true,
        array_recv,
    )?;
    scalar(
        registry,
        "array_send",
        &[OID_ANY],
        OID_BYTEA,
        true,
        array_send,
    )?;
    scalar(
        registry,
        "enum_recv",
        &[OID_BYTEA, OID_OID],
        OID_ANY,
        true,
        enum_recv,
    )?;
    scalar(
        registry,
        "enum_send",
        &[OID_ANY],
        OID_BYTEA,
        true,
        enum_send,
    )?;
    scalar(
        registry,
        "domain_recv",
        &[OID_BYTEA, OID_OID, OID_INT4],
        OID_ANY,
        false,
        domain_recv,
    )?;
    scalar(
        registry,
        "range_recv",
        &[OID_BYTEA, OID_OID, OID_INT4],
        OID_ANY,
        true,
        range_recv,
    )?;
    scalar(
        registry,
        "range_send",
        &[OID_ANY],
        OID_BYTEA,
        true,
        range_send,
    )?;
    scalar(
        registry,
        "multirange_recv",
        &[OID_BYTEA, OID_OID, OID_INT4],
        OID_ANY,
        true,
        multirange_recv,
    )?;
    scalar(
        registry,
        "multirange_send",
        &[OID_ANY],
        OID_BYTEA,
        true,
        multirange_send,
    )?;

    // Pseudotype / catalog binary I/O.
    scalar(registry, "cstring_recv", ARG_BYTEA, OID_CSTRING, true, passthrough_recv)?;
    scalar(registry, "cstring_send", &[OID_CSTRING], OID_BYTEA, true, passthrough_send)?;
    scalar(registry, "unknownrecv", ARG_BYTEA, OID_UNKNOWN, true, passthrough_recv)?;
    scalar(registry, "unknownsend", &[OID_UNKNOWN], OID_BYTEA, true, passthrough_send)?;
    scalar(registry, "void_recv", ARG_BYTEA, OID_VOID, true, void_recv_fn)?;
    scalar(registry, "void_send", &[OID_VOID], OID_BYTEA, false, void_send_fn)?;

    scalar(registry, "pg_ddl_command_recv", ARG_BYTEA, OID_PG_DDL_COMMAND, true, passthrough_recv)?;
    scalar(registry, "pg_ddl_command_send", &[OID_PG_DDL_COMMAND], OID_BYTEA, true, passthrough_send)?;
    scalar(registry, "pg_dependencies_recv", ARG_BYTEA, OID_PG_DEPENDENCIES, true, passthrough_recv)?;
    scalar(registry, "pg_dependencies_send", &[OID_PG_DEPENDENCIES], OID_BYTEA, true, passthrough_send)?;
    scalar(registry, "pg_ndistinct_recv", ARG_BYTEA, OID_PG_NDISTINCT, true, passthrough_recv)?;
    scalar(registry, "pg_ndistinct_send", &[OID_PG_NDISTINCT], OID_BYTEA, true, passthrough_send)?;
    scalar(registry, "pg_mcv_list_recv", ARG_BYTEA, OID_PG_MCV_LIST, true, passthrough_recv)?;
    scalar(registry, "pg_mcv_list_send", &[OID_PG_MCV_LIST], OID_BYTEA, true, passthrough_send)?;
    scalar(registry, "pg_node_tree_recv", ARG_BYTEA, OID_PG_NODE_TREE, true, passthrough_recv)?;
    scalar(registry, "pg_node_tree_send", &[OID_PG_NODE_TREE], OID_BYTEA, true, passthrough_send)?;
    scalar(registry, "pg_snapshot_recv", ARG_BYTEA, OID_PG_SNAPSHOT, true, passthrough_recv)?;
    scalar(registry, "pg_snapshot_send", &[OID_PG_SNAPSHOT], OID_BYTEA, true, passthrough_send)?;
    scalar(registry, "txid_snapshot_recv", ARG_BYTEA, OID_TXID_SNAPSHOT, true, passthrough_recv)?;
    scalar(registry, "txid_snapshot_send", &[OID_TXID_SNAPSHOT], OID_BYTEA, true, passthrough_send)?;
    Ok(())
}

/// Extracts a bytea argument.
fn bytea_arg(args: &[Datum], index: usize) -> Result<&[u8], FuncError> {
    match args.get(index) {
        Some(Datum::Bytea(bytes)) => Ok(bytes.as_slice()),
        Some(other) => Err(FuncError::InvalidArgument(format!(
            "expected bytea, got {}",
            other.type_name()
        ))),
        None => Err(FuncError::InvalidArgument(
            "missing bytea argument".into(),
        )),
    }
}

/// Extracts an OID argument.
fn oid_arg(args: &[Datum], index: usize) -> Result<u32, FuncError> {
    match args.get(index) {
        Some(Datum::Oid(value)) => Ok(*value),
        Some(other) => Err(FuncError::InvalidArgument(format!(
            "expected oid, got {}",
            other.type_name()
        ))),
        None => Err(FuncError::InvalidArgument("missing oid argument".into())),
    }
}

/// Extracts an optional typmod argument; NULL and negative values mean none.
fn typmod_arg(args: &[Datum], index: usize) -> Option<i32> {
    match args.get(index) {
        Some(Datum::Int4(value)) if *value >= 0 => Some(*value),
        _ => None,
    }
}

/// `array_recv(bytea, oid, int4)`: decodes a binary array with the given
/// element type OID.
///
/// The typmod argument is accepted for signature compatibility; array
/// element typmods are not applied when decoding binary input.
fn array_recv(args: &[Datum]) -> Result<Datum, FuncError> {
    let bytes = bytea_arg(args, 0)?;
    let element_oid = oid_arg(args, 1)?;
    let _typmod = typmod_arg(args, 2);
    TypeIo::array_from_binary(element_oid, bytes).map_err(convert_type_io_error)
}

/// `array_send(anyarray)`: encodes an array in binary format.
fn array_send(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.first() {
        Some(Datum::Array(_)) => TypeIo::to_binary(&args[0])
            .map(Datum::Bytea)
            .map_err(convert_type_io_error),
        Some(other) => Err(FuncError::InvalidArgument(format!(
            "expected array, got {}",
            other.type_name()
        ))),
        None => Err(FuncError::InvalidArgument("missing array argument".into())),
    }
}

/// `enum_recv(bytea, oid)`: decodes an enum label for the given enum type OID.
fn enum_recv(args: &[Datum]) -> Result<Datum, FuncError> {
    let bytes = bytea_arg(args, 0)?;
    let oid = oid_arg(args, 1)?;
    let label = std::str::from_utf8(bytes)
        .map_err(|_| FuncError::InvalidTextRepresentation("invalid enum label".into()))?;
    enum_from_label(oid, label)
}

/// `enum_send(anyenum)`: encodes an enum value as its label bytes.
fn enum_send(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.first() {
        Some(Datum::Enum { label, .. }) | Some(Datum::Text(label)) => {
            Ok(Datum::Bytea(label.as_bytes().to_vec()))
        }
        Some(other) => Err(FuncError::InvalidArgument(format!(
            "expected enum, got {}",
            other.type_name()
        ))),
        None => Err(FuncError::InvalidArgument("missing enum argument".into())),
    }
}

/// Validates a parsed value against the domain resolved for `value`, falling
/// back to the domain registered for `oid` and finally an unconstrained domain.
fn validate_domain_value(value: Datum, oid: u32) -> Result<Datum, FuncError> {
    let domain = lookup_domain(&value)
        .or_else(|| lookup_domain(&Datum::Oid(oid)))
        .unwrap_or_else(|| resolve_domain(&value));
    cast_to_domain(&value, &domain)
}

/// `domain_recv(bytea, oid, int4)`: decodes a value over the base type `oid`
/// and checks it against the domain returned by the installed hook.
fn domain_recv(args: &[Datum]) -> Result<Datum, FuncError> {
    let bytes = bytea_arg(args, 0)?;
    let oid = oid_arg(args, 1)?;
    let typmod = typmod_arg(args, 2);
    let value =
        match TypeIo::from_binary_typmod(oid, bytes, typmod) {
            Ok(value) => value,
            Err(error) if error.sqlstate() == "42704" => {
                let domain = lookup_domain(&Datum::Oid(oid))
                    .ok_or_else(|| convert_type_io_error(error))?;
                let value = TypeIo::from_binary_typmod(domain.base_oid, bytes, typmod)
                    .map_err(convert_type_io_error)?;
                return cast_to_domain(&value, &domain);
            }
            Err(error) => return Err(convert_type_io_error(error)),
        };
    validate_domain_value(value, oid)
}

/// `range_recv(bytea, oid, int4)`: decodes a binary range of the given type
/// OID.
fn range_recv(args: &[Datum]) -> Result<Datum, FuncError> {
    let bytes = bytea_arg(args, 0)?;
    let oid = oid_arg(args, 1)?;
    let _typmod = typmod_arg(args, 2);
    let datum = TypeIo::from_binary(oid, bytes).map_err(convert_type_io_error)?;
    if !matches!(datum, Datum::Range(_)) {
        return Err(FuncError::InvalidArgument(format!(
            "type OID {oid} is not a range type"
        )));
    }
    Ok(datum)
}

/// `range_send(anyrange)`: encodes a range in binary format.
fn range_send(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.first() {
        Some(Datum::Range(_)) => TypeIo::to_binary(&args[0])
            .map(Datum::Bytea)
            .map_err(convert_type_io_error),
        Some(other) => Err(FuncError::InvalidArgument(format!(
            "expected range, got {}",
            other.type_name()
        ))),
        None => Err(FuncError::InvalidArgument("missing range argument".into())),
    }
}

/// `multirange_recv(bytea, oid, int4)`: decodes a binary multirange of the
/// given type OID.
fn multirange_recv(args: &[Datum]) -> Result<Datum, FuncError> {
    let bytes = bytea_arg(args, 0)?;
    let oid = oid_arg(args, 1)?;
    let _typmod = typmod_arg(args, 2);
    let datum = TypeIo::from_binary(oid, bytes).map_err(convert_type_io_error)?;
    if !matches!(datum, Datum::Multirange(_)) {
        return Err(FuncError::InvalidArgument(format!(
            "type OID {oid} is not a multirange type"
        )));
    }
    Ok(datum)
}

/// `multirange_send(anymultirange)`: encodes a multirange in binary format.
fn multirange_send(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.first() {
        Some(Datum::Multirange(_)) => TypeIo::to_binary(&args[0])
            .map(Datum::Bytea)
            .map_err(convert_type_io_error),
        Some(other) => Err(FuncError::InvalidArgument(format!(
            "expected multirange, got {}",
            other.type_name()
        ))),
        None => Err(FuncError::InvalidArgument(
            "missing multirange argument".into(),
        )),
    }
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
