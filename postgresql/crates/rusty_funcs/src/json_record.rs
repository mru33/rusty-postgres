//! JSON/JSONB record conversion functions: `json[b]_populate_record[set]`,
//! `json[b]_to_record[set]` and `jsonb_populate_record_valid`.
//!
//! The conversion rules follow PostgreSQL's `populate_record_field()`:
//! top-level JSON objects are matched to record fields by name, missing
//! fields keep the base record's values (or `NULL` when there is no base),
//! extra keys are ignored, JSON `null` becomes SQL `NULL`, nested objects and
//! arrays are converted recursively, and scalar values are passed through the
//! target type's input/cast rules.

use rusty_types::composite;
use rusty_types::datum::Datum;
use rusty_types::json::JsonValue;
use rusty_types::jsonb::Jsonb;
use rusty_types::oid::{
    OID_BOOL, OID_JSON, OID_JSONB, OID_TEXT, OID_VARCHAR,
};

use crate::cast::cast;
use crate::error::FuncError;
use crate::registry::{OID_ANY, Registry, scalar};

/// Which JSON record conversion a call performs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonRecordKind {
    /// `json[b]_populate_record(base, json)`.
    PopulateRecord,
    /// `json[b]_populate_recordset(base, json)`.
    PopulateRecordSet,
    /// `json[b]_to_record(json)`.
    ToRecord,
    /// `json[b]_to_recordset(json)`.
    ToRecordSet,
    /// `jsonb_populate_record_valid(base, json)`.
    PopulateRecordValid,
}

impl JsonRecordKind {
    /// Recognizes a SQL function name, returning the kind and whether it is
    /// the binary (JSONB) form.
    #[must_use]
    pub fn from_function_name(name: &str) -> Option<(Self, bool)> {
        match name {
            "json_populate_record" => Some((Self::PopulateRecord, false)),
            "jsonb_populate_record" => Some((Self::PopulateRecord, true)),
            "json_populate_recordset" => Some((Self::PopulateRecordSet, false)),
            "jsonb_populate_recordset" => Some((Self::PopulateRecordSet, true)),
            "json_to_record" => Some((Self::ToRecord, false)),
            "jsonb_to_record" => Some((Self::ToRecord, true)),
            "json_to_recordset" => Some((Self::ToRecordSet, false)),
            "jsonb_to_recordset" => Some((Self::ToRecordSet, true)),
            "jsonb_populate_record_valid" => Some((Self::PopulateRecordValid, true)),
            _ => None,
        }
    }

    /// Returns the SQL function name for this kind.
    #[must_use]
    pub const fn function_name(self, is_jsonb: bool) -> &'static str {
        match (self, is_jsonb) {
            (Self::PopulateRecord, false) => "json_populate_record",
            (Self::PopulateRecord, true) => "jsonb_populate_record",
            (Self::PopulateRecordSet, false) => "json_populate_recordset",
            (Self::PopulateRecordSet, true) => "jsonb_populate_recordset",
            (Self::ToRecord, false) => "json_to_record",
            (Self::ToRecord, true) => "jsonb_to_record",
            (Self::ToRecordSet, false) => "json_to_recordset",
            (Self::ToRecordSet, true) => "jsonb_to_recordset",
            (Self::PopulateRecordValid, _) => "jsonb_populate_record_valid",
        }
    }

    /// Returns whether this conversion takes a base record as its first
    /// argument.
    #[must_use]
    pub const fn takes_base(self) -> bool {
        matches!(
            self,
            Self::PopulateRecord | Self::PopulateRecordSet | Self::PopulateRecordValid
        )
    }
}

/// One target field of a record conversion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordField {
    /// Field name used to look up the JSON object key.
    pub name: String,
    /// Target type of the field.
    pub field_type: RecordFieldType,
}

/// The target type of one record field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordFieldType {
    /// A scalar (or enum) type.
    Scalar {
        /// Type OID passed to the cast machinery.
        type_oid: u32,
    },
    /// A PostgreSQL array type.
    Array {
        /// Array type OID.
        type_oid: u32,
        /// Target type of each array element.
        element: Box<RecordFieldType>,
    },
    /// A nested composite type.
    Composite {
        /// Composite type OID.
        type_oid: u32,
        /// Nested fields in attribute order.
        fields: Vec<RecordField>,
    },
}

