//! SQL/JSON path functions and operators.

use rusty_types::datum::Datum;
use rusty_types::json::JsonValue;
use rusty_types::jsonb::Jsonb;
use rusty_types::jsonpath::JsonPath;
use rusty_types::oid::{OID_BOOL, OID_JSONB, OID_TEXT};

use crate::error::FuncError;
use crate::oid_names::OID_JSONB_ARRAY;
use crate::registry::{Registry, scalar};

/// Registers JSON path operators and functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    scalar(
        registry,
        "@?",
        &[OID_JSONB, OID_TEXT],
        OID_BOOL,
        true,
        path_exists_op,
    )?;
    scalar(
        registry,
        "@@",
        &[OID_JSONB, OID_TEXT],
        OID_BOOL,
        true,
        path_match_op,
    )?;
    scalar(
        registry,
        "jsonb_path_exists",
        &[OID_JSONB, OID_TEXT],
        OID_BOOL,
        true,
        path_exists_op,
    )?;
    scalar(
        registry,
        "jsonb_path_match",
        &[OID_JSONB, OID_TEXT],
        OID_BOOL,
        true,
        path_match_op,
    )?;
    scalar(
        registry,
        "jsonb_path_query",
        &[OID_JSONB, OID_TEXT],
        OID_JSONB_ARRAY,
        true,
        path_query,
    )?;
    scalar(
        registry,
        "jsonb_path_query_array",
        &[OID_JSONB, OID_TEXT],
        OID_JSONB,
        true,
        path_query_array,
    )?;
    scalar(
        registry,
        "jsonb_path_query_first",
        &[OID_JSONB, OID_TEXT],
        OID_JSONB,
        true,
        path_query_first,
    )?;
    scalar(
        registry,
        "jsonb_path_query_last",
        &[OID_JSONB, OID_TEXT],
        OID_JSONB,
        true,
        path_query_last,
    )?;
    scalar(
        registry,
        "jsonb_path_query_tz",
        &[OID_JSONB, OID_TEXT],
        OID_JSONB_ARRAY,
        true,
        path_query,
    )?;
    scalar(
        registry,
        "jsonb_path_match_tz",
        &[OID_JSONB, OID_TEXT],
        OID_BOOL,
        true,
        path_match_op,
    )?;
    scalar(
        registry,
        "jsonb_path_exists_tz",
        &[OID_JSONB, OID_TEXT],
        OID_BOOL,
        true,
        path_exists_op,
    )?;
    Ok(())
}

/// Extracts a jsonb argument.
fn jsonb_arg(args: &[Datum], index: usize) -> Result<Jsonb, FuncError> {
    match args.get(index) {
        Some(Datum::Jsonb(text) | Datum::Json(text)) => Jsonb::parse(text).map_err(|_| {
            FuncError::InvalidArgument(format!("invalid input syntax for type json: \"{text}\""))
        }),
        other => Err(FuncError::InvalidArgument(match other {
            Some(value) => format!("expected jsonb, got {}", value.type_name()),
            None => "missing jsonb argument".to_owned(),
        })),
    }
}

/// Extracts a jsonpath argument from text.
fn jsonpath_arg(args: &[Datum], index: usize) -> Result<JsonPath, FuncError> {
    match args.get(index) {
        Some(Datum::Text(text)) => {
            JsonPath::parse(text).map_err(|error| FuncError::InvalidArgument(error.to_string()))
        }
        other => Err(FuncError::InvalidArgument(match other {
            Some(value) => format!("expected jsonpath, got {}", value.type_name()),
            None => "missing jsonpath argument".to_owned(),
        })),
    }
}

/// Evaluates a path against a jsonb value.
fn evaluate(args: &[Datum]) -> Result<Vec<JsonValue>, FuncError> {
    let value = jsonb_arg(args, 0)?;
    let path = jsonpath_arg(args, 1)?;
    path.evaluate(&value)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))
}

/// `jsonb @? jsonpath` and `jsonb_path_exists`: whether the path yields any
/// item.
fn path_exists_op(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(!evaluate(args)?.is_empty()))
}

/// `jsonb @@ jsonpath` and `jsonb_path_match`: the first result as a boolean.
///
/// Returns `NULL` when the path yields no item or a non-boolean first item.
fn path_match_op(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(match evaluate(args)?.first() {
        Some(JsonValue::Bool(value)) => Datum::Bool(*value),
        _ => Datum::Null,
    })
}

/// `jsonb_path_query`: the whole result set as a `jsonb[]`.
fn path_query(args: &[Datum]) -> Result<Datum, FuncError> {
    let results = evaluate(args)?;
    Ok(Datum::Array(
        results
            .into_iter()
            .map(|value| Datum::Jsonb(value.to_string()))
            .collect(),
    ))
}

/// `jsonb_path_query_array`: the result set as one `jsonb` array.
fn path_query_array(args: &[Datum]) -> Result<Datum, FuncError> {
    let results = evaluate(args)?;
    Ok(Datum::Jsonb(JsonValue::Array(results).to_string()))
}

/// `jsonb_path_query_first`: the first result, or `NULL`.
fn path_query_first(args: &[Datum]) -> Result<Datum, FuncError> {
    let results = evaluate(args)?;
    Ok(match results.first() {
        Some(value) => Datum::Jsonb(value.to_string()),
        None => Datum::Null,
    })
}

/// `jsonb_path_query_last`: the last result, or `NULL`.
fn path_query_last(args: &[Datum]) -> Result<Datum, FuncError> {
    let results = evaluate(args)?;
    Ok(match results.last() {
        Some(value) => Datum::Jsonb(value.to_string()),
        None => Datum::Null,
    })
}
