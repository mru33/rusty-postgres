//! JSON and JSONB functions and operators, backed by `rusty_types` JSON values.
//!
//! `Datum::Jsonb` stores canonical JSON text, so every function parses it into
//! a [`Jsonb`] and renders the result back to text. Set-returning functions
//! (`jsonb_object_keys`, `jsonb_each`, `jsonb_array_elements`) return their
//! whole result set as one array, because the registry has no row-returning
//! protocol.

use std::cmp::Ordering;

use rusty_types::datum::Datum;
use rusty_types::json::{JsonError, JsonItemType, JsonValue, is_valid_json};
use rusty_types::jsonb::{Jsonb, parse_path, to_jsonb as datum_to_jsonb};
use rusty_types::oid::{OID_BOOL, OID_INT4, OID_JSON, OID_JSON_ARRAY, OID_JSONB, OID_TEXT};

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
    scalar(
        registry,
        "json_object_field",
        &[OID_JSON, OID_TEXT],
        OID_JSON,
        true,
        json_object_field,
    )?;
    scalar(
        registry,
        "json_object_field_text",
        &[OID_JSON, OID_TEXT],
        OID_TEXT,
        true,
        json_object_field_text,
    )?;
    scalar(
        registry,
        "json_array_element",
        &[OID_JSON, OID_INT4],
        OID_JSON,
        true,
        json_array_element,
    )?;
    scalar(
        registry,
        "json_array_element_text",
        &[OID_JSON, OID_INT4],
        OID_TEXT,
        true,
        json_array_element_text,
    )?;
    scalar(
        registry,
        "jsonb_object_field",
        &[OID_JSONB, OID_TEXT],
        OID_JSONB,
        true,
        arrow_text,
    )?;
    scalar(
        registry,
        "jsonb_object_field_text",
        &[OID_JSONB, OID_TEXT],
        OID_TEXT,
        true,
        arrow_text_text,
    )?;
    scalar(
        registry,
        "jsonb_array_element",
        &[OID_JSONB, OID_INT4],
        OID_JSONB,
        true,
        arrow_index,
    )?;
    scalar(
        registry,
        "jsonb_array_element_text",
        &[OID_JSONB, OID_INT4],
        OID_TEXT,
        true,
        arrow_index_text,
    )?;
    scalar(
        registry,
        "jsonb_contains",
        &[OID_JSONB, OID_JSONB],
        OID_BOOL,
        true,
        contains,
    )?;
    scalar(
        registry,
        "jsonb_contained",
        &[OID_JSONB, OID_JSONB],
        OID_BOOL,
        true,
        contained_by,
    )?;
    scalar(
        registry,
        "jsonb_exists",
        &[OID_JSONB, OID_TEXT],
        OID_BOOL,
        true,
        exists,
    )?;
    scalar(
        registry,
        "jsonb_exists_any",
        &[OID_JSONB, OID_TEXT_ARRAY],
        OID_BOOL,
        true,
        exists_any,
    )?;
    scalar(
        registry,
        "jsonb_exists_all",
        &[OID_JSONB, OID_TEXT_ARRAY],
        OID_BOOL,
        true,
        exists_all,
    )?;
    scalar(
        registry,
        "jsonb_eq",
        &[OID_JSONB, OID_JSONB],
        OID_BOOL,
        true,
        jsonb_eq,
    )?;
    scalar(
        registry,
        "jsonb_ne",
        &[OID_JSONB, OID_JSONB],
        OID_BOOL,
        true,
        jsonb_ne,
    )?;
    scalar(
        registry,
        "jsonb_lt",
        &[OID_JSONB, OID_JSONB],
        OID_BOOL,
        true,
        jsonb_lt,
    )?;
    scalar(
        registry,
        "jsonb_le",
        &[OID_JSONB, OID_JSONB],
        OID_BOOL,
        true,
        jsonb_le,
    )?;
    scalar(
        registry,
        "jsonb_gt",
        &[OID_JSONB, OID_JSONB],
        OID_BOOL,
        true,
        jsonb_gt,
    )?;
    scalar(
        registry,
        "jsonb_ge",
        &[OID_JSONB, OID_JSONB],
        OID_BOOL,
        true,
        jsonb_ge,
    )?;
    scalar(
        registry,
        "jsonb_cmp",
        &[OID_JSONB, OID_JSONB],
        OID_INT4,
        true,
        jsonb_cmp,
    )?;
    scalar(
        registry,
        "jsonb_hash",
        &[OID_JSONB],
        OID_INT4,
        true,
        jsonb_hash,
    )?;
    scalar(
        registry,
        "jsonb_delete",
        &[OID_JSONB, OID_TEXT],
        OID_JSONB,
        true,
        delete_key,
    )?;
    scalar(
        registry,
        "jsonb_delete",
        &[OID_JSONB, OID_INT4],
        OID_JSONB,
        true,
        delete_index,
    )?;
    scalar(
        registry,
        "jsonb_delete",
        &[OID_JSONB, OID_TEXT_ARRAY],
        OID_JSONB,
        true,
        delete_keys,
    )?;
    scalar(
        registry,
        "json_each",
        &[OID_JSON],
        OID_JSON_ARRAY,
        true,
        json_each,
    )?;
    scalar(
        registry,
        "json_each_text",
        &[OID_JSON],
        OID_JSON_ARRAY,
        true,
        json_each_text,
    )?;
    scalar(
        registry,
        "jsonb_each_text",
        &[OID_JSONB],
        OID_JSONB_ARRAY,
        true,
        jsonb_each_text,
    )?;
    scalar(
        registry,
        "json_array_elements",
        &[OID_JSON],
        OID_JSON_ARRAY,
        true,
        json_array_elements,
    )?;
    scalar(
        registry,
        "json_array_elements_text",
        &[OID_JSON],
        OID_TEXT_ARRAY,
        true,
        json_array_elements_text,
    )?;
    scalar(
        registry,
        "jsonb_array_elements_text",
        &[OID_JSONB],
        OID_TEXT_ARRAY,
        true,
        jsonb_array_elements_text,
    )?;
    scalar(
        registry,
        "array_to_json",
        &[OID_ANY],
        OID_JSON,
        true,
        array_to_json,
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

    scalar(
        registry,
        "json_build_array",
        &[OID_ANY],
        OID_JSON,
        false,
        json_build_array,
    )?;
    scalar(
        registry,
        "jsonb_build_array",
        &[OID_ANY],
        OID_JSONB,
        false,
        jsonb_build_array,
    )?;
    scalar(
        registry,
        "json_object",
        &[OID_TEXT_ARRAY],
        OID_JSON,
        true,
        json_object,
    )?;
    scalar(
        registry,
        "json_object",
        &[OID_TEXT_ARRAY, OID_TEXT_ARRAY],
        OID_JSON,
        true,
        json_object_two_arrays,
    )?;
    scalar(
        registry,
        "jsonb_object",
        &[OID_TEXT_ARRAY],
        OID_JSONB,
        true,
        jsonb_object,
    )?;
    scalar(
        registry,
        "jsonb_object",
        &[OID_TEXT_ARRAY, OID_TEXT_ARRAY],
        OID_JSONB,
        true,
        jsonb_object_two_arrays,
    )?;
    scalar(
        registry,
        "row_to_json",
        &[OID_ANY],
        OID_JSON,
        true,
        row_to_json,
    )?;
    scalar(registry, "to_json", &[OID_ANY], OID_JSON, false, to_json)?;
    scalar(
        registry,
        "pg_is_json",
        &[OID_ANY, OID_TEXT, OID_BOOL],
        OID_BOOL,
        true,
        is_json_predicate,
    )?;
    scalar(
        registry,
        "json_typeof",
        &[OID_JSON],
        OID_TEXT,
        true,
        json_typeof,
    )?;
    scalar(
        registry,
        "json_array_length",
        &[OID_JSON],
        OID_INT4,
        true,
        json_array_length,
    )?;
    scalar(
        registry,
        "json_object_keys",
        &[OID_JSON],
        OID_TEXT_ARRAY,
        true,
        json_object_keys,
    )?;
    scalar(
        registry,
        "json_extract_path",
        &[OID_JSON, OID_ANY],
        OID_JSON,
        true,
        json_extract_path,
    )?;
    scalar(
        registry,
        "jsonb_extract_path",
        &[OID_JSONB, OID_ANY],
        OID_JSONB,
        true,
        jsonb_extract_path,
    )?;
    scalar(
        registry,
        "json_extract_path_text",
        &[OID_JSON, OID_ANY],
        OID_TEXT,
        true,
        json_extract_path_text,
    )?;
    scalar(
        registry,
        "jsonb_extract_path_text",
        &[OID_JSONB, OID_ANY],
        OID_TEXT,
        true,
        jsonb_extract_path_text,
    )?;
    scalar(
        registry,
        "jsonb_set",
        &[OID_JSONB, OID_TEXT_ARRAY, OID_JSONB],
        OID_JSONB,
        true,
        jsonb_set,
    )?;
    scalar(
        registry,
        "jsonb_set",
        &[OID_JSONB, OID_TEXT_ARRAY, OID_JSONB, OID_BOOL],
        OID_JSONB,
        true,
        jsonb_set_with_flag,
    )?;
    scalar(
        registry,
        "jsonb_insert",
        &[OID_JSONB, OID_TEXT_ARRAY, OID_JSONB],
        OID_JSONB,
        true,
        jsonb_insert,
    )?;
    scalar(
        registry,
        "jsonb_insert",
        &[OID_JSONB, OID_TEXT_ARRAY, OID_JSONB, OID_BOOL],
        OID_JSONB,
        true,
        jsonb_insert_with_flag,
    )?;
    scalar(
        registry,
        "jsonb_delete_path",
        &[OID_JSONB, OID_TEXT_ARRAY],
        OID_JSONB,
        true,
        delete_path_alias,
    )?;
    scalar(
        registry,
        "jsonb_concat",
        &[OID_JSONB, OID_JSONB],
        OID_JSONB,
        true,
        concat,
    )?;
    scalar(
        registry,
        "json_strip_nulls",
        &[OID_JSON],
        OID_JSON,
        true,
        json_strip_nulls,
    )?;

    scalar(
        registry,
        "json_array",
        &[OID_ANY],
        OID_JSON,
        false,
        json_array,
    )?;
    scalar(
        registry,
        "json_array_absent_on_null",
        &[OID_ANY],
        OID_JSON,
        false,
        json_array_absent_on_null,
    )?;
    scalar(
        registry,
        "jsonb_array",
        &[OID_ANY],
        OID_JSONB,
        false,
        jsonb_array,
    )?;
    scalar(
        registry,
        "jsonb_array_absent_on_null",
        &[OID_ANY],
        OID_JSONB,
        false,
        jsonb_array_absent_on_null,
    )?;
    scalar(
        registry,
        "json_object",
        &[OID_ANY],
        OID_JSON,
        false,
        sql_json_object,
    )?;
    scalar(
        registry,
        "json_object_without_unique_keys",
        &[OID_ANY],
        OID_JSON,
        false,
        json_object_without_unique_keys,
    )?;
    scalar(
        registry,
        "json_object_absent_on_null",
        &[OID_ANY],
        OID_JSON,
        false,
        json_object_absent_on_null,
    )?;
    scalar(
        registry,
        "json_object_absent_on_null_without_unique_keys",
        &[OID_ANY],
        OID_JSON,
        false,
        json_object_absent_on_null_without_unique_keys,
    )?;
    scalar(
        registry,
        "json_array_from_array",
        &[OID_ANY],
        OID_JSON,
        false,
        json_array_from_array,
    )?;
    scalar(
        registry,
        "json_array_from_array_absent_on_null",
        &[OID_ANY],
        OID_JSON,
        false,
        json_array_from_array_absent_on_null,
    )?;
    scalar(
        registry,
        "jsonb_object",
        &[OID_ANY],
        OID_JSONB,
        false,
        sql_jsonb_object,
    )?;
    scalar(
        registry,
        "jsonb_object_without_unique_keys",
        &[OID_ANY],
        OID_JSONB,
        false,
        jsonb_object_without_unique_keys,
    )?;
    scalar(
        registry,
        "json_scalar",
        &[OID_ANY],
        OID_JSON,
        false,
        json_scalar,
    )?;
    scalar(
        registry,
        "jsonb_scalar",
        &[OID_ANY],
        OID_JSONB,
        false,
        jsonb_scalar,
    )?;
    scalar(
        registry,
        "json",
        &[OID_ANY],
        OID_JSON,
        false,
        json_constructor,
    )?;
    scalar(
        registry,
        "jsonb",
        &[OID_ANY],
        OID_JSONB,
        false,
        jsonb_constructor,
    )?;
    scalar(
        registry,
        "json_serialize",
        &[OID_JSON],
        OID_TEXT,
        true,
        json_serialize,
    )?;
    scalar(
        registry,
        "jsonb_serialize",
        &[OID_JSONB],
        OID_TEXT,
        true,
        jsonb_serialize,
    )?;
    scalar(
        registry,
        "jsonb_set_lax",
        &[OID_JSONB, OID_TEXT_ARRAY, OID_JSONB],
        OID_JSONB,
        false,
        jsonb_set_lax,
    )?;
    scalar(
        registry,
        "jsonb_set_lax",
        &[OID_JSONB, OID_TEXT_ARRAY, OID_JSONB, OID_BOOL, OID_TEXT],
        OID_JSONB,
        false,
        jsonb_set_lax_full,
    )?;
    scalar(
        registry,
        "jsonb_populate_record",
        &[OID_ANY, OID_JSONB],
        OID_ANY,
        true,
        jsonb_populate_record,
    )?;
    scalar(
        registry,
        "jsonb_to_record",
        &[OID_JSONB],
        OID_ANY,
        true,
        jsonb_to_record,
    )?;
    scalar(
        registry,
        "jsonb_subscript",
        &[OID_JSONB, OID_TEXT],
        OID_JSONB,
        true,
        arrow_text,
    )?;
    scalar(
        registry,
        "jsonb_subscript_int",
        &[OID_JSONB, OID_INT4],
        OID_JSONB,
        true,
        arrow_index,
    )?;
    scalar(
        registry,
        "jsonb_subscript_set",
        &[OID_JSONB, OID_TEXT, OID_JSONB],
        OID_JSONB,
        true,
        subscript_set_text,
    )?;
    scalar(
        registry,
        "jsonb_subscript_set",
        &[OID_JSONB, OID_INT4, OID_JSONB],
        OID_JSONB,
        true,
        subscript_set_int,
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

/// The JSON type name PostgreSQL reports for a plain JSON value, collapsing
/// scalars to `scalar`.
fn json_value_kind(value: &JsonValue) -> &'static str {
    match value {
        JsonValue::Object(_) => "object",
        JsonValue::Array(_) => "array",
        _ => "scalar",
    }
}

/// Looks up an object field in a parsed `json` value.
fn json_field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    match value {
        JsonValue::Object(entries) => entries
            .iter()
            .find(|(entry_key, _)| entry_key == key)
            .map(|(_, item)| item),
        _ => None,
    }
}