impl RecordFieldType {
    /// Returns the executor type OID of a column holding this field.
    ///
    /// Composite values are stored as their PostgreSQL text representation,
    /// so nested composites report [`OID_TEXT`].
    #[must_use]
    pub fn output_oid(&self) -> u32 {
        match self {
            Self::Scalar { type_oid } | Self::Array { type_oid, .. } => *type_oid,
            Self::Composite { .. } => OID_TEXT,
        }
    }
}

/// Registers the JSON record conversion functions in the built-in registry.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    scalar(
        registry,
        "json_populate_record",
        &[OID_ANY, OID_JSON],
        OID_ANY,
        false,
        json_populate_record_stub,
    )?;
    scalar(
        registry,
        "json_populate_recordset",
        &[OID_ANY, OID_JSON],
        OID_ANY,
        false,
        json_populate_recordset_stub,
    )?;
    scalar(
        registry,
        "jsonb_populate_record",
        &[OID_ANY, OID_JSONB],
        OID_ANY,
        false,
        jsonb_populate_record_stub,
    )?;
    scalar(
        registry,
        "jsonb_populate_recordset",
        &[OID_ANY, OID_JSONB],
        OID_ANY,
        false,
        jsonb_populate_recordset_stub,
    )?;
    scalar(
        registry,
        "jsonb_populate_record_valid",
        &[OID_ANY, OID_JSONB],
        OID_BOOL,
        false,
        jsonb_populate_record_valid_stub,
    )?;
    scalar(
        registry,
        "json_to_record",
        &[OID_JSON],
        OID_ANY,
        true,
        json_to_record_stub,
    )?;
    scalar(
        registry,
        "json_to_recordset",
        &[OID_JSON],
        OID_ANY,
        false,
        json_to_recordset_stub,
    )?;
    scalar(
        registry,
        "jsonb_to_record",
        &[OID_JSONB],
        OID_ANY,
        true,
        jsonb_to_record_stub,
    )?;
    scalar(
        registry,
        "jsonb_to_recordset",
        &[OID_JSONB],
        OID_ANY,
        false,
        jsonb_to_recordset_stub,
    )?;
    Ok(())
}

/// Registry fallback for `json_populate_record` called without planner type
/// metadata.
fn json_populate_record_stub(_: &[Datum]) -> Result<Datum, FuncError> {
    Err(no_row_type("json_populate_record"))
}

/// Registry fallback for `json_populate_recordset` called without planner type
/// metadata.
fn json_populate_recordset_stub(_: &[Datum]) -> Result<Datum, FuncError> {
    Err(no_row_type("json_populate_recordset"))
}

/// Registry fallback for `jsonb_populate_record` called without planner type
/// metadata.
fn jsonb_populate_record_stub(_: &[Datum]) -> Result<Datum, FuncError> {
    Err(no_row_type("jsonb_populate_record"))
}

/// Registry fallback for `jsonb_populate_recordset` called without planner
/// type metadata.
fn jsonb_populate_recordset_stub(_: &[Datum]) -> Result<Datum, FuncError> {
    Err(no_row_type("jsonb_populate_recordset"))
}

/// Registry fallback for `jsonb_populate_record_valid` called without planner
/// type metadata.
fn jsonb_populate_record_valid_stub(_: &[Datum]) -> Result<Datum, FuncError> {
    Err(no_row_type("jsonb_populate_record_valid"))
}

/// Registry fallback for `json_to_record` called without a column definition
/// list.
fn json_to_record_stub(_: &[Datum]) -> Result<Datum, FuncError> {
    Err(column_definition_list_required())
}

/// Registry fallback for `json_to_recordset` called without a column
/// definition list.
fn json_to_recordset_stub(_: &[Datum]) -> Result<Datum, FuncError> {
    Err(column_definition_list_required())
}

/// Registry fallback for `jsonb_to_record` called without a column definition
/// list.
fn jsonb_to_record_stub(_: &[Datum]) -> Result<Datum, FuncError> {
    Err(column_definition_list_required())
}

