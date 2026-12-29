//! Type introspection and type-input validation functions.

use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BOOL, OID_BPCHAR, OID_BYTEA, OID_CHAR, OID_CIDR, OID_DATE, OID_DATEMULTIRANGE,
    OID_DATERANGE, OID_FLOAT4, OID_FLOAT8, OID_INET, OID_INT2, OID_INT4, OID_INT4MULTIRANGE,
    OID_INT4RANGE, OID_INT8, OID_INT8MULTIRANGE, OID_INT8RANGE, OID_INTERVAL, OID_JSON, OID_JSONB,
    OID_JSONPATH, OID_MACADDR, OID_MONEY, OID_NAME, OID_NUMERIC, OID_NUMMULTIRANGE, OID_NUMRANGE,
    OID_OID, OID_REGCLASS, OID_REGCOLLATION, OID_REGNAMESPACE, OID_REGOPER, OID_REGOPERATOR,
    OID_REGPROC, OID_REGPROCEDURE, OID_REGROLE, OID_REGTYPE, OID_TEXT, OID_TIME, OID_TIMESTAMP,
    OID_TIMESTAMPTZ, OID_TIMETZ, OID_TSMULTIRANGE, OID_TSQUERY, OID_TSRANGE, OID_TSVECTOR,
    OID_UUID, OID_VARCHAR, OID_XML,
};
use rusty_types::typeio::TypeIo;