/// Looks up an array element in a parsed `json` value, honoring negative
/// indexes.
fn json_element<'a>(value: &'a JsonValue, index: i32) -> Option<&'a JsonValue> {
    match value {
        JsonValue::Array(items) => {
            let position = resolve_index(&index.to_string(), items.len())?;
            items.get(position)
        }
        _ => None,
    }
}

/// `json_object_field(json, text)`.
fn json_object_field(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = json_arg(args, 0)?;
    let key = text_arg(args, 1)?;
    Ok(match json_field(&value, key) {
        Some(found) => json_datum(found.clone()),
        None => Datum::Null,
    })
}

/// `json_object_field_text(json, text)`.
fn json_object_field_text(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = json_arg(args, 0)?;
    let key = text_arg(args, 1)?;
    Ok(match json_field(&value, key) {
        Some(found) => extracted_text(found),
        None => Datum::Null,
    })
}

/// `json_array_element(json, integer)`.
fn json_array_element(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = json_arg(args, 0)?;
    let index = int_arg(args, 1)?;
    Ok(match json_element(&value, index) {
        Some(found) => json_datum(found.clone()),
        None => Datum::Null,
    })
}

/// `json_array_element_text(json, integer)`.
fn json_array_element_text(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = json_arg(args, 0)?;
    let index = int_arg(args, 1)?;
    Ok(match json_element(&value, index) {
        Some(found) => extracted_text(found),
        None => Datum::Null,
    })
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

/// `jsonb_delete(jsonb, text[])`: removes every matching key from an object,
/// or every matching string element from an array.
fn delete_keys(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut value = jsonb_arg(args, 0)?;
    let keys = text_array_arg(args, 1)?;
    if matches!(value.as_value(), JsonValue::Array(_)) {
        if let JsonValue::Array(items) = value.clone().into_value() {
            let kept = items
                .into_iter()
                .filter(|item| match item {
                    JsonValue::String(text) => !keys.iter().any(|key| key == text),
                    _ => true,
                })
                .collect();
            return rebuild_jsonb(JsonValue::Array(kept));
        }
    }
    for key in &keys {
        value = value.delete_key(key);
    }
    Ok(jsonb_datum(value))
}

/// Compares two jsonb arguments with PostgreSQL's jsonb ordering.
fn jsonb_ordering(args: &[Datum]) -> Result<Ordering, FuncError> {
    let left = jsonb_arg(args, 0)?;
    let right = jsonb_arg(args, 1)?;
    Ok(left.cmp(&right))
}

/// `jsonb_eq(jsonb, jsonb)`.
fn jsonb_eq(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(jsonb_ordering(args)? == Ordering::Equal))
}