/// Registry fallback for `jsonb_to_recordset` called without a column
/// definition list.
fn jsonb_to_recordset_stub(_: &[Datum]) -> Result<Datum, FuncError> {
    Err(column_definition_list_required())
}

/// Builds the error for a missing record type.
fn no_row_type(function_name: &str) -> FuncError {
    FuncError::Runtime {
        sqlstate: "42804",
        message: format!("first argument of {function_name} must be a row type"),
    }
}

/// Builds the error for a missing column definition list.
fn column_definition_list_required() -> FuncError {
    FuncError::Runtime {
        sqlstate: "42601",
        message: "a column definition list is required for functions returning \"record\""
            .to_owned(),
    }
}

/// Evaluates a JSON record conversion as a single SQL value.
///
/// Record-valued kinds return composite text, set-valued kinds return an array
/// of composite text, and `PopulateRecordValid` returns a boolean.
///
/// # Errors
///
/// Returns conversion errors such as a non-object JSON input or a field value
/// that cannot be converted to its target type.
pub fn eval_json_record(
    kind: JsonRecordKind,
    is_jsonb: bool,
    fields: &[RecordField],
    base: Option<&Datum>,
    json: &Datum,
) -> Result<Datum, FuncError> {
    match kind {
        JsonRecordKind::PopulateRecord => {
            populate_record_value(kind, is_jsonb, fields, base.unwrap_or(&Datum::Null), json)
        }
        JsonRecordKind::ToRecord => {
            populate_record_value(kind, is_jsonb, fields, &Datum::Null, json)
        }
        JsonRecordKind::PopulateRecordSet | JsonRecordKind::ToRecordSet => {
            let rows = json_record_rows(kind, is_jsonb, fields, base, json)?;
            Ok(Datum::Array(
                rows.iter()
                    .map(|row| Datum::Text(composite::format(row)))
                    .collect(),
            ))
        }
        JsonRecordKind::PopulateRecordValid => {
            populate_record_valid(fields, base.unwrap_or(&Datum::Null), json)
                .map(Datum::Bool)
        }
    }
}

/// Evaluates a JSON record conversion as a set of rows of typed field values.
///
/// `PopulateRecord` and `ToRecord` produce zero or one row; the set-valued
/// kinds produce one row per JSON array element. `PopulateRecordValid`
/// produces one row holding the boolean result.
///
/// # Errors
///
/// Returns the same errors as [`eval_json_record`].
pub fn json_record_rows(
    kind: JsonRecordKind,
    is_jsonb: bool,
    fields: &[RecordField],
    base: Option<&Datum>,
    json: &Datum,
) -> Result<Vec<Vec<Datum>>, FuncError> {
    match kind {
        JsonRecordKind::PopulateRecord => {
            let base = base.unwrap_or(&Datum::Null);
            match populate_record_row(kind, is_jsonb, fields, base, json)? {
                Some(row) => Ok(vec![row]),
                None => Ok(vec![vec![Datum::Null; fields.len()]]),
            }
        }
        JsonRecordKind::ToRecord => {
            match populate_record_row(kind, is_jsonb, fields, &Datum::Null, json)? {
                Some(row) => Ok(vec![row]),
                None => Ok(vec![vec![Datum::Null; fields.len()]]),
            }
        }
        JsonRecordKind::PopulateRecordSet | JsonRecordKind::ToRecordSet => {
            populate_recordset_rows(kind, is_jsonb, fields, base, json)
        }
        JsonRecordKind::PopulateRecordValid => {
            let valid = populate_record_valid(fields, base.unwrap_or(&Datum::Null), json)?;
            Ok(vec![vec![Datum::Bool(valid)]])
        }
    }
}

/// Evaluates one single-record conversion, returning `None` when the result is
/// SQL `NULL`.
fn populate_record_row(
    kind: JsonRecordKind,
    is_jsonb: bool,
    fields: &[RecordField],
    base: &Datum,
    json: &Datum,
) -> Result<Option<Vec<Datum>>, FuncError> {
    let function_name = kind.function_name(is_jsonb);
    validate_base(base, function_name)?;
    if json.is_null() {
        if base.is_null() {
            return Ok(None);
        }
        return default_fields(fields, Some(base), function_name).map(Some);
    }
    let value = parse_json_datum(json, is_jsonb)?;
    populate_object_row(fields, base, &value, function_name).map(Some)
}

