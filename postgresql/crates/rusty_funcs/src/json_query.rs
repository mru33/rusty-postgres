//! Evaluation of the SQL/JSON query functions `JSON_EXISTS`, `JSON_VALUE`
//! and `JSON_QUERY`.
//!
//! The evaluation is shared by the constant-expression path in the server and
//! the expression compiler in the executor. It accepts JSON contexts as
//! `json`, `jsonb` or plain `text` (parsed as JSON), and paths as `jsonpath`
//! or `text`.

use rusty_types::datum::Datum;
use rusty_types::json::JsonValue;
use rusty_types::jsonb::Jsonb;
use rusty_types::jsonpath::JsonPath;
use rusty_types::oid::{OID_BOOL, OID_INVALID, OID_JSON, OID_JSONB, OID_TEXT};

use crate::cast::cast;
use crate::error::FuncError;

/// The SQL/JSON pseudo-type OID used when a result type has not been
/// resolved yet.
const OID_UNKNOWN: u32 = 705;

/// Which SQL/JSON query function is being evaluated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JsonFuncKind {
    /// `JSON_EXISTS`.
    Exists,
    /// `JSON_VALUE`.
    Value,
    /// `JSON_QUERY`.
    Query,
}

impl JsonFuncKind {
    /// Returns the SQL function name PostgreSQL uses for the default output
    /// column name.
    #[must_use]
    pub const fn sql_name(self) -> &'static str {
        match self {
            Self::Exists => "json_exists",
            Self::Value => "json_value",
            Self::Query => "json_query",
        }
    }

    /// Returns the default result type OID of this function.
    #[must_use]
    pub const fn default_returning(self) -> u32 {
        match self {
            Self::Exists => OID_BOOL,
            Self::Value => OID_TEXT,
            Self::Query => OID_JSONB,
        }
    }
}

/// A resolved `ON EMPTY`/`ON ERROR` behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JsonBehaviorKind {
    /// Raise an error.
    Error,
    /// Return SQL `NULL`.
    Null,
    /// Return the expression of a `DEFAULT` clause.
    Default,
    /// Return an empty JSON array/object (legacy `EMPTY` spelling).
    Empty,
    /// Return an empty JSON array.
    EmptyArray,
    /// Return an empty JSON object.
    EmptyObject,
    /// Return boolean `true`.
    True,
    /// Return boolean `false`.
    False,
    /// Return boolean `unknown` (SQL `NULL`).
    Unknown,
}

/// The raw result of applying a JSONPath to a context value.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonFuncOutcome {
    /// A concrete result value.
    Value(Datum),
    /// The path yielded no item.
    Empty,
    /// Evaluation failed (for example a strict-mode path error, multiple
    /// items where a singleton is required, or a failed coercion).
    Error(String),
}

/// The result of applying the `ON EMPTY`/`ON ERROR` behaviors to a
/// [`JsonFuncOutcome`].
#[derive(Clone, Debug, PartialEq)]
pub enum ResolvedJsonOutcome {
    /// A concrete result value.
    Value(Datum),
    /// The `ON EMPTY DEFAULT` expression must be evaluated.
    DefaultEmpty,
    /// The `ON ERROR DEFAULT` expression must be evaluated.
    DefaultError,
}

/// Evaluates one SQL/JSON query function's core path evaluation.
///
/// Invalid JSON context or invalid JSONPath text is reported as a
/// [`FuncError::InvalidArgument`] (the same error existing JSONPath functions
/// raise). Errors raised while evaluating the path are returned as
/// [`JsonFuncOutcome::Error`] so the caller can apply `ON ERROR`.
///
/// # Errors
///
/// Returns a [`FuncError`] for an invalid JSON context, an invalid path, or a
/// context/path argument of an unsupported type.
pub fn eval_json_function(
    kind: JsonFuncKind,
    context: &Datum,
    path: &Datum,
    returning: u32,
) -> Result<JsonFuncOutcome, FuncError> {
    if context.is_null() || path.is_null() {
        return Ok(JsonFuncOutcome::Value(Datum::Null));
    }
    let value = context_jsonb(context)?;
    let path = path_value(path)?;
    let results = match path.evaluate(&value) {
        Ok(results) => results,
        Err(error) => return Ok(JsonFuncOutcome::Error(error.to_string())),
    };
    match kind {
        JsonFuncKind::Exists => Ok(JsonFuncOutcome::Value(Datum::Bool(!results.is_empty()))),
        JsonFuncKind::Value => Ok(eval_value(&results, returning)),
        JsonFuncKind::Query => Ok(eval_query(&results, returning)),
    }
}

/// Applies the resolved `ON EMPTY`/`ON ERROR` behaviors to an outcome.
///
/// Fixed behaviors are returned directly. `DEFAULT` behaviors return
/// [`ResolvedJsonOutcome::DefaultEmpty`] or
/// [`ResolvedJsonOutcome::DefaultError`] so the caller can evaluate the
/// default expression lazily.
///
/// # Errors
///
/// Returns an [`FuncError`] when the selected behavior is `ERROR`.
pub fn resolve_json_outcome(
    outcome: JsonFuncOutcome,
    on_empty: JsonBehaviorKind,
    on_error: JsonBehaviorKind,
    result_type: u32,
) -> Result<ResolvedJsonOutcome, FuncError> {
    match outcome {
        JsonFuncOutcome::Value(value) => Ok(ResolvedJsonOutcome::Value(value)),
        JsonFuncOutcome::Empty => apply_behavior(
            on_empty,
            "JSON path expression returned no items",
            result_type,
            true,
        ),
        JsonFuncOutcome::Error(message) => apply_behavior(on_error, &message, result_type, false),
    }
}

