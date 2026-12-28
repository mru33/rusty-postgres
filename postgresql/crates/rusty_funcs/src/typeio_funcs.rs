//! PostgreSQL type text input, output and typmod functions.
//!
//! Every supported type is exposed under the names PostgreSQL uses in
//! `pg_proc`: `<type>in` parses text through [`TypeIo::from_text`],
//! `<type>out` renders a value through [`TypeIo::to_text`], `<type>typmodin`
//! converts a list of modifiers to an encoded typmod, and `<type>typmodout`
//! renders an encoded typmod. PostgreSQL declares the output functions as
//! returning `cstring`; here they return `text`, which is how this engine
//! represents `cstring` values.

use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BIT, OID_BOOL, OID_BOX, OID_BPCHAR, OID_BYTEA, OID_CHAR, OID_CID, OID_CIDR, OID_CIRCLE,
    OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INET, OID_INT2, OID_INT2VECTOR, OID_INT4, OID_INT8,
    OID_INTERVAL, OID_JSON, OID_JSONB, OID_JSONPATH, OID_LINE, OID_LSEG, OID_MACADDR, OID_MACADDR8,
    OID_MONEY, OID_NAME, OID_NUMERIC, OID_OID, OID_OIDVECTOR, OID_PATH, OID_PG_LSN, OID_POINT,
    OID_POLYGON, OID_REGCLASS, OID_REGCOLLATION, OID_REGCONFIG, OID_REGDICTIONARY,
    OID_REGNAMESPACE, OID_REGOPER, OID_REGOPERATOR, OID_REGPROC, OID_REGPROCEDURE, OID_REGROLE,
    OID_REGTYPE, OID_TEXT, OID_TEXT_ARRAY, OID_TID, OID_TIME, OID_TIMESTAMP, OID_TIMESTAMPTZ,
    OID_TIMETZ, OID_TSQUERY, OID_TSVECTOR, OID_UUID, OID_VARBIT, OID_VARCHAR, OID_XID, OID_XID8,
    OID_XML,
};
use rusty_types::typeio::{TypeIo, TypeIoError};

use crate::error::FuncError;
use crate::function::ScalarFn;
use crate::registry::{Registry, scalar};

/// One type's text input and output function pair.
struct TypeIoEntry {
    /// Name of the text input function.
    input: &'static str,
    /// Name of the text output function.
    output: &'static str,
    /// OID of the type being parsed or rendered.
    type_oid: u32,
    /// Declared argument types of the output function.
    ///
    /// This is normally a single [`TypeIoEntry::type_oid`] except for types
    /// represented by [`Datum::Text`] (`text`, `varchar`, `bpchar`, `name`,
    /// `char`), whose Rust value carries the `text` type OID.
    output_args: &'static [u32],
    /// Implementation of the input function.
    input_fn: ScalarFn,
}

/// One type's typmod conversion function pair.
struct TypmodEntry {
    /// Name of the typmod input function.
    input: &'static str,
    /// Name of the typmod output function.
    output: &'static str,
    /// Implementation of the typmod input function.
    input_fn: ScalarFn,
    /// Implementation of the typmod output function.
    output_fn: ScalarFn,
}

/// Generates an input function for one type OID.
macro_rules! input_fn {
    ($name:ident, $type_oid:expr) => {
        fn $name(args: &[Datum]) -> Result<Datum, FuncError> {
            type_in($type_oid, args)
        }
    };
}

/// Generates typmod input and output functions for one type OID.
macro_rules! typmod_fns {
    ($in_name:ident, $out_name:ident, $type_oid:expr) => {
        fn $in_name(args: &[Datum]) -> Result<Datum, FuncError> {
            typmod_in($type_oid, args)
        }
        fn $out_name(args: &[Datum]) -> Result<Datum, FuncError> {
            typmod_out($type_oid, args)
        }
    };
}