/// Evaluates one single-record conversion to composite text or SQL `NULL`.
fn populate_record_value(
    kind: JsonRecordKind,
    is_jsonb: bool,
    fields: &[RecordField],
    base: &Datum,
    json: &Datum,
) -> Result<Datum, FuncError> {
    let function_name = kind.function_name(is_jsonb);
    validate_base(base, function_name)?;
    if json.is_null() {
        if base.is_null() {
            return Ok(Datum::Null);
        }
        return Ok(base.clone());
    }
    let value = parse_json_datum(json, is_jsonb)?;
    let row = populate_object_row(fields, base, &value, function_name)?;
    Ok(Datum::Text(composite::format(&row)))
}

/// Evaluates `jsonb_populate_record_valid`: returns `true` when the input can
/// be converted into the record type, and `false` when conversion would fail.
///
/// # Errors
///
/// Returns an error only for a malformed base datum; conversion failures are
/// reported as `false`.
pub fn populate_record_valid(
    fields: &[RecordField],
    base: &Datum,
    json: &Datum,
) -> Result<bool, FuncError> {
    let function_name = "jsonb_populate_record";
    validate_base(base, function_name)?;
    if json.is_null() {
        return Ok(true);
    }
    let attempt = (|| -> Result<(), FuncError> {
        let value = parse_json_datum(json, true)?;
        let _ = populate_object_row(fields, base, &value, function_name)?;
        Ok(())
    })();
    Ok(attempt.is_ok())
}

/// Evaluates a recordset conversion.
fn populate_recordset_rows(
    kind: JsonRecordKind,
    is_jsonb: bool,
    fields: &[RecordField],
    base: Option<&Datum>,
    json: &Datum,
) -> Result<Vec<Vec<Datum>>, FuncError> {
    let function_name = kind.function_name(is_jsonb);
    let base = base.unwrap_or(&Datum::Null);
    validate_base(base, function_name)?;
    if json.is_null() {
        return Ok(Vec::new());
    }
    let value = parse_json_datum(json, is_jsonb)?;
    let items = match &value {
        JsonValue::Array(items) => items,
        JsonValue::Object(_) => {
            if is_jsonb {
                return Err(FuncError::InvalidArgument(format!(
                    "cannot call {function_name} on a non-array"
                )));
            }
            return Err(FuncError::InvalidArgument(format!(
                "cannot call {function_name} on an object"
            )));
        }
        _ => {
            if is_jsonb {
                return Err(FuncError::InvalidArgument(format!(
                    "cannot call {function_name} on a non-array"
                )));
            }
            return Err(FuncError::InvalidArgument(format!(
                "cannot call {function_name} on a scalar"
            )));
        }
    };
    let mut rows = Vec::with_capacity(items.len());
    for item in items {
        if !matches!(item, JsonValue::Object(_)) {
            return Err(FuncError::InvalidArgument(format!(
                "argument of {function_name} must be an array of objects"
            )));
        }
        rows.push(populate_object_row(
            fields,
            base,
            item,
            function_name,
        )?);
    }
    Ok(rows)
}

/// Validates that a non-null base argument is a composite text value.
fn validate_base(base: &Datum, function_name: &str) -> Result<(), FuncError> {
    if base.is_null() || matches!(base, Datum::Text(_)) {
        Ok(())
    } else {
        Err(no_row_type(function_name))
    }
}

/// Parses a JSON or JSONB datum into a [`JsonValue`].
fn parse_json_datum(value: &Datum, is_jsonb: bool) -> Result<JsonValue, FuncError> {
    match value {
        Datum::Json(text) => JsonValue::parse(text).map_err(|_| invalid_json(text)),
        Datum::Jsonb(text) => {
            if is_jsonb {
                Jsonb::parse(text)
                    .map(Jsonb::into_value)
                    .map_err(|_| invalid_json(text))
            } else {
                JsonValue::parse(text).map_err(|_| invalid_json(text))
            }
        }
        Datum::Text(text) => {
            if is_jsonb {
                Jsonb::parse(text)
                    .map(Jsonb::into_value)
                    .map_err(|_| invalid_json(text))
            } else {
                JsonValue::parse(text).map_err(|_| invalid_json(text))
            }
        }
        other => Err(FuncError::Runtime {
            sqlstate: "42804",
            message: format!("expected JSON value, got {}", other.type_name()),
        }),
    }
}