/// `jsonb_ne(jsonb, jsonb)`.
fn jsonb_ne(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(jsonb_ordering(args)? != Ordering::Equal))
}

/// `jsonb_lt(jsonb, jsonb)`.
fn jsonb_lt(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(jsonb_ordering(args)? == Ordering::Less))
}

/// `jsonb_le(jsonb, jsonb)`.
fn jsonb_le(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(jsonb_ordering(args)? != Ordering::Greater))
}

/// `jsonb_gt(jsonb, jsonb)`.
fn jsonb_gt(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(jsonb_ordering(args)? == Ordering::Greater))
}

/// `jsonb_ge(jsonb, jsonb)`.
fn jsonb_ge(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(jsonb_ordering(args)? != Ordering::Less))
}

/// `jsonb_cmp(jsonb, jsonb)`.
fn jsonb_cmp(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = match jsonb_ordering(args)? {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    };
    Ok(Datum::Int4(result))
}

/// `jsonb_hash(jsonb)`: a deterministic 32-bit hash of the canonical jsonb
/// text.
fn jsonb_hash(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in value.to_string().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let folded = ((hash >> 32) as u32) ^ (hash as u32);
    Ok(Datum::Int4(folded as i32))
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
            .map(|element| {
                Jsonb::from_value(element.clone())
                    .map(|element| Datum::Jsonb(element.to_string()))
                    .map_err(|_| invalid_json("element"))
            })
            .collect::<Result<Vec<_>, _>>()?,
    ))
}