input_fn!(boolin, OID_BOOL);
input_fn!(int2in, OID_INT2);
input_fn!(int4in, OID_INT4);
input_fn!(int8in, OID_INT8);
input_fn!(oidin, OID_OID);
input_fn!(tidin, OID_TID);
input_fn!(xidin, OID_XID);
input_fn!(xid8in, OID_XID8);
input_fn!(cidin, OID_CID);
input_fn!(int2vectorin, OID_INT2VECTOR);
input_fn!(oidvectorin, OID_OIDVECTOR);
input_fn!(float4in, OID_FLOAT4);
input_fn!(float8in, OID_FLOAT8);
input_fn!(numeric_in, OID_NUMERIC);
input_fn!(textin, OID_TEXT);
input_fn!(varcharin, OID_VARCHAR);
input_fn!(bpcharin, OID_BPCHAR);
input_fn!(namein, OID_NAME);
input_fn!(charin, OID_CHAR);
input_fn!(byteain, OID_BYTEA);
input_fn!(date_in, OID_DATE);
input_fn!(time_in, OID_TIME);
input_fn!(timetz_in, OID_TIMETZ);
input_fn!(timestamp_in, OID_TIMESTAMP);
input_fn!(timestamptz_in, OID_TIMESTAMPTZ);
input_fn!(interval_in, OID_INTERVAL);
input_fn!(uuid_in, OID_UUID);
input_fn!(json_in, OID_JSON);
input_fn!(jsonb_in, OID_JSONB);
input_fn!(inet_in, OID_INET);
input_fn!(cidr_in, OID_CIDR);
input_fn!(macaddr_in, OID_MACADDR);
input_fn!(macaddr8_in, OID_MACADDR8);
input_fn!(bit_in, OID_BIT);
input_fn!(varbit_in, OID_VARBIT);
input_fn!(point_in, OID_POINT);
input_fn!(line_in, OID_LINE);
input_fn!(lseg_in, OID_LSEG);
input_fn!(box_in, OID_BOX);
input_fn!(path_in, OID_PATH);
input_fn!(poly_in, OID_POLYGON);
input_fn!(circle_in, OID_CIRCLE);
input_fn!(tsvectorin, OID_TSVECTOR);
input_fn!(tsqueryin, OID_TSQUERY);
input_fn!(cash_in, OID_MONEY);
input_fn!(xml_in, OID_XML);
input_fn!(jsonpath_in, OID_JSONPATH);
input_fn!(pg_lsn_in, OID_PG_LSN);
input_fn!(regclassin, OID_REGCLASS);
input_fn!(regtypein, OID_REGTYPE);
input_fn!(regprocin, OID_REGPROC);
input_fn!(regprocedurein, OID_REGPROCEDURE);
input_fn!(regoperin, OID_REGOPER);
input_fn!(regoperatorin, OID_REGOPERATOR);
input_fn!(regconfigin, OID_REGCONFIG);
input_fn!(regdictionaryin, OID_REGDICTIONARY);
input_fn!(regcollationin, OID_REGCOLLATION);
input_fn!(regnamespacein, OID_REGNAMESPACE);
input_fn!(regrolein, OID_REGROLE);

typmod_fns!(bpchartypmodin, bpchartypmodout, OID_BPCHAR);
typmod_fns!(varchartypmodin, varchartypmodout, OID_VARCHAR);
typmod_fns!(numerictypmodin, numerictypmodout, OID_NUMERIC);
typmod_fns!(intervaltypmodin, intervaltypmodout, OID_INTERVAL);
typmod_fns!(bittypmodin, bittypmodout, OID_BIT);
typmod_fns!(varbittypmodin, varbittypmodout, OID_VARBIT);
typmod_fns!(timestamptypmodin, timestamptypmodout, OID_TIMESTAMP);
typmod_fns!(timestamptztypmodin, timestamptztypmodout, OID_TIMESTAMPTZ);
typmod_fns!(timetypmodin, timetypmodout, OID_TIME);
typmod_fns!(timetztypmodin, timetztypmodout, OID_TIMETZ);