/// Builds the invalid-JSON error for the new record functions.
fn invalid_json(text: &str) -> FuncError {
    FuncError::InvalidTextRepresentation(format!(
        "invalid input syntax for type json: \"{text}\""
    ))
}

/// Converts the base record (if any) into typed default field values.
fn default_fields(
    fields: &[RecordField],
    base: Option<&Datum>,
    function_name: &str,
) -> Result<Vec<Datum>, FuncError> {
    let parsed = match base {
        None | Some(Datum::Null) => None,
        Some(Datum::Text(text)) => Some(
            composite::parse(text)
                .map_err(|error| FuncError::InvalidTextRepresentation(error.to_string()))?,
        ),
        Some(_) => return Err(no_row_type(function_name)),
    };
    let mut defaults = Vec::with_capacity(fields.len());
    for (index, field) in fields.iter().enumerate() {
        let text = parsed
            .as_ref()
            .and_then(|values| values.get(index))
            .and_then(Option::as_ref);
        match text {
            Some(text) => defaults.push(convert_field_text(text, &field.field_type)?),
            None => defaults.push(Datum::Null),
        }
    }
    Ok(defaults)
}

/// Populates one record row from a JSON value.
fn populate_object_row(
    fields: &[RecordField],
    base: &Datum,
    value: &JsonValue,
    function_name: &str,
) -> Result<Vec<Datum>, FuncError> {
    let entries = match value {
        JsonValue::Object(entries) => entries,
        JsonValue::Array(_) => {
            return Err(FuncError::InvalidArgument(
                "cannot call populate_composite on an array".to_owned(),
            ));
        }
        _ => {
            return Err(FuncError::InvalidArgument(
                "cannot call populate_composite on a scalar".to_owned(),
            ));
        }
    };
    let defaults = default_fields(fields, Some(base), function_name)?;
    let mut row = Vec::with_capacity(fields.len());
    for (field, default) in fields.iter().zip(&defaults) {
        let entry = entries
            .iter()
            .rev()
            .find(|(key, _)| key == &field.name)
            .map(|(_, value)| value);
        match entry {
            Some(JsonValue::Null) => row.push(Datum::Null),
            Some(value) => row.push(convert_json_value(
                value,
                &field.field_type,
                Some(default),
                &field.name,
            )?),
            None => row.push(default.clone()),
        }
    }
    Ok(row)
}

/// Converts one JSON value to the requested field type.
fn convert_json_value(
    value: &JsonValue,
    target: &RecordFieldType,
    default: Option<&Datum>,
    column_name: &str,
) -> Result<Datum, FuncError> {
    if value.is_null() {
        return Ok(Datum::Null);
    }
    match target {
        RecordFieldType::Scalar { type_oid } => convert_scalar_value(value, *type_oid),
        RecordFieldType::Array {
            type_oid,
            element,
        } => convert_array_value(value, *type_oid, element, column_name),
        RecordFieldType::Composite { fields, .. } => {
            convert_composite_value(value, fields, default)
        }
    }
}

/// Converts a JSON value to a scalar SQL datum.
fn convert_scalar_value(value: &JsonValue, type_oid: u32) -> Result<Datum, FuncError> {
    if type_oid == OID_JSONB {
        let canonical = Jsonb::from_value(value.clone())
            .map_err(|_| invalid_json(&value.to_string()))?;
        return Ok(Datum::Jsonb(canonical.to_string()));
    }
    if type_oid == OID_JSON {
        return Ok(Datum::Json(value.to_string()));
    }
    let text = json_scalar_text(value);
    if type_oid == OID_TEXT || type_oid == OID_VARCHAR || type_oid == 0 {
        return Ok(Datum::Text(text));
    }
    cast(&Datum::Text(text), type_oid)
}