/// `json_each(json)`, flattened into a `json[]` of `[key, value]` pairs.
fn json_each(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = json_arg(args, 0)?;
    let kind = json_value_kind(&value);
    let JsonValue::Object(entries) = value else {
        return Err(FuncError::InvalidArgument(format!(
            "cannot deconstruct a {kind}"
        )));
    };
    let rows = entries
        .into_iter()
        .map(|(key, item)| {
            let pair = JsonValue::Array(vec![JsonValue::String(key), item]);
            Datum::Json(pair.to_string())
        })
        .collect();
    Ok(Datum::Array(rows))
}

/// `json_each_text(json)`, flattened into a `json[]` of `[key, text]` pairs.
fn json_each_text(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = json_arg(args, 0)?;
    let kind = json_value_kind(&value);
    let JsonValue::Object(entries) = value else {
        return Err(FuncError::InvalidArgument(format!(
            "cannot deconstruct a {kind}"
        )));
    };
    let rows = entries
        .into_iter()
        .map(|(key, item)| {
            let text = match extracted_text(&item) {
                Datum::Text(text) => JsonValue::String(text),
                _ => JsonValue::Null,
            };
            let pair = JsonValue::Array(vec![JsonValue::String(key), text]);
            Datum::Json(pair.to_string())
        })
        .collect();
    Ok(Datum::Array(rows))
}

/// `jsonb_each_text(jsonb)`, flattened into a `jsonb[]` of `[key, text]`
/// pairs.
fn jsonb_each_text(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    if value.type_of() != "object" {
        return Err(FuncError::InvalidArgument(format!(
            "cannot deconstruct a {}",
            json_kind(&value)
        )));
    }
    let mut rows = Vec::new();
    for (key, _) in value.each() {
        let text = match value.get_text(key) {
            Some(text) => JsonValue::String(text),
            None => JsonValue::Null,
        };
        let pair = JsonValue::Array(vec![JsonValue::String(key.to_owned()), text]);
        let pair = Jsonb::from_value(pair).map_err(|_| invalid_json(key))?;
        rows.push(Datum::Jsonb(pair.to_string()));
    }
    Ok(Datum::Array(rows))
}

/// `json_array_elements(json)`, flattened into a `json[]`.
fn json_array_elements(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = json_arg(args, 0)?;
    let kind = json_value_kind(&value);
    let JsonValue::Array(items) = value else {
        return Err(FuncError::InvalidArgument(format!(
            "cannot extract elements from a {kind}"
        )));
    };
    Ok(Datum::Array(items.into_iter().map(json_datum).collect()))
}

/// `json_array_elements_text(json)`, flattened into a `text[]`.
fn json_array_elements_text(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = json_arg(args, 0)?;
    let kind = json_value_kind(&value);
    let JsonValue::Array(items) = value else {
        return Err(FuncError::InvalidArgument(format!(
            "cannot extract elements from a {kind}"
        )));
    };
    Ok(Datum::Array(
        items.iter().map(extracted_text).collect::<Vec<_>>(),
    ))
}