use crate::cast::cast;
use crate::error::FuncError;
use crate::oid_names::OID_TEXT_ARRAY;
use crate::registry::{Registry, scalar};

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
    for (name, ret, function) in [
        (
            "to_regclass",
            OID_REGCLASS,
            to_regclass as crate::function::ScalarFn,
        ),
        ("to_regnamespace", OID_REGNAMESPACE, to_regnamespace),
        ("to_regrole", OID_REGROLE, to_regrole),
        ("to_regproc", OID_REGPROC, to_regproc),
        ("to_regprocedure", OID_REGPROCEDURE, to_regprocedure),
        ("to_regoper", OID_REGOPER, to_regoper),
        ("to_regoperator", OID_REGOPERATOR, to_regoperator),
        ("to_regcollation", OID_REGCOLLATION, to_regcollation),
    ] {
        scalar(registry, name, &[OID_TEXT], ret, true, function)?;
    }
    scalar(
        registry,
        "to_regtypemod",
        &[OID_TEXT],
        OID_INT4,
        true,
        to_regtypemod,
    )?;
    scalar(
        registry,
        "pg_basetype",
        &[OID_REGTYPE],
        OID_REGTYPE,
        true,
        pg_basetype,
    )?;
    scalar(
        registry,
        "pg_basetype",
        &[OID_OID],
        OID_OID,
        true,
        pg_basetype,
    )?;
    scalar(
        registry,
        "pg_basetype",
        &[OID_INT4],
        OID_OID,
        true,
        pg_basetype,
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
        "pg_lsn" => rusty_types::oid::OID_PG_LSN,
        "regclass" => OID_REGCLASS,
        "regtype" => OID_REGTYPE,
        "regproc" => OID_REGPROC,
        "regprocedure" => OID_REGPROCEDURE,
        "regoper" => OID_REGOPER,
        "regoperator" => OID_REGOPERATOR,
        "regconfig" => rusty_types::oid::OID_REGCONFIG,
        "regdictionary" => rusty_types::oid::OID_REGDICTIONARY,
        "regnamespace" => OID_REGNAMESPACE,
        "regrole" => OID_REGROLE,
        "regcollation" => OID_REGCOLLATION,
        "int4range" => OID_INT4RANGE,
        "int8range" => OID_INT8RANGE,
        "numrange" => OID_NUMRANGE,
        "daterange" => OID_DATERANGE,
        "tsrange" => OID_TSRANGE,
        "tstzrange" => rusty_types::oid::OID_TSTZRANGE,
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

/// Well-known `regclass` names that the registry can resolve without a
/// catalog hook. OIDs match PostgreSQL's bootstrap catalog assignments.
const RELATION_NAMES: &[(&str, u32)] = &[
    ("pg_class", 1259),
    ("pg_type", 1247),
    ("pg_proc", 1255),
    ("pg_namespace", 2615),
    ("pg_attribute", 1249),
    ("pg_database", 1262),
    ("pg_authid", 1260),
    ("pg_auth_members", 1261),
    ("pg_constraint", 2606),
    ("pg_index", 2610),
    ("pg_rewrite", 2618),
    ("pg_trigger", 2620),
    ("pg_description", 2609),
    ("pg_language", 2612),
    ("pg_tablespace", 1213),
    ("pg_am", 2601),
    ("pg_depend", 2608),
    ("pg_inherits", 2611),
    ("pg_statistic", 2619),
    ("pg_extension", 3079),
    ("pg_policy", 3256),
    ("pg_partitioned_table", 3350),
    ("pg_collation", 3456),
    ("pg_enum", 3501),
    ("pg_attrdef", 2604),
    ("pg_shdepend", 1214),
    ("pg_shdescription", 2396),
    ("pg_subscription", 6100),
    ("pg_publication", 6104),
    ("pg_foreign_data_wrapper", 2328),
    ("pg_foreign_server", 1417),
    ("pg_user_mapping", 1418),
    ("pg_foreign_table", 3113),
];

/// Well-known `regnamespace` names with their PostgreSQL OIDs.
const NAMESPACE_NAMES: &[(&str, u32)] = &[
    ("pg_catalog", 11),
    ("pg_toast", 99),
    ("public", 2200),
    ("information_schema", 13_293),
];

/// Well-known `regrole` names with their PostgreSQL OIDs.
const ROLE_NAMES: &[(&str, u32)] = &[("postgres", 10), ("pg_database_owner", 6171)];

/// Well-known `regcollation` names with their PostgreSQL OIDs.
const COLLATION_NAMES: &[(&str, u32)] = &[
    ("default", 100),
    ("c", 950),
    ("posix", 951),
    ("ucs_basic", 962),
    ("unicode", 963),
    ("pg_c_utf8", 811),
    ("pg_unicode_fast", 6411),
];

/// Parses a non-zero numeric OID, rejecting the invalid OID.
fn numeric_oid(text: &str) -> Option<u32> {
    let oid = text.trim().parse::<u32>().ok()?;
    (oid != 0).then_some(oid)
}

/// Resolves a name from `table`, or parses it as a numeric OID.
///
/// The registry has no live catalog, so only the well-known PostgreSQL object
/// names in `table` resolve; everything else falls back to numeric parsing.
fn resolve_object_name(name: &str, table: &[(&str, u32)]) -> Option<u32> {
    let normalized = name.trim().to_ascii_lowercase();
    let normalized = normalized.strip_prefix("pg_catalog.").unwrap_or(&normalized);
    if let Some((_, oid)) = table.iter().find(|(candidate, _)| *candidate == normalized) {
        return Some(*oid);
    }
    numeric_oid(name)
}

/// Resolves a relation name through the installed catalog resolver, the
/// built-in catalog table or a numeric OID.
pub(crate) fn resolve_relation_name(name: &str) -> Option<u32> {
    crate::hooks::lookup_relation_oid(name)
        .or_else(|| resolve_object_name(name, RELATION_NAMES))
}

/// Resolves a namespace name from the well-known table or a numeric OID.
pub(crate) fn resolve_namespace_name(name: &str) -> Option<u32> {
    resolve_object_name(name, NAMESPACE_NAMES)
}

/// Resolves a role name from the well-known table or a numeric OID.
pub(crate) fn resolve_role_name(name: &str) -> Option<u32> {
    resolve_object_name(name, ROLE_NAMES)
}

/// Resolves a collation name from the well-known table or a numeric OID.
pub(crate) fn resolve_collation_name(name: &str) -> Option<u32> {
    resolve_object_name(name, COLLATION_NAMES)
}

/// Wraps an optional OID as a `Datum`.
fn reg_datum(oid: Option<u32>) -> Datum {
    oid.map_or(Datum::Null, Datum::Oid)
}

/// `to_regclass(text)`.
fn to_regclass(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    Ok(reg_datum(resolve_relation_name(name)))
}

/// `to_regnamespace(text)`.
fn to_regnamespace(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    Ok(reg_datum(resolve_object_name(name, NAMESPACE_NAMES)))
}

/// `to_regrole(text)`.
fn to_regrole(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    Ok(reg_datum(resolve_object_name(name, ROLE_NAMES)))
}

/// `to_regproc(text)`.
///
/// The registry does not expose PostgreSQL's `pg_proc` OID assignment, so only
/// numeric OIDs resolve.
fn to_regproc(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    Ok(reg_datum(resolve_object_name(name, &[])))
}

/// `to_regprocedure(text)`.
fn to_regprocedure(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    Ok(reg_datum(resolve_object_name(name, &[])))
}

/// `to_regoper(text)`.
fn to_regoper(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    Ok(reg_datum(resolve_object_name(name, &[])))
}

/// `to_regoperator(text)`.
fn to_regoperator(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    Ok(reg_datum(resolve_object_name(name, &[])))
}

/// `to_regcollation(text)`.
fn to_regcollation(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    Ok(reg_datum(resolve_object_name(name, COLLATION_NAMES)))
}

/// `to_regtypemod(text)`.
///
/// Parses a type name with an optional parenthesized type modifier and returns
/// the binary typmod (`-1` when the type has no modifier), or `NULL` when the
/// type name or modifier is invalid.
fn to_regtypemod(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    Ok(match parse_type_typmod(name) {
        Some(typmod) => Datum::Int4(typmod),
        None => Datum::Null,
    })
}

/// Parses a type name and optional typmod into PostgreSQL's `int4` typmod.
fn parse_type_typmod(name: &str) -> Option<i32> {
    let normalized = name.trim().to_ascii_lowercase();
    let normalized = normalized.strip_prefix("pg_catalog.").unwrap_or(&normalized);
    if normalized.is_empty() {
        return None;
    }
    let (base, modifier) = match normalized.find('(') {
        Some(position) => {
            let rest = normalized[position + 1..].trim();
            let inside = rest.strip_suffix(')')?;
            if inside.contains('(') || inside.contains(')') {
                return None;
            }
            (normalized[..position].trim(), Some(inside))
        }
        None => (normalized, None),
    };
    let oid = resolve_type_name(base)?;
    let Some(modifier) = modifier else {
        return Some(-1);
    };
    let parts: Vec<&str> = modifier.split(',').map(str::trim).collect();
    if parts.is_empty() || parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    match oid {
        OID_NUMERIC => {
            if parts.len() > 2 {
                return None;
            }
            let precision: i32 = parts[0].parse().ok()?;
            let scale: i32 = match parts.get(1) {
                Some(value) => value.parse().ok()?,
                None => 0,
            };
            if !(1..=1000).contains(&precision) || !(-1000..=1000).contains(&scale) {
                return None;
            }
            let encoded = (precision << 16) | (scale & 0xffff);
            Some(encoded + 4)
        }
        OID_VARCHAR | OID_BPCHAR => {
            if parts.len() != 1 {
                return None;
            }
            let length: i32 = parts[0].parse().ok()?;
            if !(1..=10_485_760).contains(&length) {
                return None;
            }
            Some(length + 4)
        }
        OID_TIMESTAMP | OID_TIMESTAMPTZ | OID_TIME | OID_TIMETZ | OID_INTERVAL => {
            if parts.len() != 1 {
                return None;
            }
            let precision: i32 = parts[0].parse().ok()?;
            if !(0..=6).contains(&precision) {
                return None;
            }
            Some(precision)
        }
        rusty_types::oid::OID_BIT | rusty_types::oid::OID_VARBIT => {
            if parts.len() != 1 {
                return None;
            }
            let length: i32 = parts[0].parse().ok()?;
            if length < 1 {
                return None;
            }
            Some(length)
        }
        _ => None,
    }
}

/// `pg_basetype(regtype)`/`pg_basetype(oid)`.
///
/// Without a type catalog hook the registry cannot follow domains to their
/// base type, so every valid type OID is returned unchanged. (PostgreSQL also
/// returns a non-domain type unchanged, including arrays.) The `regtype`
/// overload preserves its `regtype` datum; the `oid` overload returns `oid`.
fn pg_basetype(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.first() {
        Some(Datum::RegType(value)) => Ok(Datum::RegType(*value)),
        Some(Datum::Oid(value)) => Ok(Datum::Oid(*value)),
        Some(Datum::Int4(value)) => u32::try_from(*value)
            .map(Datum::Oid)
            .map_err(|_| FuncError::Overflow),
        Some(Datum::Int8(value)) => u32::try_from(*value)
            .map(Datum::Oid)
            .map_err(|_| FuncError::Overflow),
        other => Err(wrong_type("regtype", other)),
    }
}
