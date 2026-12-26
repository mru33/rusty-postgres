//! Type introspection and type-input validation functions.

use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BOOL, OID_BPCHAR, OID_BYTEA, OID_CHAR, OID_CIDR, OID_DATE, OID_DATEMULTIRANGE,
    OID_DATERANGE, OID_FLOAT4, OID_FLOAT8, OID_INET, OID_INT2, OID_INT4, OID_INT4MULTIRANGE,
    OID_INT4RANGE, OID_INT8, OID_INT8MULTIRANGE, OID_INT8RANGE, OID_INTERVAL, OID_JSON, OID_JSONB,
    OID_JSONPATH, OID_MACADDR, OID_MONEY, OID_NAME, OID_NUMERIC, OID_NUMMULTIRANGE, OID_NUMRANGE,
    OID_OID, OID_TEXT, OID_TIME, OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_TIMETZ, OID_TSMULTIRANGE,
    OID_TSQUERY, OID_TSRANGE, OID_TSVECTOR, OID_UUID, OID_VARCHAR, OID_XML,
};
use rusty_types::typeio::TypeIo;

use crate::cast::cast;
use crate::error::FuncError;
use crate::oid_names::OID_TEXT_ARRAY;
use crate::registry::{Registry, scalar};

/// `regtype`, the OID-alias type returned by `to_regtype`.
const OID_REGTYPE: u32 = 2206;

/// Registers type-introspection functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    scalar(
        registry,
        "pg_input_is_valid",
        &[OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        pg_input_is_valid,
    )?;
    scalar(
        registry,
        "pg_input_error_info",
        &[OID_TEXT, OID_TEXT],
        OID_TEXT_ARRAY,
        true,
        pg_input_error_info,
    )?;
    scalar(
        registry,
        "format_type",
        &[OID_OID, OID_INT4],
        OID_TEXT,
        true,
        format_type,
    )?;
    scalar(
        registry,
        "format_type",
        &[OID_INT4, OID_INT4],
        OID_TEXT,
        true,
        format_type,
    )?;
    scalar(
        registry,
        "format_type",
        &[OID_INT8, OID_INT4],
        OID_TEXT,
        true,
        format_type,
    )?;
    scalar(
        registry,
        "to_regtype",
        &[OID_TEXT],
        OID_REGTYPE,
        true,
        to_regtype,
    )?;
    Ok(())
}

/// Extracts a text argument.
fn text_arg(args: &[Datum], index: usize) -> Result<&str, FuncError> {
    match args.get(index) {
        Some(Datum::Text(value)) => Ok(value),
        other => Err(wrong_type("text", other)),
    }
}

/// Extracts an `int4` argument.
fn int_arg(args: &[Datum], index: usize) -> Result<i32, FuncError> {
    match args.get(index) {
        Some(Datum::Int4(value)) => Ok(*value),
        other => Err(wrong_type("integer", other)),
    }
}

/// Extracts an OID argument, accepting an integer too.
fn oid_arg(args: &[Datum], index: usize) -> Result<u32, FuncError> {
    match args.get(index) {
        Some(Datum::Oid(value)) => Ok(*value),
        Some(Datum::Int4(value)) => u32::try_from(*value).map_err(|_| FuncError::Overflow),
        other => Err(wrong_type("oid", other)),
    }
}

/// Builds an error for an argument of an unexpected type.
fn wrong_type(expected: &str, actual: Option<&Datum>) -> FuncError {
    match actual {
        Some(value) => {
            FuncError::InvalidArgument(format!("expected {expected}, got {}", value.type_name()))
        }
        None => FuncError::InvalidArgument(format!("missing {expected} argument")),
    }
}

/// Resolves a SQL type name to its OID, accepting common aliases, a
/// `pg_catalog.` prefix and a parenthesized typmod.
pub(crate) fn resolve_type_name(name: &str) -> Option<u32> {
    let normalized = name.trim().to_ascii_lowercase();
    let normalized = normalized
        .strip_prefix("pg_catalog.")
        .unwrap_or(&normalized);
    let base = match normalized.find('(') {
        Some(position) => normalized[..position].trim(),
        None => normalized,
    };
    let oid = match base {
        "bool" | "boolean" => OID_BOOL,
        "bytea" => OID_BYTEA,
        "char" | "\"char\"" => OID_CHAR,
        "name" => OID_NAME,
        "int8" | "bigint" => OID_INT8,
        "int2" | "smallint" => OID_INT2,
        "int4" | "integer" | "int" => OID_INT4,
        "text" => OID_TEXT,
        "oid" => OID_OID,
        "json" => OID_JSON,
        "jsonb" => OID_JSONB,
        "jsonpath" => OID_JSONPATH,
        "xml" => OID_XML,
        "money" => OID_MONEY,
        "tsvector" => OID_TSVECTOR,
        "tsquery" => OID_TSQUERY,
        "float4" | "real" => OID_FLOAT4,
        "float8" | "double precision" => OID_FLOAT8,
        "date" => OID_DATE,
        "time" | "time without time zone" => OID_TIME,
        "timetz" | "time with time zone" => OID_TIMETZ,
        "timestamp" | "timestamp without time zone" => OID_TIMESTAMP,
        "timestamptz" | "timestamp with time zone" => OID_TIMESTAMPTZ,
        "interval" => OID_INTERVAL,
        "numeric" | "decimal" => OID_NUMERIC,
        "uuid" => OID_UUID,
        "inet" => OID_INET,
        "cidr" => OID_CIDR,
        "macaddr" => OID_MACADDR,
        "macaddr8" => rusty_types::oid::OID_MACADDR8,
        "bit" => rusty_types::oid::OID_BIT,
        "varbit" | "bit varying" => rusty_types::oid::OID_VARBIT,
        "varchar" | "character varying" => OID_VARCHAR,
        "bpchar" | "character" => OID_BPCHAR,
        "int4range" => OID_INT4RANGE,
        "int8range" => OID_INT8RANGE,
        "numrange" => OID_NUMRANGE,
        "daterange" => OID_DATERANGE,
        "tsrange" => OID_TSRANGE,
        "int4multirange" => OID_INT4MULTIRANGE,
        "int8multirange" => OID_INT8MULTIRANGE,
        "nummultirange" => OID_NUMMULTIRANGE,
        "datemultirange" => OID_DATEMULTIRANGE,
        "tsmultirange" => OID_TSMULTIRANGE,
        "text[]" => OID_TEXT_ARRAY,
        "int4[]" | "integer[]" => rusty_types::oid::OID_INT4_ARRAY,
        "int8[]" | "bigint[]" => rusty_types::oid::OID_INT8_ARRAY,
        "bool[]" | "boolean[]" => rusty_types::oid::OID_BOOL_ARRAY,
        "numeric[]" | "decimal[]" => rusty_types::oid::OID_NUMERIC_ARRAY,
        "float8[]" | "double precision[]" => rusty_types::oid::OID_FLOAT8_ARRAY,
        "uuid[]" => rusty_types::oid::OID_UUID_ARRAY,
        "jsonb[]" => rusty_types::oid::OID_JSONB_ARRAY,
        _ => return None,
    };
    Some(oid)
}