/// `jsonb_array_elements_text(jsonb)`, flattened into a `text[]`.
fn jsonb_array_elements_text(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    if value.type_of() != "array" {
        return Err(FuncError::InvalidArgument(format!(
            "cannot extract elements from a {}",
            json_kind(&value)
        )));
    }
    let mut rows = Vec::new();
    for (index, _) in value.array_elements().into_iter().enumerate() {
        let index = i64::try_from(index).map_err(|_| FuncError::Overflow)?;
        rows.push(
            value
                .get_index_text(index)
                .map_or(Datum::Null, Datum::Text),
        );
    }
    Ok(Datum::Array(rows))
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

/// Parses a `json` argument into a value.
fn json_arg(args: &[Datum], index: usize) -> Result<JsonValue, FuncError> {
    match args.get(index) {
        Some(Datum::Json(text) | Datum::Jsonb(text)) => {
            JsonValue::parse(text).map_err(|_| invalid_json(text))
        }
        other => Err(wrong_type("json", other)),
    }
}

/// Renders a JSON value as a `json` datum.
fn json_datum(value: JsonValue) -> Datum {
    Datum::Json(value.to_string())
}

/// `json_build_array(...)`.
fn json_build_array(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(json_datum(build_array(args)?))
}

/// `jsonb_build_array(...)`.
fn jsonb_build_array(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = build_array(args)?;
    let canonical =
        Jsonb::from_value(value).map_err(|_| FuncError::InvalidArgument("invalid jsonb".into()))?;
    Ok(Datum::Jsonb(canonical.to_string()))
}

/// Builds a JSON array from arbitrary arguments.
fn build_array(args: &[Datum]) -> Result<JsonValue, FuncError> {
    let mut items = Vec::with_capacity(args.len());
    for arg in args {
        items.push(
            datum_to_jsonb(arg)
                .map_err(|_| invalid_json(&arg.to_string()))?
                .into_value(),
        );
    }
    Ok(JsonValue::Array(items))
}

/// `json_object(text[])`.
fn json_object(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(json_datum(JsonValue::Object(object_pairs(args)?)))
}

/// `jsonb_object(text[])`.
fn jsonb_object(args: &[Datum]) -> Result<Datum, FuncError> {
    let canonical = Jsonb::from_value(JsonValue::Object(object_pairs(args)?))
        .map_err(|_| FuncError::InvalidArgument("invalid jsonb".into()))?;
    Ok(Datum::Jsonb(canonical.to_string()))
}

/// `json_object(keys text[], values text[])`.
fn json_object_two_arrays(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(json_datum(JsonValue::Object(object_pairs_two_arrays(
        args,
    )?)))
}

/// `jsonb_object(keys text[], values text[])`.
fn jsonb_object_two_arrays(args: &[Datum]) -> Result<Datum, FuncError> {
    let canonical = Jsonb::from_value(JsonValue::Object(object_pairs_two_arrays(args)?))
        .map_err(|_| FuncError::InvalidArgument("invalid jsonb".into()))?;
    Ok(Datum::Jsonb(canonical.to_string()))
}

/// Converts an array element to a JSON value, mapping `NULL` to JSON null.
fn element_json(item: &Datum) -> Result<JsonValue, FuncError> {
    match item {
        Datum::Null => Ok(JsonValue::Null),
        Datum::Text(text) => Ok(JsonValue::String(text.clone())),
        other => datum_to_jsonb(other)
            .map(Jsonb::into_value)
            .map_err(|_| invalid_json(&other.to_string())),
    }
}

/// Builds object entries from one alternating key/value array.
fn object_pairs(args: &[Datum]) -> Result<Vec<(String, JsonValue)>, FuncError> {
    let items = match args.first() {
        Some(Datum::Array(items)) => items,
        other => return Err(wrong_type("text[]", other)),
    };
    if items.len() % 2 != 0 {
        return Err(FuncError::InvalidArgument(
            "array must have even number of elements".into(),
        ));
    }
    let mut entries = Vec::with_capacity(items.len() / 2);
    for pair in items.chunks(2) {
        let key = match &pair[0] {
            Datum::Text(key) => key.clone(),
            Datum::Null => {
                return Err(FuncError::InvalidArgument(
                    "null value not allowed for object key".into(),
                ));
            }
            other => other.to_string(),
        };
        entries.push((key, element_json(&pair[1])?));
    }
    Ok(entries)
}

/// Builds object entries from parallel key and value arrays.
fn object_pairs_two_arrays(args: &[Datum]) -> Result<Vec<(String, JsonValue)>, FuncError> {
    let keys = match args.first() {
        Some(Datum::Array(items)) => items,
        other => return Err(wrong_type("text[]", other)),
    };
    let values = match args.get(1) {
        Some(Datum::Array(items)) => items,
        other => return Err(wrong_type("text[]", other)),
    };
    if keys.len() != values.len() {
        return Err(FuncError::InvalidArgument(
            "mismatched array dimensions".into(),
        ));
    }
    let mut entries = Vec::with_capacity(keys.len());
    for (key, value) in keys.iter().zip(values) {
        let key = match key {
            Datum::Text(key) => key.clone(),
            Datum::Null => {
                return Err(FuncError::InvalidArgument(
                    "null value not allowed for object key".into(),
                ));
            }
            other => other.to_string(),
        };
        entries.push((key, element_json(value)?));
    }
    Ok(entries)
}

/// `row_to_json(record)`.
///
/// Without a record type, an array argument becomes a JSON array and any other
/// value becomes its `to_jsonb` representation.
fn row_to_json(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = args.first().unwrap_or(&Datum::Null);
    let json = match value {
        Datum::Array(items) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(
                    datum_to_jsonb(item)
                        .map_err(|_| invalid_json(&item.to_string()))?
                        .into_value(),
                );
            }
            JsonValue::Array(values)
        }
        other => datum_to_jsonb(other)
            .map_err(|_| invalid_json(&other.to_string()))?
            .into_value(),
    };
    Ok(json_datum(json))
}

/// `to_json(any)`.
fn to_json(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = args.first().unwrap_or(&Datum::Null);
    let json = datum_to_jsonb(value).map_err(|_| invalid_json(&value.to_string()))?;
    Ok(Datum::Json(json.as_value().to_string()))
}

/// `array_to_json(anyarray)`.
fn array_to_json(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.first() {
        Some(Datum::Array(items)) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(
                    datum_to_jsonb(item)
                        .map_err(|_| invalid_json(&item.to_string()))?
                        .into_value(),
                );
            }
            Ok(json_datum(JsonValue::Array(values)))
        }
        other => Err(wrong_type("anyarray", other)),
    }
}

/// `pg_is_json(value, item_type, unique_keys)`: the `IS JSON` predicate.
fn is_json_predicate(args: &[Datum]) -> Result<Datum, FuncError> {
    let item_type = match args.get(1) {
        Some(Datum::Text(text)) => match text.as_str() {
            "value" => JsonItemType::Value,
            "array" => JsonItemType::Array,
            "object" => JsonItemType::Object,
            "scalar" => JsonItemType::Scalar,
            other => {
                return Err(FuncError::InvalidArgument(format!(
                    "unrecognized IS JSON item type \"{other}\""
                )));
            }
        },
        _ => {
            return Err(FuncError::InvalidArgument(
                "IS JSON item type must be text".into(),
            ));
        }
    };
    let unique_keys = match args.get(2) {
        Some(Datum::Bool(flag)) => *flag,
        _ => {
            return Err(FuncError::InvalidArgument(
                "IS JSON unique-keys flag must be boolean".into(),
            ));
        }
    };
    let result = match args.first() {
        Some(Datum::Text(text) | Datum::Json(text) | Datum::Jsonb(text)) => {
            is_valid_json(text, item_type, unique_keys)
        }
        Some(Datum::Bytea(bytes)) => match std::str::from_utf8(bytes) {
            Ok(text) => is_valid_json(text, item_type, unique_keys),
            Err(_) => {
                return Err(FuncError::InvalidArgument(
                    "invalid byte sequence for encoding \"UTF8\"".into(),
                ));
            }
        },
        Some(other) => {
            return Err(FuncError::InvalidArgument(format!(
                "cannot use type {} in IS JSON predicate",
                other.type_name()
            )));
        }
        None => {
            return Err(FuncError::InvalidArgument(
                "IS JSON requires an input value".into(),
            ));
        }
    };
    Ok(Datum::Bool(result))
}

/// `json_typeof(json)`.
fn json_typeof(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = json_arg(args, 0)?;
    Ok(Datum::Text(value.type_name().to_owned()))
}

/// `json_array_length(json)`.
fn json_array_length(args: &[Datum]) -> Result<Datum, FuncError> {
    match json_arg(args, 0)? {
        JsonValue::Array(items) => i32::try_from(items.len())
            .map(Datum::Int4)
            .map_err(|_| FuncError::Overflow),
        _ => Err(FuncError::InvalidArgument(
            "cannot get array length of a non-array".into(),
        )),
    }
}

/// `json_object_keys(json)`, flattened into a `text[]`.
fn json_object_keys(args: &[Datum]) -> Result<Datum, FuncError> {
    match json_arg(args, 0)? {
        JsonValue::Object(entries) => Ok(Datum::Array(
            entries
                .into_iter()
                .map(|(key, _)| Datum::Text(key))
                .collect(),
        )),
        _ => Err(FuncError::InvalidArgument(
            "cannot call json_object_keys on a non-object".into(),
        )),
    }
}