/// Applies one behavior to an empty or failed evaluation.
fn apply_behavior(
    behavior: JsonBehaviorKind,
    message: &str,
    result_type: u32,
    empty: bool,
) -> Result<ResolvedJsonOutcome, FuncError> {
    match behavior {
        JsonBehaviorKind::Error => Err(FuncError::InvalidArgument(message.to_owned())),
        JsonBehaviorKind::Null | JsonBehaviorKind::Unknown => {
            Ok(ResolvedJsonOutcome::Value(Datum::Null))
        }
        JsonBehaviorKind::Default => Ok(if empty {
            ResolvedJsonOutcome::DefaultEmpty
        } else {
            ResolvedJsonOutcome::DefaultError
        }),
        JsonBehaviorKind::Empty | JsonBehaviorKind::EmptyArray => {
            Ok(ResolvedJsonOutcome::Value(fixed_json("[]", result_type)))
        }
        JsonBehaviorKind::EmptyObject => {
            Ok(ResolvedJsonOutcome::Value(fixed_json("{}", result_type)))
        }
        JsonBehaviorKind::True => Ok(ResolvedJsonOutcome::Value(Datum::Bool(true))),
        JsonBehaviorKind::False => Ok(ResolvedJsonOutcome::Value(Datum::Bool(false))),
    }
}

/// Builds a fixed JSON result for `EMPTY ARRAY`/`EMPTY OBJECT` behaviors.
fn fixed_json(text: &str, result_type: u32) -> Datum {
    if result_type == OID_JSON {
        Datum::Json(text.to_owned())
    } else {
        Datum::Text(text.to_owned())
    }
}

/// Parses the context argument as `jsonb`.
fn context_jsonb(context: &Datum) -> Result<Jsonb, FuncError> {
    match context {
        Datum::Json(text) | Datum::Jsonb(text) | Datum::Text(text) => {
            Jsonb::parse(text).map_err(|_| {
                FuncError::InvalidTextRepresentation(format!(
                    "invalid input syntax for type json: \"{text}\""
                ))
            })
        }
        other => Err(FuncError::InvalidArgument(format!(
            "expected json or jsonb, got {}",
            other.type_name()
        ))),
    }
}

/// Extracts the path argument.
fn path_value(path: &Datum) -> Result<JsonPath, FuncError> {
    match path {
        Datum::JsonPath(path) => Ok(path.clone()),
        Datum::Text(text) => JsonPath::parse(text).map_err(|_| {
            FuncError::InvalidTextRepresentation(format!(
                "invalid input syntax for type jsonpath: \"{text}\""
            ))
        }),
        other => Err(FuncError::InvalidArgument(format!(
            "expected jsonpath, got {}",
            other.type_name()
        ))),
    }
}

/// Evaluates `JSON_VALUE` over the path results.
fn eval_value(results: &[JsonValue], returning: u32) -> JsonFuncOutcome {
    if results.is_empty() {
        return JsonFuncOutcome::Empty;
    }
    if results.len() != 1 {
        return JsonFuncOutcome::Error(
            "JSON path expression in JSON_VALUE should return singleton scalar item.".to_owned(),
        );
    }
    match &results[0] {
        JsonValue::Null => JsonFuncOutcome::Value(Datum::Null),
        JsonValue::Bool(value) => {
            let text = if *value { "true" } else { "false" };
            coerce_text_result(text, returning)
        }
        JsonValue::Number(value) => coerce_text_result(value, returning),
        JsonValue::String(value) => coerce_text_result(value, returning),
        JsonValue::Array(_) | JsonValue::Object(_) => JsonFuncOutcome::Error(
            "JSON path expression in JSON_VALUE should return singleton scalar item.".to_owned(),
        ),
    }
}

/// Coerces a scalar text result to the `RETURNING` type.
fn coerce_text_result(text: &str, returning: u32) -> JsonFuncOutcome {
    if returning == OID_TEXT || returning == OID_INVALID || returning == OID_UNKNOWN {
        return JsonFuncOutcome::Value(Datum::Text(text.to_owned()));
    }
    match cast(&Datum::Text(text.to_owned()), returning) {
        Ok(value) => JsonFuncOutcome::Value(value),
        Err(error) => JsonFuncOutcome::Error(error.to_string()),
    }
}

/// Evaluates `JSON_QUERY` over the path results.
fn eval_query(results: &[JsonValue], returning: u32) -> JsonFuncOutcome {
    if results.is_empty() {
        return JsonFuncOutcome::Empty;
    }
    if results.len() != 1 {
        return JsonFuncOutcome::Error(
            "JSON path expression in JSON_QUERY should return singleton item.".to_owned(),
        );
    }
    let text = results[0].to_string();
    match returning {
        OID_JSON => JsonFuncOutcome::Value(Datum::Json(text)),
        OID_JSONB | OID_TEXT | OID_INVALID | OID_UNKNOWN => {
            JsonFuncOutcome::Value(Datum::Text(text))
        }
        _ => match cast(&Datum::Text(text), returning) {
            Ok(value) => JsonFuncOutcome::Value(value),
            Err(error) => JsonFuncOutcome::Error(error.to_string()),
        },
    }
}