/// Every registered type input/output pair.
///
/// Range types are not listed because PostgreSQL has no per-range `*_in`
/// functions in `pg_proc`; it uses the polymorphic `range_in`/`range_out`.
const TYPES: &[TypeIoEntry] = &[
    TypeIoEntry {
        input: "boolin",
        output: "boolout",
        type_oid: OID_BOOL,
        output_args: &[OID_BOOL],
        input_fn: boolin,
    },
    TypeIoEntry {
        input: "int2in",
        output: "int2out",
        type_oid: OID_INT2,
        output_args: &[OID_INT2],
        input_fn: int2in,
    },
    TypeIoEntry {
        input: "int4in",
        output: "int4out",
        type_oid: OID_INT4,
        output_args: &[OID_INT4],
        input_fn: int4in,
    },
    TypeIoEntry {
        input: "int8in",
        output: "int8out",
        type_oid: OID_INT8,
        output_args: &[OID_INT8],
        input_fn: int8in,
    },
    TypeIoEntry {
        input: "oidin",
        output: "oidout",
        type_oid: OID_OID,
        output_args: &[OID_OID],
        input_fn: oidin,
    },
    TypeIoEntry {
        input: "tidin",
        output: "tidout",
        type_oid: OID_TID,
        output_args: &[OID_TID],
        input_fn: tidin,
    },
    TypeIoEntry {
        input: "xidin",
        output: "xidout",
        type_oid: OID_XID,
        output_args: &[OID_XID],
        input_fn: xidin,
    },
    TypeIoEntry {
        input: "xid8in",
        output: "xid8out",
        type_oid: OID_XID8,
        output_args: &[OID_XID8],
        input_fn: xid8in,
    },
    TypeIoEntry {
        input: "cidin",
        output: "cidout",
        type_oid: OID_CID,
        output_args: &[OID_CID],
        input_fn: cidin,
    },
    TypeIoEntry {
        input: "int2vectorin",
        output: "int2vectorout",
        type_oid: OID_INT2VECTOR,
        output_args: &[OID_INT2VECTOR],
        input_fn: int2vectorin,
    },
    TypeIoEntry {
        input: "oidvectorin",
        output: "oidvectorout",
        type_oid: OID_OIDVECTOR,
        output_args: &[OID_OIDVECTOR],
        input_fn: oidvectorin,
    },
    TypeIoEntry {
        input: "float4in",
        output: "float4out",
        type_oid: OID_FLOAT4,
        output_args: &[OID_FLOAT4],
        input_fn: float4in,
    },
    TypeIoEntry {
        input: "float8in",
        output: "float8out",
        type_oid: OID_FLOAT8,
        output_args: &[OID_FLOAT8],
        input_fn: float8in,
    },
    TypeIoEntry {
        input: "numeric_in",
        output: "numeric_out",
        type_oid: OID_NUMERIC,
        output_args: &[OID_NUMERIC],
        input_fn: numeric_in,
    },
    TypeIoEntry {
        input: "textin",
        output: "textout",
        type_oid: OID_TEXT,
        output_args: &[OID_TEXT],
        input_fn: textin,
    },
    TypeIoEntry {
        input: "varcharin",
        output: "varcharout",
        type_oid: OID_VARCHAR,
        output_args: &[OID_TEXT],
        input_fn: varcharin,
    },
    TypeIoEntry {
        input: "bpcharin",
        output: "bpcharout",
        type_oid: OID_BPCHAR,
        output_args: &[OID_TEXT],
        input_fn: bpcharin,
    },
    TypeIoEntry {
        input: "namein",
        output: "nameout",
        type_oid: OID_NAME,
        output_args: &[OID_TEXT],
        input_fn: namein,
    },
    TypeIoEntry {
        input: "charin",
        output: "charout",
        type_oid: OID_CHAR,
        output_args: &[OID_TEXT],
        input_fn: charin,
    },
    TypeIoEntry {
        input: "byteain",
        output: "byteaout",
        type_oid: OID_BYTEA,
        output_args: &[OID_BYTEA],
        input_fn: byteain,
    },
    TypeIoEntry {
        input: "date_in",
        output: "date_out",
        type_oid: OID_DATE,
        output_args: &[OID_DATE],
        input_fn: date_in,
    },
    TypeIoEntry {
        input: "time_in",
        output: "time_out",
        type_oid: OID_TIME,
        output_args: &[OID_TIME],
        input_fn: time_in,
    },
    TypeIoEntry {
        input: "timetz_in",
        output: "timetz_out",
        type_oid: OID_TIMETZ,
        output_args: &[OID_TIMETZ],
        input_fn: timetz_in,
    },
    TypeIoEntry {
        input: "timestamp_in",
        output: "timestamp_out",
        type_oid: OID_TIMESTAMP,
        output_args: &[OID_TIMESTAMP],
        input_fn: timestamp_in,
    },
    TypeIoEntry {
        input: "timestamptz_in",
        output: "timestamptz_out",
        type_oid: OID_TIMESTAMPTZ,
        output_args: &[OID_TIMESTAMPTZ],
        input_fn: timestamptz_in,
    },
    TypeIoEntry {
        input: "interval_in",
        output: "interval_out",
        type_oid: OID_INTERVAL,
        output_args: &[OID_INTERVAL],
        input_fn: interval_in,
    },
    TypeIoEntry {
        input: "uuid_in",
        output: "uuid_out",
        type_oid: OID_UUID,
        output_args: &[OID_UUID],
        input_fn: uuid_in,
    },
    TypeIoEntry {
        input: "json_in",
        output: "json_out",
        type_oid: OID_JSON,
        output_args: &[OID_JSON],
        input_fn: json_in,
    },
    TypeIoEntry {
        input: "jsonb_in",
        output: "jsonb_out",
        type_oid: OID_JSONB,
        output_args: &[OID_JSONB],
        input_fn: jsonb_in,
    },
    TypeIoEntry {
        input: "inet_in",
        output: "inet_out",
        type_oid: OID_INET,
        output_args: &[OID_INET],
        input_fn: inet_in,
    },
    TypeIoEntry {
        input: "cidr_in",
        output: "cidr_out",
        type_oid: OID_CIDR,
        output_args: &[OID_CIDR],
        input_fn: cidr_in,
    },
    TypeIoEntry {
        input: "macaddr_in",
        output: "macaddr_out",
        type_oid: OID_MACADDR,
        output_args: &[OID_MACADDR],
        input_fn: macaddr_in,
    },
    TypeIoEntry {
        input: "macaddr8_in",
        output: "macaddr8_out",
        type_oid: OID_MACADDR8,
        output_args: &[OID_MACADDR8],
        input_fn: macaddr8_in,
    },
    TypeIoEntry {
        input: "bit_in",
        output: "bit_out",
        type_oid: OID_BIT,
        output_args: &[OID_BIT],
        input_fn: bit_in,
    },
    TypeIoEntry {
        input: "varbit_in",
        output: "varbit_out",
        type_oid: OID_VARBIT,
        output_args: &[OID_VARBIT],
        input_fn: varbit_in,
    },
    TypeIoEntry {
        input: "point_in",
        output: "point_out",
        type_oid: OID_POINT,
        output_args: &[OID_POINT],
        input_fn: point_in,
    },
    TypeIoEntry {
        input: "line_in",
        output: "line_out",
        type_oid: OID_LINE,
        output_args: &[OID_LINE],
        input_fn: line_in,
    },
    TypeIoEntry {
        input: "lseg_in",
        output: "lseg_out",
        type_oid: OID_LSEG,
        output_args: &[OID_LSEG],
        input_fn: lseg_in,
    },
    TypeIoEntry {
        input: "box_in",
        output: "box_out",
        type_oid: OID_BOX,
        output_args: &[OID_BOX],
        input_fn: box_in,
    },
    TypeIoEntry {
        input: "path_in",
        output: "path_out",
        type_oid: OID_PATH,
        output_args: &[OID_PATH],
        input_fn: path_in,
    },
    TypeIoEntry {
        input: "poly_in",
        output: "poly_out",
        type_oid: OID_POLYGON,
        output_args: &[OID_POLYGON],
        input_fn: poly_in,
    },
    TypeIoEntry {
        input: "circle_in",
        output: "circle_out",
        type_oid: OID_CIRCLE,
        output_args: &[OID_CIRCLE],
        input_fn: circle_in,
    },
    TypeIoEntry {
        input: "tsvectorin",
        output: "tsvectorout",
        type_oid: OID_TSVECTOR,
        output_args: &[OID_TSVECTOR],
        input_fn: tsvectorin,
    },
    TypeIoEntry {
        input: "tsqueryin",
        output: "tsqueryout",
        type_oid: OID_TSQUERY,
        output_args: &[OID_TSQUERY],
        input_fn: tsqueryin,
    },
    TypeIoEntry {
        input: "cash_in",
        output: "cash_out",
        type_oid: OID_MONEY,
        output_args: &[OID_MONEY],
        input_fn: cash_in,
    },
    TypeIoEntry {
        input: "xml_in",
        output: "xml_out",
        type_oid: OID_XML,
        output_args: &[OID_XML],
        input_fn: xml_in,
    },
    TypeIoEntry {
        input: "jsonpath_in",
        output: "jsonpath_out",
        type_oid: OID_JSONPATH,
        output_args: &[OID_JSONPATH],
        input_fn: jsonpath_in,
    },
    TypeIoEntry {
        input: "pg_lsn_in",
        output: "pg_lsn_out",
        type_oid: OID_PG_LSN,
        output_args: &[OID_PG_LSN],
        input_fn: pg_lsn_in,
    },
    TypeIoEntry {
        input: "regclassin",
        output: "regclassout",
        type_oid: OID_REGCLASS,
        output_args: &[OID_REGCLASS],
        input_fn: regclassin,
    },
    TypeIoEntry {
        input: "regtypein",
        output: "regtypeout",
        type_oid: OID_REGTYPE,
        output_args: &[OID_REGTYPE],
        input_fn: regtypein,
    },
    TypeIoEntry {
        input: "regprocin",
        output: "regprocout",
        type_oid: OID_REGPROC,
        output_args: &[OID_REGPROC],
        input_fn: regprocin,
    },
    TypeIoEntry {
        input: "regprocedurein",
        output: "regprocedureout",
        type_oid: OID_REGPROCEDURE,
        output_args: &[OID_REGPROCEDURE],
        input_fn: regprocedurein,
    },
    TypeIoEntry {
        input: "regoperin",
        output: "regoperout",
        type_oid: OID_REGOPER,
        output_args: &[OID_REGOPER],
        input_fn: regoperin,
    },
    TypeIoEntry {
        input: "regoperatorin",
        output: "regoperatorout",
        type_oid: OID_REGOPERATOR,
        output_args: &[OID_REGOPERATOR],
        input_fn: regoperatorin,
    },
    TypeIoEntry {
        input: "regconfigin",
        output: "regconfigout",
        type_oid: OID_REGCONFIG,
        output_args: &[OID_REGCONFIG],
        input_fn: regconfigin,
    },
    TypeIoEntry {
        input: "regdictionaryin",
        output: "regdictionaryout",
        type_oid: OID_REGDICTIONARY,
        output_args: &[OID_REGDICTIONARY],
        input_fn: regdictionaryin,
    },
    TypeIoEntry {
        input: "regcollationin",
        output: "regcollationout",
        type_oid: OID_REGCOLLATION,
        output_args: &[OID_REGCOLLATION],
        input_fn: regcollationin,
    },
    TypeIoEntry {
        input: "regnamespacein",
        output: "regnamespaceout",
        type_oid: OID_REGNAMESPACE,
        output_args: &[OID_REGNAMESPACE],
        input_fn: regnamespacein,
    },
    TypeIoEntry {
        input: "regrolein",
        output: "regroleout",
        type_oid: OID_REGROLE,
        output_args: &[OID_REGROLE],
        input_fn: regrolein,
    },
];