/// The outcome of parsing a type input value: valid, or an error with a
/// SQLSTATE and message.
enum InputResult {
    /// The text is valid for the type.
    Valid,
    /// The text is invalid.
    Invalid {
        /// Five-character SQLSTATE.
        sqlstate: String,
        /// Human-readable message.
        message: String,
    },
}

/// Parses `text` as `oid`, falling back to the cast graph for types that
/// [`TypeIo`] does not know.
fn input_result(text: &str, oid: u32) -> InputResult {
    match TypeIo::from_text(oid, text) {
        Ok(_) => InputResult::Valid,
        Err(error) if error.sqlstate() == "42704" => {
            match cast(&Datum::Text(text.to_owned()), oid) {
                Ok(_) => InputResult::Valid,
                Err(error) => InputResult::Invalid {
                    sqlstate: error.sqlstate().to_owned(),
                    message: error.to_string(),
                },
            }
        }
        Err(error) => InputResult::Invalid {
            sqlstate: error.sqlstate().to_owned(),
            message: error.message().to_owned(),
        },
    }
}

/// Resolves a type-name argument, reporting an unknown type.
fn type_oid_arg(args: &[Datum], index: usize) -> Result<u32, FuncError> {
    let name = text_arg(args, index)?;
    resolve_type_name(name)
        .ok_or_else(|| FuncError::InvalidArgument(format!("type \"{name}\" does not exist")))
}

/// `pg_input_is_valid(text, type_name)`.
fn pg_input_is_valid(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let oid = type_oid_arg(args, 1)?;
    Ok(Datum::Bool(matches!(
        input_result(text, oid),
        InputResult::Valid
    )))
}

/// `pg_input_error_info(text, type_name)`.
///
/// Returns `NULL` for valid input, otherwise a `text[]` of message, SQLSTATE
/// and detail (the detail element is `NULL`, since [`TypeIo`] errors carry no
/// detail field).
fn pg_input_error_info(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let oid = type_oid_arg(args, 1)?;
    Ok(match input_result(text, oid) {
        InputResult::Valid => Datum::Null,
        InputResult::Invalid { sqlstate, message } => Datum::Array(vec![
            Datum::Text(message),
            Datum::Text(sqlstate),
            Datum::Null,
        ]),
    })
}

/// `format_type(oid, typmod)`.
fn format_type(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = oid_arg(args, 0)?;
    let typmod = int_arg(args, 1)?;
    let name = crate::type_name(oid);
    if oid == 0 || name == "unknown" {
        return Err(FuncError::InvalidArgument(format!(
            "type with OID {oid} does not exist"
        )));
    }
    Ok(Datum::Text(apply_typmod(name, oid, typmod)))
}

/// Appends a typmod suffix when PostgreSQL would display one.
fn apply_typmod(name: &str, oid: u32, typmod: i32) -> String {
    if typmod < 0 {
        return name.to_owned();
    }
    match oid {
        OID_NUMERIC if typmod >= 4 => {
            let encoded = typmod - 4;
            let precision = encoded >> 16;
            let scale = encoded & 0xffff;
            format!("numeric({precision},{scale})")
        }
        OID_VARCHAR if typmod >= 4 => format!("character varying({})", typmod - 4),
        OID_BPCHAR if typmod >= 4 => format!("character({})", typmod - 4),
        OID_TIMESTAMP => format!("timestamp({typmod}) without time zone"),
        OID_TIMESTAMPTZ => format!("timestamp({typmod}) with time zone"),
        OID_TIME => format!("time({typmod}) without time zone"),
        OID_TIMETZ => format!("time({typmod}) with time zone"),
        OID_INTERVAL => format!("interval({typmod})"),
        _ => name.to_owned(),
    }
}

/// `to_regtype(text)`.
fn to_regtype(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    Ok(resolve_type_name(name).map_or(Datum::Null, Datum::Oid))
}
