//! JSON and JSONB functions and operators, backed by `rusty_types` JSON values.
//!
//! `Datum::Jsonb` stores canonical JSON text, so every function parses it into
//! a [`Jsonb`] and renders the result back to text. Set-returning functions
//! (`jsonb_object_keys`, `jsonb_each`, `jsonb_array_elements`) return their
//! whole result set as one array, because the registry has no row-returning
//! protocol.

use rusty_types::datum::Datum;
use rusty_types::json::{JsonError, JsonValue};
use rusty_types::jsonb::{Jsonb, parse_path, to_jsonb as datum_to_jsonb};
use rusty_types::oid::{OID_BOOL, OID_INT4, OID_JSON, OID_JSONB, OID_TEXT};

use crate::aggregate::AggregateKind;
use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, Volatility};
use crate::oid_names::{OID_JSONB_ARRAY, OID_TEXT_ARRAY};
use crate::registry::{OID_ANY, Registry, scalar};

/// Registers JSONB operators, functions and the `jsonb_agg` aggregate.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    scalar(
        registry,
        "->",
        &[OID_JSONB, OID_TEXT],
        OID_JSONB,
        true,
        arrow_text,
    )?;
    scalar(
        registry,
        "->",
        &[OID_JSONB, OID_INT4],
        OID_JSONB,
        true,
        arrow_index,
    )?;
    scalar(
        registry,
        "->>",
        &[OID_JSONB, OID_TEXT],
        OID_TEXT,
        true,
        arrow_text_text,
    )?;
    scalar(
        registry,
        "->>",
        &[OID_JSONB, OID_INT4],
        OID_TEXT,
        true,
        arrow_index_text,
    )?;
    scalar(
        registry,
        "#>",
        &[OID_JSONB, OID_TEXT_ARRAY],
        OID_JSONB,
        true,
        path_jsonb,
    )?;
    scalar(
        registry,
        "#>>",
        &[OID_JSONB, OID_TEXT_ARRAY],
        OID_TEXT,
        true,
        path_text,
    )?;
    scalar(
        registry,
        "?",
        &[OID_JSONB, OID_TEXT],
        OID_BOOL,
        true,
        exists,
    )?;
    scalar(
        registry,
        "?|",
        &[OID_JSONB, OID_TEXT_ARRAY],
        OID_BOOL,
        true,
        exists_any,
    )?;
    scalar(
        registry,
        "?&",
        &[OID_JSONB, OID_TEXT_ARRAY],
        OID_BOOL,
        true,
        exists_all,
    )?;
    scalar(
        registry,
        "@>",
        &[OID_JSONB, OID_JSONB],
        OID_BOOL,
        true,
        contains,
    )?;
    scalar(
        registry,
        "<@",
        &[OID_JSONB, OID_JSONB],
        OID_BOOL,
        true,
        contained_by,
    )?;
    scalar(
        registry,
        "||",
        &[OID_JSONB, OID_JSONB],
        OID_JSONB,
        true,
        concat,
    )?;
    scalar(
        registry,
        "-",
        &[OID_JSONB, OID_TEXT],
        OID_JSONB,
        true,
        delete_key,
    )?;
    scalar(
        registry,
        "-",
        &[OID_JSONB, OID_INT4],
        OID_JSONB,
        true,
        delete_index,
    )?;
    scalar(
        registry,
        "-",
        &[OID_JSONB, OID_TEXT_ARRAY],
        OID_JSONB,
        true,
        delete_path,
    )?;
    scalar(
        registry,
        "#-",
        &[OID_JSONB, OID_TEXT_ARRAY],
        OID_JSONB,
        true,
        delete_path,
    )?;

    scalar(
        registry,
        "jsonb_typeof",
        &[OID_JSONB],
        OID_TEXT,
        true,
        typeof_jsonb,
    )?;
    scalar(
        registry,
        "jsonb_array_length",
        &[OID_JSONB],
        OID_INT4,
        true,
        array_length,
    )?;
    scalar(
        registry,
        "jsonb_object_keys",
        &[OID_JSONB],
        OID_TEXT_ARRAY,
        true,
        object_keys,
    )?;
    scalar(
        registry,
        "jsonb_each",
        &[OID_JSONB],
        OID_JSONB_ARRAY,
        true,
        each,
    )?;
    scalar(
        registry,
        "jsonb_array_elements",
        &[OID_JSONB],
        OID_JSONB_ARRAY,
        true,
        array_elements,
    )?;
    scalar(
        registry,
        "jsonb_strip_nulls",
        &[OID_JSONB],
        OID_JSONB,
        true,
        strip_nulls,
    )?;
    scalar(
        registry,
        "jsonb_pretty",
        &[OID_JSONB],
        OID_TEXT,
        true,
        pretty,
    )?;
    scalar(registry, "to_jsonb", &[OID_ANY], OID_JSONB, false, to_jsonb)?;
    scalar(
        registry,
        "json_build_object",
        &[OID_ANY],
        OID_JSON,
        false,
        json_build_object,
    )?;
    scalar(
        registry,
        "jsonb_build_object",
        &[OID_ANY],
        OID_JSONB,
        false,
        jsonb_build_object,
    )?;
    registry.register_builtin(
        "jsonb_agg",
        &[OID_ANY],
        OID_JSONB,
        FunctionKind::Aggregate,
        Volatility::Immutable,
        false,
        Implementation::Aggregate(AggregateKind::JsonbAgg),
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

/// Extracts a `jsonb` argument, accepting `json` text too.
fn jsonb_arg(args: &[Datum], index: usize) -> Result<Jsonb, FuncError> {
    match args.get(index) {
        Some(Datum::Jsonb(text) | Datum::Json(text)) => parse_jsonb(text),
        other => Err(wrong_type("jsonb", other)),
    }
}

/// Extracts a text array argument, accepting a PostgreSQL array literal.
fn text_array_arg(args: &[Datum], index: usize) -> Result<Vec<String>, FuncError> {
    match args.get(index) {
        Some(Datum::Array(items)) => items
            .iter()
            .map(|item| match item {
                Datum::Text(text) => Ok(text.clone()),
                other => Err(wrong_type("text", Some(other))),
            })
            .collect(),
        Some(Datum::Text(path)) => parse_path(path).map_err(|_| {
            FuncError::InvalidArgument(format!("malformed array literal: \"{path}\""))
        }),
        other => Err(wrong_type("text[]", other)),
    }
}

/// Refs of a path for the `rusty_types` JSONB helpers.
fn path_refs(path: &[String]) -> Vec<&str> {
    path.iter().map(String::as_str).collect()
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

/// Builds PostgreSQL's invalid-JSON-input error.
fn invalid_json(text: &str) -> FuncError {
    FuncError::InvalidArgument(format!("invalid input syntax for type json: \"{text}\""))
}

/// Parses JSONB text, mapping parse failures to PostgreSQL-style errors.
fn parse_jsonb(text: &str) -> Result<Jsonb, FuncError> {
    Jsonb::parse(text).map_err(|error| match error {
        JsonError::Unsupported => {
            FuncError::Unsupported("jsonb number is outside the supported range".into())
        }
        _ => invalid_json(text),
    })
}

/// Renders a JSONB value as a datum.
fn jsonb_datum(value: Jsonb) -> Datum {
    Datum::Jsonb(value.to_string())
}

/// Renders an optional JSONB value, where `None` is SQL `NULL`.
fn optional_jsonb(value: Option<Jsonb>) -> Datum {
    value.map_or(Datum::Null, jsonb_datum)
}

/// The JSON type name PostgreSQL reports for a value, using `scalar` for
/// anything that is neither an object nor an array.
fn json_kind(value: &Jsonb) -> &'static str {
    match value.type_of() {
        "object" => "object",
        "array" => "array",
        _ => "scalar",
    }
}

/// `jsonb -> text`.
fn arrow_text(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    Ok(optional_jsonb(value.get(text_arg(args, 1)?)))
}

/// `jsonb -> integer`.
fn arrow_index(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    Ok(optional_jsonb(
        value.get_index(i64::from(int_arg(args, 1)?)),
    ))
}

/// `jsonb ->> text`.
fn arrow_text_text(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    Ok(value
        .get_text(text_arg(args, 1)?)
        .map_or(Datum::Null, Datum::Text))
}

/// `jsonb ->> integer`.
fn arrow_index_text(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    Ok(value
        .get_index_text(i64::from(int_arg(args, 1)?))
        .map_or(Datum::Null, Datum::Text))
}

/// `jsonb #> text[]`.
fn path_jsonb(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    let path = text_array_arg(args, 1)?;
    Ok(optional_jsonb(value.get_path(&path_refs(&path))))
}

/// `jsonb #>> text[]`.
fn path_text(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    let path = text_array_arg(args, 1)?;
    Ok(value
        .get_path_text(&path_refs(&path))
        .map_or(Datum::Null, Datum::Text))
}

/// `jsonb ? text`.
fn exists(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    Ok(Datum::Bool(value.exists(text_arg(args, 1)?)))
}

/// `jsonb ?| text[]`.
fn exists_any(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    let keys = text_array_arg(args, 1)?;
    Ok(Datum::Bool(value.exists_any(&path_refs(&keys))))
}

/// `jsonb ?& text[]`.
fn exists_all(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    let keys = text_array_arg(args, 1)?;
    Ok(Datum::Bool(value.exists_all(&path_refs(&keys))))
}

/// `jsonb @> jsonb`.
fn contains(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = jsonb_arg(args, 0)?;
    let right = jsonb_arg(args, 1)?;
    Ok(Datum::Bool(left.contains(&right)))
}

/// `jsonb <@ jsonb`.
fn contained_by(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = jsonb_arg(args, 0)?;
    let right = jsonb_arg(args, 1)?;
    Ok(Datum::Bool(left.contained_by(&right)))
}

/// `jsonb || jsonb`.
fn concat(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = jsonb_arg(args, 0)?;
    let right = jsonb_arg(args, 1)?;
    Ok(jsonb_datum(left.concat(&right)))
}

/// `jsonb - text`.
fn delete_key(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    Ok(jsonb_datum(value.delete_key(text_arg(args, 1)?)))
}

/// `jsonb - integer`.
fn delete_index(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    Ok(jsonb_datum(
        value.delete_index(i64::from(int_arg(args, 1)?)),
    ))
}

/// `jsonb - text[]` and `jsonb #- text[]`.
fn delete_path(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    let path = text_array_arg(args, 1)?;
    Ok(jsonb_datum(value.delete_path(&path_refs(&path))))
}

/// `jsonb_typeof(jsonb)`.
fn typeof_jsonb(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    Ok(Datum::Text(value.type_of().to_owned()))
}

/// `jsonb_array_length(jsonb)`.
fn array_length(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    let length = value.array_length().ok_or_else(|| {
        FuncError::InvalidArgument("cannot get array length of a non-array".into())
    })?;
    i32::try_from(length)
        .map(Datum::Int4)
        .map_err(|_| FuncError::Overflow)
}

/// `jsonb_object_keys(jsonb)`, flattened into a `text[]`.
fn object_keys(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    if value.type_of() != "object" {
        return Err(FuncError::InvalidArgument(format!(
            "cannot call jsonb_object_keys on a {}",
            json_kind(&value)
        )));
    }
    Ok(Datum::Array(
        value
            .object_keys()
            .into_iter()
            .map(|key| Datum::Text(key.to_owned()))
            .collect(),
    ))
}

/// `jsonb_each(jsonb)`, flattened into a `jsonb[]` of `[key, value]` pairs.
fn each(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    if value.type_of() != "object" {
        return Err(FuncError::InvalidArgument(format!(
            "cannot deconstruct a {}",
            json_kind(&value)
        )));
    }
    let mut rows = Vec::new();
    for (key, item) in value.each() {
        let pair = JsonValue::Array(vec![JsonValue::String(key.to_owned()), item.clone()]);
        let pair = Jsonb::from_value(pair).map_err(|_| invalid_json(key))?;
        rows.push(Datum::Jsonb(pair.to_string()));
    }
    Ok(Datum::Array(rows))
}

/// `jsonb_array_elements(jsonb)`, flattened into a `jsonb[]`.
fn array_elements(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    if value.type_of() != "array" {
        return Err(FuncError::InvalidArgument(format!(
            "cannot extract elements from a {}",
            json_kind(&value)
        )));
    }
    Ok(Datum::Array(
        value
            .array_elements()
            .into_iter()
            .map(|element| Datum::Jsonb(element.to_string()))
            .collect(),
    ))
}

/// `jsonb_strip_nulls(jsonb)`.
fn strip_nulls(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    Ok(jsonb_datum(value.strip_nulls()))
}

/// `jsonb_pretty(jsonb)`.
fn pretty(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    let mut out = String::new();
    render_pretty(value.as_value(), 0, &mut out);
    Ok(Datum::Text(out))
}

/// Writes `value` with four-space indentation, like PostgreSQL's
/// `jsonb_pretty`.
fn render_pretty(value: &JsonValue, indent: usize, out: &mut String) {
    match value {
        JsonValue::Array(items) if !items.is_empty() => {
            out.push_str("[\n");
            for (index, item) in items.iter().enumerate() {
                push_indent(indent + 1, out);
                render_pretty(item, indent + 1, out);
                if index + 1 < items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            push_indent(indent, out);
            out.push(']');
        }
        JsonValue::Object(entries) if !entries.is_empty() => {
            out.push_str("{\n");
            for (index, (key, item)) in entries.iter().enumerate() {
                push_indent(indent + 1, out);
                out.push_str(&JsonValue::String(key.clone()).to_string());
                out.push_str(": ");
                render_pretty(item, indent + 1, out);
                if index + 1 < entries.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            push_indent(indent, out);
            out.push('}');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// Writes one level of indentation.
fn push_indent(level: usize, out: &mut String) {
    for _ in 0..level {
        out.push_str("    ");
    }
}

/// `to_jsonb(any)`.
fn to_jsonb(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = args.first().unwrap_or(&Datum::Null);
    let jsonb = datum_to_jsonb(value).map_err(|error| match error {
        JsonError::Unsupported => {
            FuncError::Unsupported("jsonb number is outside the supported range".into())
        }
        _ => invalid_json(&value.to_string()),
    })?;
    Ok(jsonb_datum(jsonb))
}

/// `json_build_object(any, ...)`.
fn json_build_object(args: &[Datum]) -> Result<Datum, FuncError> {
    build_object(args, false)
}

/// `jsonb_build_object(any, ...)`.
fn jsonb_build_object(args: &[Datum]) -> Result<Datum, FuncError> {
    build_object(args, true)
}

/// Builds an object from alternating key and value arguments.
fn build_object(args: &[Datum], binary: bool) -> Result<Datum, FuncError> {
    if args.len() % 2 != 0 {
        return Err(FuncError::InvalidArgument(
            "argument list must have even number of elements".into(),
        ));
    }
    let mut entries = Vec::with_capacity(args.len() / 2);
    for (index, pair) in args.chunks(2).enumerate() {
        let key = match &pair[0] {
            Datum::Null => {
                return Err(FuncError::InvalidArgument(format!(
                    "argument {}: key must not be null",
                    index * 2 + 1
                )));
            }
            Datum::Text(text) => text.clone(),
            other => {
                let key = datum_to_jsonb(other).map_err(|_| invalid_json(&other.to_string()))?;
                match key.as_value() {
                    JsonValue::String(text) => text.clone(),
                    value => value.to_string(),
                }
            }
        };
        let value = datum_to_jsonb(&pair[1]).map_err(|_| invalid_json(&pair[1].to_string()))?;
        entries.push((key, value.into_value()));
    }
    let object = JsonValue::Object(entries);
    if binary {
        let canonical = Jsonb::from_value(object)
            .map_err(|_| FuncError::InvalidArgument("invalid jsonb".into()))?;
        Ok(Datum::Jsonb(canonical.to_string()))
    } else {
        Ok(Datum::Json(object.to_string()))
    }
}