/// Every registered typmod function pair.
const TYPMODS: &[TypmodEntry] = &[
    TypmodEntry {
        input: "bpchartypmodin",
        output: "bpchartypmodout",
        input_fn: bpchartypmodin,
        output_fn: bpchartypmodout,
    },
    TypmodEntry {
        input: "varchartypmodin",
        output: "varchartypmodout",
        input_fn: varchartypmodin,
        output_fn: varchartypmodout,
    },
    TypmodEntry {
        input: "numerictypmodin",
        output: "numerictypmodout",
        input_fn: numerictypmodin,
        output_fn: numerictypmodout,
    },
    TypmodEntry {
        input: "intervaltypmodin",
        output: "intervaltypmodout",
        input_fn: intervaltypmodin,
        output_fn: intervaltypmodout,
    },
    TypmodEntry {
        input: "bittypmodin",
        output: "bittypmodout",
        input_fn: bittypmodin,
        output_fn: bittypmodout,
    },
    TypmodEntry {
        input: "varbittypmodin",
        output: "varbittypmodout",
        input_fn: varbittypmodin,
        output_fn: varbittypmodout,
    },
    TypmodEntry {
        input: "timestamptypmodin",
        output: "timestamptypmodout",
        input_fn: timestamptypmodin,
        output_fn: timestamptypmodout,
    },
    TypmodEntry {
        input: "timestamptztypmodin",
        output: "timestamptztypmodout",
        input_fn: timestamptztypmodin,
        output_fn: timestamptztypmodout,
    },
    TypmodEntry {
        input: "timetypmodin",
        output: "timetypmodout",
        input_fn: timetypmodin,
        output_fn: timetypmodout,
    },
    TypmodEntry {
        input: "timetztypmodin",
        output: "timetztypmodout",
        input_fn: timetztypmodin,
        output_fn: timetztypmodout,
    },
];

