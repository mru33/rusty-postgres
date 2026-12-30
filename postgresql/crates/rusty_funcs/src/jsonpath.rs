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
    for name in ["@@", "@@@"] {
        scalar(
            registry,
            name,
            &[OID_JSONB, OID_TEXT],
            OID_BOOL,
            true,
            path_match_op,
        )?;
    }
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
    scalar(
        registry,
        "jsonb_path_exists_opr",
        &[OID_JSONB, OID_TEXT],
        OID_BOOL,
        true,
        path_exists_op,
    )?;
    scalar(
        registry,
        "jsonb_path_match_opr",
        &[OID_JSONB, OID_TEXT],
        OID_BOOL,
        true,
        path_match_op,
    )?;
    scalar(
        registry,
        "jsonb_path_query_array_tz",
        &[OID_JSONB, OID_TEXT],
        OID_JSONB,
        true,
        path_query_array,
    )?;
    scalar(
        registry,
        "jsonb_path_query_first_tz",
        &[OID_JSONB, OID_TEXT],
        OID_JSONB,
        true,
        path_query_first,
    )?;

    // PostgreSQL's `_tz` variants take `(jsonb, jsonpath, jsonb, bool)`:
    // target, path, variables and a silent flag. Variables are not modelled by
    // the JSONPath evaluator, so only an absent/empty variables object is
    // accepted; the silent flag suppresses evaluation errors.
    let tz_args = &[OID_JSONB, OID_TEXT, OID_JSONB, OID_BOOL];
    scalar(
        registry,
        "jsonb_path_exists_tz",
        tz_args,
        OID_BOOL,
        true,
        path_exists_tz,
    )?;
    scalar(
        registry,
        "jsonb_path_match_tz",
        tz_args,
        OID_BOOL,
        true,
        path_match_tz,
    )?;
    scalar(
        registry,
        "jsonb_path_query_tz",
        tz_args,
        OID_JSONB_ARRAY,
        true,
        path_query_tz,
    )?;
    scalar(
        registry,
        "jsonb_path_query_array_tz",
        tz_args,
        OID_JSONB,
        true,
        path_query_array_tz,
    )?;
    scalar(
        registry,
        "jsonb_path_query_first_tz",
        tz_args,
        OID_JSONB,
        true,
        path_query_first_tz,
    )?;
    Ok(())
}

/// Extracts a jsonb argument.
fn jsonb_arg(args: &[Datum], index: usize) -> Result<Jsonb, FuncError> {
    match args.get(index) {
        Some(Datum::Jsonb(text) | Datum::Json(text)) => Jsonb::parse(text).map_err(|_| {
            FuncError::InvalidTextRepresentation(format!(
                "invalid input syntax for type json: \"{text}\""
            ))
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
        Some(Datum::Text(text)) => JsonPath::parse(text).map_err(|_| {
            FuncError::InvalidTextRepresentation(format!(
                "invalid input syntax for type jsonpath: \"{text}\""
            ))
        }),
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

/// Extracts the trailing `silent` flag of a `_tz` function.
fn silent_arg(args: &[Datum]) -> Result<bool, FuncError> {
    match args.get(3) {
        Some(Datum::Bool(value)) => Ok(*value),
        other => Err(FuncError::InvalidArgument(match other {
            Some(value) => format!("expected boolean, got {}", value.type_name()),
            None => "missing boolean argument".to_owned(),
        })),
    }
}

/// Checks the trailing `vars` argument of a `_tz` function.
///
/// The evaluator has no variable bindings yet, so an empty variables object is
/// accepted and any defined variable is rejected rather than silently ignored.
fn validate_vars(args: &[Datum]) -> Result<(), FuncError> {
    let value = jsonb_arg(args, 2)?;
    if value.as_value() == &JsonValue::Object(Vec::new()) {
        Ok(())
    } else {
        Err(FuncError::Unsupported(
            "jsonpath variables are not supported".to_owned(),
        ))
    }
}

/// Evaluates a four-argument `_tz` JSONPath call, honoring the silent flag.
fn evaluate_tz(args: &[Datum]) -> Result<Option<Vec<JsonValue>>, FuncError> {
    validate_vars(args)?;
    let silent = silent_arg(args)?;
    match evaluate(args) {
        Ok(results) => Ok(Some(results)),
        Err(_) if silent => Ok(None),
        Err(error) => Err(error),
    }
}

/// `jsonb_path_exists_tz(jsonb, jsonpath, vars, silent)`.
fn path_exists_tz(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(match evaluate_tz(args)? {
        Some(results) => Datum::Bool(!results.is_empty()),
        None => Datum::Bool(false),
    })
}

/// `jsonb_path_match_tz(jsonb, jsonpath, vars, silent)`.
fn path_match_tz(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(match evaluate_tz(args)? {
        Some(results) => match results.first() {
            Some(JsonValue::Bool(value)) => Datum::Bool(*value),
            _ => Datum::Null,
        },
        None => Datum::Null,
    })
}

/// `jsonb_path_query_tz(jsonb, jsonpath, vars, silent)`.
fn path_query_tz(args: &[Datum]) -> Result<Datum, FuncError> {
    let results = evaluate_tz(args)?.unwrap_or_default();
    Ok(Datum::Array(
        results
            .into_iter()
            .map(|value| Datum::Jsonb(value.to_string()))
            .collect(),
    ))
}

/// `jsonb_path_query_array_tz(jsonb, jsonpath, vars, silent)`.
fn path_query_array_tz(args: &[Datum]) -> Result<Datum, FuncError> {
    let results = evaluate_tz(args)?.unwrap_or_default();
    Ok(Datum::Jsonb(JsonValue::Array(results).to_string()))
}

/// `jsonb_path_query_first_tz(jsonb, jsonpath, vars, silent)`.
fn path_query_first_tz(args: &[Datum]) -> Result<Datum, FuncError> {
    let Some(results) = evaluate_tz(args)? else {
        return Ok(Datum::Null);
    };
    Ok(match results.first() {
        Some(value) => Datum::Jsonb(value.to_string()),
        None => Datum::Null,
    })
}