/// Returns the path arguments of a variadic extraction call.
fn path_strings(args: &[Datum], first: usize) -> Result<Vec<String>, FuncError> {
    let mut path = Vec::with_capacity(args.len().saturating_sub(first));
    for arg in &args[first..] {
        match arg {
            Datum::Text(text) => path.push(text.clone()),
            Datum::Null => return Err(FuncError::InvalidArgument("path element is null".into())),
            other => path.push(other.to_string()),
        }
    }
    Ok(path)
}

/// Walks a JSON value by object keys and array indexes.
fn json_get_path<'a>(value: &'a JsonValue, path: &[String]) -> Option<&'a JsonValue> {
    let mut current = value;
    for segment in path {
        current = match current {
            JsonValue::Object(entries) => entries
                .iter()
                .find(|(key, _)| key == segment)
                .map(|(_, value)| value)?,
            JsonValue::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

/// Renders an extracted JSON value as text, mapping JSON null to SQL `NULL`.
fn extracted_text(value: &JsonValue) -> Datum {
    match value {
        JsonValue::Null => Datum::Null,
        JsonValue::String(text) => Datum::Text(text.clone()),
        other => Datum::Text(other.to_string()),
    }
}

/// `json_extract_path(json, ...)`.
fn json_extract_path(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = json_arg(args, 0)?;
    let path = path_strings(args, 1)?;
    Ok(match json_get_path(&value, &path) {
        Some(found) => json_datum(found.clone()),
        None => Datum::Null,
    })
}

/// `jsonb_extract_path(jsonb, ...)`.
fn jsonb_extract_path(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    let path = path_strings(args, 1)?;
    let refs: Vec<&str> = path.iter().map(String::as_str).collect();
    Ok(optional_jsonb(value.get_path(&refs)))
}

/// `json_extract_path_text(json, ...)`.
fn json_extract_path_text(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = json_arg(args, 0)?;
    let path = path_strings(args, 1)?;
    Ok(match json_get_path(&value, &path) {
        Some(found) => extracted_text(found),
        None => Datum::Null,
    })
}

/// `jsonb_extract_path_text(jsonb, ...)`.
fn jsonb_extract_path_text(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    let path = path_strings(args, 1)?;
    let refs: Vec<&str> = path.iter().map(String::as_str).collect();
    Ok(value.get_path_text(&refs).map_or(Datum::Null, Datum::Text))
}

/// Resolves a path segment against an array length.
fn resolve_index(segment: &str, length: usize) -> Option<usize> {
    let index: i64 = segment.parse().ok()?;
    if index >= 0 {
        usize::try_from(index).ok().filter(|index| *index < length)
    } else {
        let from_end = usize::try_from(index.unsigned_abs()).ok()?;
        if from_end == 0 || from_end > length {
            None
        } else {
            Some(length - from_end)
        }
    }
}

/// Returns a mutable reference to the value at `path`.
fn value_at_path_mut<'a>(value: &'a mut JsonValue, path: &[String]) -> Option<&'a mut JsonValue> {
    let mut current = value;
    for segment in path {
        current = match current {
            JsonValue::Object(entries) => {
                &mut entries.iter_mut().find(|(key, _)| key == segment)?.1
            }
            JsonValue::Array(items) => {
                let index = resolve_index(segment, items.len())?;
                &mut items[index]
            }
            _ => return None,
        };
    }
    Some(current)
}

/// Sets `new_value` at `path`, optionally creating the final element.
fn set_path(value: &mut JsonValue, path: &[String], new_value: JsonValue, create: bool) -> bool {
    let Some((first, rest)) = path.split_first() else {
        *value = new_value;
        return true;
    };
    match value {
        JsonValue::Object(entries) => {
            if rest.is_empty() {
                if let Some((_, slot)) = entries.iter_mut().find(|(key, _)| key == first) {
                    *slot = new_value;
                    return true;
                }
                if create {
                    entries.push((first.clone(), new_value));
                    return true;
                }
                false
            } else {
                match entries.iter_mut().find(|(key, _)| key == first) {
                    Some((_, slot)) => set_path(slot, rest, new_value, create),
                    None => false,
                }
            }
        }
        JsonValue::Array(items) => {
            let Some(index) = resolve_index(first, items.len()) else {
                return false;
            };
            if rest.is_empty() {
                items[index] = new_value;
                true
            } else {
                set_path(&mut items[index], rest, new_value, create)
            }
        }
        _ => false,
    }
}

/// Inserts `new_value` before or after the element named by the last path
/// segment.
fn insert_path(value: &mut JsonValue, path: &[String], new_value: JsonValue, after: bool) -> bool {
    let Some((last, parents)) = path.split_last() else {
        return false;
    };
    let Some(parent) = value_at_path_mut(value, parents) else {
        return false;
    };
    match parent {
        JsonValue::Array(items) => {
            let Some(index) = resolve_index(last, items.len()) else {
                return false;
            };
            let position = if after { index + 1 } else { index };
            items.insert(position, new_value);
            true
        }
        JsonValue::Object(entries) => {
            if entries.iter().any(|(key, _)| key == last) {
                false
            } else {
                entries.push((last.clone(), new_value));
                true
            }
        }
        _ => false,
    }
}

/// Rebuilds a jsonb datum, mapping normalization errors.
fn rebuild_jsonb(value: JsonValue) -> Result<Datum, FuncError> {
    Jsonb::from_value(value)
        .map(|value| Datum::Jsonb(value.to_string()))
        .map_err(|_| FuncError::InvalidArgument("invalid jsonb".into()))
}

/// `jsonb_set(target, path, new_value)`.
fn jsonb_set(args: &[Datum]) -> Result<Datum, FuncError> {
    set_jsonb(args, true)
}

/// `jsonb_set(target, path, new_value, create_missing)`.
fn jsonb_set_with_flag(args: &[Datum]) -> Result<Datum, FuncError> {
    let create = match args.get(3) {
        Some(Datum::Bool(create)) => *create,
        None => true,
        other => return Err(wrong_type("boolean", other)),
    };
    set_jsonb(args, create)
}