/// Registers the type input, output and typmod functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    for entry in TYPES {
        scalar(
            registry,
            entry.input,
            &[OID_TEXT],
            entry.type_oid,
            true,
            entry.input_fn,
        )?;
        scalar(
            registry,
            entry.output,
            entry.output_args,
            OID_TEXT,
            true,
            type_out,
        )?;
    }
    for entry in TYPMODS {
        scalar(
            registry,
            entry.input,
            &[OID_TEXT_ARRAY],
            OID_INT4,
            true,
            entry.input_fn,
        )?;
        scalar(
            registry,
            entry.output,
            &[OID_INT4],
            OID_TEXT,
            true,
            entry.output_fn,
        )?;
    }
    Ok(())
}

/// Shared implementation of every `<type>in` function.
fn type_in(oid: u32, args: &[Datum]) -> Result<Datum, FuncError> {
    let text = match args.first() {
        Some(Datum::Text(value)) => value.as_str(),
        _ => {
            return Err(FuncError::InvalidArgument(
                "type input function requires a text argument".into(),
            ));
        }
    };
    TypeIo::from_text(oid, text).map_err(map_type_io_error)
}

/// Shared implementation of every `<type>out` function.
fn type_out(args: &[Datum]) -> Result<Datum, FuncError> {
    let datum = args.first().ok_or_else(|| {
        FuncError::InvalidArgument("type output function requires an argument".into())
    })?;
    TypeIo::to_text(datum)
        .map(Datum::Text)
        .map_err(map_type_io_error)
}