/// Returns the text PostgreSQL's input function receives for a scalar JSON
/// value (strings are unquoted; containers keep their JSON text).
fn json_scalar_text(value: &JsonValue) -> String {
    match value {
        JsonValue::Null => String::new(),
        JsonValue::Bool(true) => "true".to_owned(),
        JsonValue::Bool(false) => "false".to_owned(),
        JsonValue::Number(number) => number.clone(),
        JsonValue::String(text) => text.clone(),
        JsonValue::Array(_) | JsonValue::Object(_) => value.to_string(),
    }
}

/// Converts a JSON value to a PostgreSQL array datum.
fn convert_array_value(
    value: &JsonValue,
    array_type_oid: u32,
    element: &RecordFieldType,
    column_name: &str,
) -> Result<Datum, FuncError> {
    match value {
        JsonValue::String(text) => {
            rusty_types::typeio::TypeIo::from_text(array_type_oid, text).map_err(|error| {
                FuncError::Runtime {
                    sqlstate: error.sqlstate(),
                    message: error.message().to_owned(),
                }
            })
        }
        JsonValue::Array(items) => {
            let mut elements = Vec::new();
            flatten_json_array(items, element, column_name, &mut elements)?;
            Ok(Datum::Array(elements))
        }
        _ => Err(FuncError::InvalidTextRepresentation(
            "expected JSON array".to_owned(),
        )),
    }
}

/// Flattens nested JSON arrays into a one-dimensional list of converted
/// elements.
fn flatten_json_array(
    items: &[JsonValue],
    element: &RecordFieldType,
    column_name: &str,
    out: &mut Vec<Datum>,
) -> Result<(), FuncError> {
    for item in items {
        match item {
            JsonValue::Array(nested) => {
                flatten_json_array(nested, element, column_name, out)?;
            }
            other => out.push(convert_json_value(
                other,
                element,
                None,
                column_name,
            )?),
        }
    }
    Ok(())
}

/// Converts a JSON value to a nested composite value, keeping defaults from
/// `default` when both are composites.
fn convert_composite_value(
    value: &JsonValue,
    fields: &[RecordField],
    default: Option<&Datum>,
) -> Result<Datum, FuncError> {
    match value {
        JsonValue::Object(_) => {
            let base = match default {
                Some(datum) if !datum.is_null() => datum.clone(),
                _ => Datum::Null,
            };
            let row = populate_object_row(fields, &base, value, "populate_composite")?;
            Ok(Datum::Text(composite::format(&row)))
        }
        JsonValue::String(text) => {
            let parsed = composite::parse(text)
                .map_err(|error| FuncError::InvalidTextRepresentation(error.to_string()))?;
            let mut row = Vec::with_capacity(fields.len());
            for (index, field) in fields.iter().enumerate() {
                let text = parsed
                    .get(index)
                    .and_then(Option::as_ref);
                match text {
                    Some(text) => row.push(convert_field_text(text, &field.field_type)?),
                    None => row.push(Datum::Null),
                }
            }
            Ok(Datum::Text(composite::format(&row)))
        }
        JsonValue::Array(_) => Err(FuncError::InvalidArgument(
            "cannot call populate_composite on an array".to_owned(),
        )),
        _ => Err(FuncError::InvalidArgument(
            "cannot call populate_composite on a scalar".to_owned(),
        )),
    }
}

/// Converts a text field value (from a composite literal or base record) to
/// its target type.
fn convert_field_text(text: &str, target: &RecordFieldType) -> Result<Datum, FuncError> {
    match target {
        RecordFieldType::Scalar { type_oid } => {
            if *type_oid == OID_TEXT || *type_oid == OID_VARCHAR || *type_oid == 0 {
                Ok(Datum::Text(text.to_owned()))
            } else {
                cast(&Datum::Text(text.to_owned()), *type_oid)
            }
        }
        RecordFieldType::Array { type_oid, .. } => {
            rusty_types::typeio::TypeIo::from_text(*type_oid, text).map_err(|error| {
                FuncError::Runtime {
                    sqlstate: error.sqlstate(),
                    message: error.message().to_owned(),
                }
            })
        }
        RecordFieldType::Composite { .. } => {
            composite::parse(text)
                .map_err(|error| FuncError::InvalidTextRepresentation(error.to_string()))?;
            Ok(Datum::Text(text.to_owned()))
        }
    }
}