/// Shared implementation of `jsonb_set`.
fn set_jsonb(args: &[Datum], create: bool) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    let path = text_array_arg(args, 1)?;
    let new_value = jsonb_arg(args, 2)?;
    let mut json = value.into_value();
    set_path(&mut json, &path, new_value.into_value(), create);
    rebuild_jsonb(json)
}

/// `jsonb_insert(target, path, new_value)`.
fn jsonb_insert(args: &[Datum]) -> Result<Datum, FuncError> {
    insert_jsonb(args, false)
}

/// `jsonb_insert(target, path, new_value, insert_after)`.
fn jsonb_insert_with_flag(args: &[Datum]) -> Result<Datum, FuncError> {
    let after = match args.get(3) {
        Some(Datum::Bool(after)) => *after,
        None => false,
        other => return Err(wrong_type("boolean", other)),
    };
    insert_jsonb(args, after)
}

/// Shared implementation of `jsonb_insert`.
fn insert_jsonb(args: &[Datum], after: bool) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    let path = text_array_arg(args, 1)?;
    let new_value = jsonb_arg(args, 2)?;
    let mut json = value.into_value();
    insert_path(&mut json, &path, new_value.into_value(), after);
    rebuild_jsonb(json)
}

/// `jsonb_delete_path(jsonb, path)`.
fn delete_path_alias(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    let path = text_array_arg(args, 1)?;
    let refs: Vec<&str> = path.iter().map(String::as_str).collect();
    Ok(jsonb_datum(value.delete_path(&refs)))
}

/// Recursively removes JSON null object fields, keeping array elements.
fn strip_nulls_value(value: JsonValue) -> JsonValue {
    match value {
        JsonValue::Object(entries) => JsonValue::Object(
            entries
                .into_iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(key, value)| (key, strip_nulls_value(value)))
                .collect(),
        ),
        JsonValue::Array(items) => {
            JsonValue::Array(items.into_iter().map(strip_nulls_value).collect())
        }
        other => other,
    }
}

/// `json_strip_nulls(json)`.
fn json_strip_nulls(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = json_arg(args, 0)?;
    Ok(json_datum(strip_nulls_value(value)))
}

/// Converts an argument to a JSON value, mapping failures.
fn argument_json(value: &Datum) -> Result<JsonValue, FuncError> {
    datum_to_jsonb(value)
        .map(Jsonb::into_value)
        .map_err(|_| invalid_json(&value.to_string()))
}

/// Builds a JSON array, optionally skipping `NULL` arguments.
fn sql_json_array(args: &[Datum], absent_on_null: bool, binary: bool) -> Result<Datum, FuncError> {
    let mut items = Vec::with_capacity(args.len());
    for arg in args {
        if absent_on_null && arg.is_null() {
            continue;
        }
        items.push(argument_json(arg)?);
    }
    let value = JsonValue::Array(items);
    if binary {
        rebuild_jsonb(value)
    } else {
        Ok(json_datum(value))
    }
}

/// `json_array(...)`: `NULL ON NULL`.
fn json_array(args: &[Datum]) -> Result<Datum, FuncError> {
    sql_json_array(args, false, false)
}

/// `json_array_absent_on_null(...)`.
fn json_array_absent_on_null(args: &[Datum]) -> Result<Datum, FuncError> {
    sql_json_array(args, true, false)
}

/// Builds a JSON array from an array produced by a subquery.
fn json_array_subquery(args: &[Datum], absent_on_null: bool) -> Result<Datum, FuncError> {
    match args.first() {
        Some(Datum::Array(items)) => sql_json_array(items, absent_on_null, false),
        other => Err(wrong_type("anyarray", other)),
    }
}

/// `JSON_ARRAY(SELECT ...)`: `NULL ON NULL`.
fn json_array_from_array(args: &[Datum]) -> Result<Datum, FuncError> {
    json_array_subquery(args, false)
}

/// `JSON_ARRAY(SELECT ... ABSENT ON NULL)`.
fn json_array_from_array_absent_on_null(args: &[Datum]) -> Result<Datum, FuncError> {
    json_array_subquery(args, true)
}

/// `jsonb_array(...)`: `NULL ON NULL`.
fn jsonb_array(args: &[Datum]) -> Result<Datum, FuncError> {
    sql_json_array(args, false, true)
}

/// `jsonb_array_absent_on_null(...)`.
fn jsonb_array_absent_on_null(args: &[Datum]) -> Result<Datum, FuncError> {
    sql_json_array(args, true, true)
}

/// Converts an object key argument to text.
fn json_key(value: &Datum) -> Result<String, FuncError> {
    match value {
        Datum::Null => Err(FuncError::InvalidArgument(
            "null value not allowed for object key".into(),
        )),
        Datum::Text(text) => Ok(text.clone()),
        other => {
            let json = argument_json(other)?;
            Ok(match json {
                JsonValue::String(text) => text,
                value => value.to_string(),
            })
        }
    }
}

/// Builds a JSON object from alternating key/value arguments.
fn build_sql_json_object(
    args: &[Datum],
    unique_keys: bool,
    absent_on_null: bool,
    binary: bool,
) -> Result<Datum, FuncError> {
    if args.len() % 2 != 0 {
        return Err(FuncError::InvalidArgument(
            "argument list must have even number of elements".into(),
        ));
    }
    let mut entries: Vec<(String, JsonValue)> = Vec::with_capacity(args.len() / 2);
    for pair in args.chunks(2) {
        if absent_on_null && pair[1].is_null() {
            continue;
        }
        let key = json_key(&pair[0])?;
        if unique_keys && entries.iter().any(|(existing, _)| *existing == key) {
            return Err(FuncError::InvalidArgument(
                "duplicate JSON object key value".into(),
            ));
        }
        entries.push((key, argument_json(&pair[1])?));
    }
    let value = JsonValue::Object(entries);
    if binary {
        rebuild_jsonb(value)
    } else {
        Ok(json_datum(value))
    }
}

/// `json_object(...)` with unique keys enforced.
fn sql_json_object(args: &[Datum]) -> Result<Datum, FuncError> {
    build_sql_json_object(args, true, false, false)
}

/// `json_object_without_unique_keys(...)`.
fn json_object_without_unique_keys(args: &[Datum]) -> Result<Datum, FuncError> {
    build_sql_json_object(args, false, false, false)
}

/// `json_object_absent_on_null(...)` with unique keys enforced.
fn json_object_absent_on_null(args: &[Datum]) -> Result<Datum, FuncError> {
    build_sql_json_object(args, true, true, false)
}