/// Shared implementation of every `<type>typmodin` function.
fn typmod_in(oid: u32, args: &[Datum]) -> Result<Datum, FuncError> {
    let modifiers = match args.first() {
        Some(Datum::Array(items)) => items
            .iter()
            .map(|item| match item {
                Datum::Text(value) => Ok(value.as_str()),
                _ => Err(FuncError::InvalidArgument(
                    "type modifier arguments must be text".into(),
                )),
            })
            .collect::<Result<Vec<&str>, FuncError>>()?,
        Some(Datum::Text(value)) => vec![value.as_str()],
        _ => {
            return Err(FuncError::InvalidArgument(
                "typmodin requires a text[] argument".into(),
            ));
        }
    };
    TypeIo::typmod_in(oid, &modifiers)
        .map(Datum::Int4)
        .map_err(map_type_io_error)
}

/// Shared implementation of every `<type>typmodout` function.
fn typmod_out(oid: u32, args: &[Datum]) -> Result<Datum, FuncError> {
    let typmod = match args.first() {
        Some(Datum::Int4(value)) => *value,
        _ => {
            return Err(FuncError::InvalidArgument(
                "typmodout requires an integer argument".into(),
            ));
        }
    };
    TypeIo::typmod_out(oid, typmod)
        .map(Datum::Text)
        .map_err(map_type_io_error)
}

/// Maps a [`TypeIoError`] to the matching [`FuncError`] SQLSTATE family.
fn map_type_io_error(error: TypeIoError) -> FuncError {
    let message = error.message().to_owned();
    match error.sqlstate() {
        "22P02" => FuncError::InvalidTextRepresentation(message),
        "22003" => FuncError::OutOfRange(message),
        "22007" => FuncError::InvalidDatetimeFormat(message),
        "22008" => FuncError::DateTimeFieldOutOfRange(message),
        "22009" => FuncError::TimeZoneOutOfRange(message),
        "22012" => FuncError::DivisionByZero,
        "0A000" => FuncError::Unsupported(message),
        "42704" => FuncError::UndefinedType(message),
        _ => FuncError::InvalidArgument(message),
    }
}
