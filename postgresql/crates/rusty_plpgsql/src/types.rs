//! Type-name resolution and value coercion helpers shared by the engine.

use rusty_funcs::{Registry, cast};
use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BOOL, OID_BYTEA, OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8,
    OID_INTERVAL, OID_JSON, OID_JSONB, OID_NUMERIC, OID_TEXT, OID_TIME, OID_TIMESTAMP,
    OID_TIMESTAMPTZ,
};

use crate::error::{PlpgsqlError, Result, sqlstate};
use crate::{OID_ANYARRAY, OID_ANYELEMENT};

/// Resolves a SQL type name to its type OID.
///
/// Unrecognized names resolve to `text`, which keeps declarations such as
/// `%TYPE` stubs and user-defined type names usable without a catalog.
pub(crate) fn type_oid_for_name(name: &str) -> u32 {
    let normalized = normalize_type_name(name);
    match normalized.as_str() {
        "bool" | "boolean" => OID_BOOL,
        "int2" | "smallint" => OID_INT2,
        "int4" | "int" | "integer" => OID_INT4,
        "int8" | "bigint" => OID_INT8,
        "float4" | "real" => OID_FLOAT4,
        "float8" | "double precision" | "double" => OID_FLOAT8,
        "numeric" | "decimal" => OID_NUMERIC,
        "text" | "varchar" | "character varying" | "char" | "character" | "bpchar" | "name"
        | "refcursor" | "unknown" => OID_TEXT,
        "bytea" => OID_BYTEA,
        "date" => OID_DATE,
        "time" | "time without time zone" => OID_TIME,
        "timestamp" | "timestamp without time zone" => OID_TIMESTAMP,
        "timestamptz" | "timestamp with time zone" => OID_TIMESTAMPTZ,
        "interval" => OID_INTERVAL,
        "json" => OID_JSON,
        "jsonb" => OID_JSONB,
        "anyelement" => OID_ANYELEMENT,
        "anyarray" => OID_ANYARRAY,
        _ => OID_TEXT,
    }
}

/// Returns `true` for the polymorphic pseudo types.
pub(crate) fn is_polymorphic(oid: u32) -> bool {
    oid == OID_ANYELEMENT || oid == OID_ANYARRAY
}

/// Binds a polymorphic parameter type to the actual argument it receives.
///
/// `anyelement` takes the argument's own type, `anyarray` the element type of
/// an array argument. Non-polymorphic declarations are returned unchanged.
pub(crate) fn resolve_polymorphic(declared: u32, value: &Datum) -> u32 {
    if declared == OID_ANYELEMENT {
        return value.type_oid();
    }
    if declared == OID_ANYARRAY {
        return match value {
            Datum::Array(items) => items.first().map(Datum::type_oid).unwrap_or(0),
            other => other.type_oid(),
        };
    }
    declared
}

/// Lower-cases a type name, drops array brackets and type modifiers, and
/// collapses whitespace.
fn normalize_type_name(name: &str) -> String {
    let mut base = name.trim().to_ascii_lowercase();
    while let Some(index) = base.find('[') {
        base.truncate(index);
    }
    if let Some(index) = base.find('(') {
        base.truncate(index);
    }
    base.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Returns `true` when the type name denotes an array.
pub(crate) fn is_array_type(name: &str) -> bool {
    name.contains('[')
}

/// Coerces a value to `target`, leaving nulls and unknown types untouched.
pub(crate) fn coerce(value: &Datum, target: u32) -> Result<Datum> {
    if target == rusty_types::oid::OID_INVALID || value.is_null() || value.type_oid() == target {
        return Ok(value.clone());
    }
    cast(value, target).map_err(|error| {
        PlpgsqlError::new(error.sqlstate(), format!("cannot convert value: {error}"))
    })
}

/// Interprets a datum as a SQL boolean, where `NULL` becomes `None`.
pub(crate) fn as_bool(value: &Datum) -> Result<Option<bool>> {
    match value {
        Datum::Bool(flag) => Ok(Some(*flag)),
        Datum::Null => Ok(None),
        other => Err(PlpgsqlError::new(
            sqlstate::DATATYPE_MISMATCH,
            format!(
                "condition must be of type boolean, not type {}",
                other.type_name()
            ),
        )),
    }
}

/// Interprets a datum as a SQL boolean where `NULL` counts as false.
pub(crate) fn as_bool_or_false(value: &Datum) -> Result<bool> {
    Ok(as_bool(value)?.unwrap_or(false))
}

/// Converts a datum to an `i64`, accepting the integer types and integral
/// numerics.
pub(crate) fn as_i64(value: &Datum) -> Result<i64> {
    match value {
        Datum::Int2(number) => Ok(i64::from(*number)),
        Datum::Int4(number) => Ok(i64::from(*number)),
        Datum::Int8(number) => Ok(*number),
        Datum::Numeric(number) if number.scale() == 0 => i64::try_from(number.coefficient())
            .map_err(|_| {
                PlpgsqlError::new(
                    sqlstate::DATATYPE_MISMATCH,
                    "numeric loop bound is out of range for bigint",
                )
            }),
        Datum::Text(text) => text.parse::<i64>().map_err(|_| {
            PlpgsqlError::new(
                sqlstate::DATATYPE_MISMATCH,
                format!("invalid input syntax for type bigint: \"{text}\""),
            )
        }),
        other => Err(PlpgsqlError::new(
            sqlstate::DATATYPE_MISMATCH,
            format!(
                "loop bound must be an integer, not type {}",
                other.type_name()
            ),
        )),
    }
}

/// Renders a datum as text, treating `NULL` as an empty string.
pub(crate) fn as_text_or_empty(value: &Datum) -> String {
    match value {
        Datum::Null => String::new(),
        other => other.to_string(),
    }
}

/// Compares two values through the function registry, SQL-null aware.
pub(crate) fn compare(
    registry: &Registry,
    left: &Datum,
    right: &Datum,
) -> Result<Option<std::cmp::Ordering>> {
    use std::cmp::Ordering;

    if left.is_null() || right.is_null() {
        return Ok(None);
    }
    let less = registry
        .call("lt", &[left.clone(), right.clone()])
        .map_err(func_error)?;
    if matches!(less, Datum::Bool(true)) {
        return Ok(Some(Ordering::Less));
    }
    let greater = registry
        .call("gt", &[left.clone(), right.clone()])
        .map_err(func_error)?;
    if matches!(greater, Datum::Bool(true)) {
        return Ok(Some(Ordering::Greater));
    }
    Ok(Some(Ordering::Equal))
}

/// Converts a function-registry failure into a PL/pgSQL error.
pub(crate) fn func_error(error: rusty_funcs::FuncError) -> PlpgsqlError {
    PlpgsqlError::new(error.sqlstate(), error.to_string())
}