/// `json_object_absent_on_null_without_unique_keys(...)`.
fn json_object_absent_on_null_without_unique_keys(args: &[Datum]) -> Result<Datum, FuncError> {
    build_sql_json_object(args, false, true, false)
}

/// `jsonb_object(...)` with unique keys enforced.
fn sql_jsonb_object(args: &[Datum]) -> Result<Datum, FuncError> {
    build_sql_json_object(args, true, false, true)
}

/// `jsonb_object_without_unique_keys(...)`.
fn jsonb_object_without_unique_keys(args: &[Datum]) -> Result<Datum, FuncError> {
    build_sql_json_object(args, false, false, true)
}

/// Builds a JSON scalar from a SQL scalar.
fn sql_json_scalar(args: &[Datum], binary: bool) -> Result<Datum, FuncError> {
    let value = args.first().unwrap_or(&Datum::Null);
    let json = argument_json(value)?;
    if matches!(json, JsonValue::Array(_) | JsonValue::Object(_)) {
        return Err(FuncError::InvalidArgument(
            "cannot use non-scalar value in JSON_SCALAR".into(),
        ));
    }
    if binary {
        rebuild_jsonb(json)
    } else {
        Ok(json_datum(json))
    }
}

/// `json_scalar(any)`.
fn json_scalar(args: &[Datum]) -> Result<Datum, FuncError> {
    sql_json_scalar(args, false)
}

/// `jsonb_scalar(any)`.
fn jsonb_scalar(args: &[Datum]) -> Result<Datum, FuncError> {
    sql_json_scalar(args, true)
}

/// `json(any)`.
fn json_constructor(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = args.first().unwrap_or(&Datum::Null);
    Ok(json_datum(argument_json(value)?))
}

/// `jsonb(any)`.
fn jsonb_constructor(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = args.first().unwrap_or(&Datum::Null);
    rebuild_jsonb(argument_json(value)?)
}

/// `json_serialize(json)`.
fn json_serialize(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.first() {
        Some(Datum::Json(text)) => JsonValue::parse(text)
            .map(|value| Datum::Text(value.to_string()))
            .map_err(|_| invalid_json(text)),
        other => Err(wrong_type("json", other)),
    }
}

/// `jsonb_serialize(jsonb)`.
fn jsonb_serialize(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = jsonb_arg(args, 0)?;
    Ok(Datum::Text(value.to_string()))
}

/// `jsonb_set_lax(target, path, new_value)`.
fn jsonb_set_lax(args: &[Datum]) -> Result<Datum, FuncError> {
    set_lax_impl(args, true, "use_json_null")
}

/// `jsonb_set_lax(target, path, new_value, create_if_missing, treatment)`.
fn jsonb_set_lax_full(args: &[Datum]) -> Result<Datum, FuncError> {
    let create = match args.get(3) {
        Some(Datum::Bool(create)) => *create,
        None | Some(Datum::Null) => true,
        other => return Err(wrong_type("boolean", other)),
    };
    let treatment = match args.get(4) {
        Some(Datum::Text(treatment)) => treatment.as_str(),
        None | Some(Datum::Null) => "use_json_null",
        other => return Err(wrong_type("text", other)),
    };
    set_lax_impl(args, create, treatment)
}

/// Shared implementation of `jsonb_set_lax`.
fn set_lax_impl(args: &[Datum], create: bool, treatment: &str) -> Result<Datum, FuncError> {
    let target = match args.first() {
        Some(Datum::Null) | None => return Ok(Datum::Null),
        Some(Datum::Jsonb(text) | Datum::Json(text)) => {
            Jsonb::parse(text).map_err(|_| invalid_json(text))?
        }
        Some(other) => return Err(wrong_type("jsonb", Some(other))),
    };
    let path = text_array_arg(args, 1)?;
    match args.get(2).unwrap_or(&Datum::Null) {
        Datum::Null => match treatment {
            "raise_exception" => Err(FuncError::InvalidArgument(
                "null value cannot be added to jsonb".into(),
            )),
            "use_json_null" => {
                let mut json = target.into_value();
                set_path(&mut json, &path, JsonValue::Null, create);
                rebuild_jsonb(json)
            }
            "delete_key" => {
                let refs: Vec<&str> = path.iter().map(String::as_str).collect();
                Ok(jsonb_datum(target.delete_path(&refs)))
            }
            "return_target" => Ok(jsonb_datum(target)),
            other => Err(FuncError::InvalidArgument(format!(
                "unrecognized null_value_treatment: \"{other}\""
            ))),
        },
        Datum::Jsonb(text) | Datum::Json(text) => {
            let new_value = Jsonb::parse(text).map_err(|_| invalid_json(text))?;
            let mut json = target.into_value();
            set_path(&mut json, &path, new_value.into_value(), create);
            rebuild_jsonb(json)
        }
        other => Err(wrong_type("jsonb", Some(other))),
    }
}

/// `jsonb_populate_record(base, jsonb)`: recognized but not implemented.
fn jsonb_populate_record(_: &[Datum]) -> Result<Datum, FuncError> {
    Err(FuncError::Unsupported(
        "jsonb_populate_record is not supported".into(),
    ))
}

/// `jsonb_to_record(jsonb)`: recognized but not implemented.
fn jsonb_to_record(_: &[Datum]) -> Result<Datum, FuncError> {
    Err(FuncError::Unsupported(
        "jsonb_to_record is not supported".into(),
    ))
}

/// `jsonb_subscript_set(target, key, value)`.
fn subscript_set_text(args: &[Datum]) -> Result<Datum, FuncError> {
    let target = jsonb_arg(args, 0)?;
    let key = text_arg(args, 1)?;
    let value = jsonb_arg(args, 2)?;
    let mut json = target.into_value();
    set_path(&mut json, &[key.to_owned()], value.into_value(), true);
    rebuild_jsonb(json)
}

/// `jsonb_subscript_set(target, index, value)`.
fn subscript_set_int(args: &[Datum]) -> Result<Datum, FuncError> {
    let target = jsonb_arg(args, 0)?;
    let index = int_arg(args, 1)?;
    let value = jsonb_arg(args, 2)?;
    let mut json = target.into_value();
    set_path(&mut json, &[index.to_string()], value.into_value(), true);
    rebuild_jsonb(json)
}
