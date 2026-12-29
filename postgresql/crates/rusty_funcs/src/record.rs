//! PostgreSQL composite (`record`) comparison, I/O, and binary transfer
//! functions.
//!
//! The engine represents composite values either as [`Datum::Array`] (a
//! `ROW(...)` constructor) or as PostgreSQL composite text `(field1,...)`
//! ([`Datum::Text`]). These functions accept both representations and always
//! return the composite text representation for record-typed results.

use std::cmp::Ordering;

use rusty_types::composite;
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_BYTEA, OID_INT4, OID_OID, OID_RECORD, OID_TEXT};
use rusty_types::typeio::TypeIo;

use crate::error::FuncError;
use crate::oid_names::type_name;
use crate::registry::{OID_ANY, Registry, scalar};

/// One field of a composite value.
#[derive(Clone, Debug, PartialEq)]
pub enum RecordValue {
    /// SQL NULL field.
    Null,
    /// A field carrying its Rust datum and type.
    Typed(Datum),
    /// A field parsed from composite text whose type is not known.
    Text(String),
}

/// Registers the record comparison, I/O and binary transfer functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    let pair = &[OID_ANY, OID_ANY];
    for (name, function) in [
        ("record_eq", record_eq as crate::function::ScalarFn),
        ("record_ne", record_ne),
        ("record_lt", record_lt),
        ("record_le", record_le),
        ("record_gt", record_gt),
        ("record_ge", record_ge),
        ("record_image_eq", record_image_eq),
        ("record_image_ne", record_image_ne),
        ("record_image_lt", record_image_lt),
        ("record_image_le", record_image_le),
        ("record_image_gt", record_image_gt),
        ("record_image_ge", record_image_ge),
    ] {
        scalar(registry, name, pair, OID_BOOL, true, function)?;
    }
    // Record image comparison operators (PG pg_operator.dat).
    for (name, function) in [
        ("*=", record_image_eq as crate::function::ScalarFn),
        ("*<>", record_image_ne),
        ("*<", record_image_lt),
        ("*<=", record_image_le),
        ("*>", record_image_gt),
        ("*>=", record_image_ge),
    ] {
        scalar(registry, name, pair, OID_BOOL, true, function)?;
    }
    scalar(registry, "btrecordcmp", pair, OID_INT4, true, btrecordcmp)?;
    scalar(
        registry,
        "btrecordimagecmp",
        pair,
        OID_INT4,
        true,
        btrecordimagecmp,
    )?;
    scalar(
        registry,
        "record_smaller",
        pair,
        OID_RECORD,
        true,
        record_smaller,
    )?;
    scalar(
        registry,
        "record_larger",
        pair,
        OID_RECORD,
        true,
        record_larger,
    )?;
    scalar(
        registry,
        "record_out",
        &[OID_ANY],
        OID_TEXT,
        true,
        record_out,
    )?;
    scalar(
        registry,
        "record_in",
        &[OID_TEXT, OID_OID],
        OID_RECORD,
        true,
        record_in,
    )?;
    scalar(
        registry,
        "record_in",
        &[OID_TEXT, OID_OID, OID_INT4],
        OID_RECORD,
        true,
        record_in,
    )?;
    scalar(
        registry,
        "record_send",
        &[OID_ANY],
        OID_BYTEA,
        true,
        record_send,
    )?;
    scalar(
        registry,
        "record_recv",
        &[OID_BYTEA, OID_OID],
        OID_RECORD,
        true,
        record_recv,
    )?;
    scalar(
        registry,
        "record_recv",
        &[OID_BYTEA, OID_OID, OID_INT4],
        OID_RECORD,
        true,
        record_recv,
    )?;
    Ok(())
}

/// Converts an argument into composite fields.
pub fn record_fields(value: &Datum) -> Result<Vec<RecordValue>, FuncError> {
    match value {
        Datum::Array(items) => Ok(items
            .iter()
            .map(|item| {
                if item.is_null() {
                    RecordValue::Null
                } else {
                    RecordValue::Typed(item.clone())
                }
            })
            .collect()),
        Datum::Text(text) => {
            let parsed = parse_composite_text(text)?;
            Ok(parsed
                .into_iter()
                .map(|field| match field {
                    Some(text) => RecordValue::Text(text),
                    None => RecordValue::Null,
                })
                .collect())
        }
        other => Err(FuncError::InvalidArgument(format!(
            "expected record, got {}",
            other.type_name()
        ))),
    }
}

/// Parses composite text, reporting PostgreSQL's malformed-record error.
fn parse_composite_text(text: &str) -> Result<Vec<Option<String>>, FuncError> {
    composite::parse(text).map_err(|_| {
        FuncError::InvalidTextRepresentation(format!("malformed record literal: \"{text}\""))
    })
}

/// Formats one record datum as composite text.
pub fn record_text(value: &Datum) -> Result<String, FuncError> {
    match value {
        Datum::Array(items) => Ok(composite::format(items)),
        Datum::Text(text) => {
            let parsed = parse_composite_text(text)?;
            let datums: Vec<Datum> = parsed
                .into_iter()
                .map(|field| match field {
                    Some(text) => Datum::Text(text),
                    None => Datum::Null,
                })
                .collect();
            Ok(composite::format(&datums))
        }
        other => Err(FuncError::InvalidArgument(format!(
            "expected record, got {}",
            other.type_name()
        ))),
    }
}

/// Returns whether a field is SQL NULL.
fn field_is_null(field: &RecordValue) -> bool {
    matches!(field, RecordValue::Null)
}

/// Returns the text image of a non-null field.
fn field_image(field: &RecordValue) -> String {
    match field {
        RecordValue::Null => String::new(),
        RecordValue::Typed(value) => value.to_string(),
        RecordValue::Text(text) => text.clone(),
    }
}

/// Returns whether a type OID is a numeric-family type.
fn is_numeric_oid(oid: u32) -> bool {
    matches!(
        oid,
        rusty_types::oid::OID_INT2
            | rusty_types::oid::OID_INT4
            | rusty_types::oid::OID_INT8
            | rusty_types::oid::OID_FLOAT4
            | rusty_types::oid::OID_FLOAT8
            | rusty_types::oid::OID_NUMERIC
    )
}

/// Compares two typed non-null field values.
fn compare_typed(left: &Datum, right: &Datum) -> Result<Ordering, FuncError> {
    crate::compare::compare_values(left, right)
}

/// Compares two record fields using PostgreSQL's numeric ordering, where
/// NULL sorts greater than any non-null value.
fn compare_field(
    left: &RecordValue,
    right: &RecordValue,
    column: usize,
) -> Result<Ordering, FuncError> {
    match (left, right) {
        (RecordValue::Null, RecordValue::Null) => Ok(Ordering::Equal),
        (RecordValue::Null, _) => Ok(Ordering::Greater),
        (_, RecordValue::Null) => Ok(Ordering::Less),
        (RecordValue::Typed(left), RecordValue::Typed(right)) => {
            let left_oid = left.type_oid();
            let right_oid = right.type_oid();
            if left_oid != right_oid && !(is_numeric_oid(left_oid) && is_numeric_oid(right_oid)) {
                return Err(FuncError::Runtime {
                    sqlstate: "42804",
                    message: format!(
                        "cannot compare dissimilar column types {} and {} at record column {}",
                        type_name(left_oid),
                        type_name(right_oid),
                        column + 1
                    ),
                });
            }
            compare_typed(left, right)
        }
        (RecordValue::Typed(left), RecordValue::Text(right)) => {
            match TypeIo::from_text(left.type_oid(), right) {
                Ok(parsed) => compare_typed(left, &parsed),
                Err(_) => Ok(left.to_string().cmp(right)),
            }
        }
        (RecordValue::Text(left), RecordValue::Typed(right)) => {
            match TypeIo::from_text(right.type_oid(), left) {
                Ok(parsed) => compare_typed(&parsed, right),
                Err(_) => Ok(left.cmp(&right.to_string())),
            }
        }
        (RecordValue::Text(left), RecordValue::Text(right)) => Ok(left.cmp(right)),
    }
}

/// Compares two record values using PostgreSQL's `record_cmp` semantics.
pub fn record_order(left: &Datum, right: &Datum) -> Result<Ordering, FuncError> {
    let left_fields = record_fields(left)?;
    let right_fields = record_fields(right)?;
    let common = left_fields.len().min(right_fields.len());
    for index in 0..common {
        let ordering = compare_field(&left_fields[index], &right_fields[index], index)?;
        if ordering != Ordering::Equal {
            return Ok(ordering);
        }
    }
    if left_fields.len() != right_fields.len() {
        return Err(FuncError::Runtime {
            sqlstate: "42804",
            message: "cannot compare record types with different numbers of columns".to_owned(),
        });
    }
    Ok(Ordering::Equal)
}

/// Compares two record values by their output text images, bytewise.
pub fn record_image_order(left: &Datum, right: &Datum) -> Result<Ordering, FuncError> {
    let left_fields = record_fields(left)?;
    let right_fields = record_fields(right)?;
    let common = left_fields.len().min(right_fields.len());
    for index in 0..common {
        let left_field = &left_fields[index];
        let right_field = &right_fields[index];
        let ordering = match (field_is_null(left_field), field_is_null(right_field)) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => field_image(left_field)
                .as_bytes()
                .cmp(field_image(right_field).as_bytes()),
        };
        if ordering != Ordering::Equal {
            return Ok(ordering);
        }
    }
    if left_fields.len() != right_fields.len() {
        return Err(FuncError::Runtime {
            sqlstate: "42804",
            message: "cannot compare record types with different numbers of columns".to_owned(),
        });
    }
    Ok(Ordering::Equal)
}

/// Extracts the first two record arguments.
fn record_args(args: &[Datum]) -> Result<(&Datum, &Datum), FuncError> {
    match (args.first(), args.get(1)) {
        (Some(left), Some(right)) => Ok((left, right)),
        _ => Err(FuncError::InvalidArgument(
            "missing record argument".to_owned(),
        )),
    }
}

/// `record_eq(record, record)`.
fn record_eq(args: &[Datum]) -> Result<Datum, FuncError> {
    let (left, right) = record_args(args)?;
    Ok(Datum::Bool(record_order(left, right)? == Ordering::Equal))
}

/// `record_ne(record, record)`.
fn record_ne(args: &[Datum]) -> Result<Datum, FuncError> {
    let (left, right) = record_args(args)?;
    Ok(Datum::Bool(record_order(left, right)? != Ordering::Equal))
}

/// `record_lt(record, record)`.
fn record_lt(args: &[Datum]) -> Result<Datum, FuncError> {
    let (left, right) = record_args(args)?;
    Ok(Datum::Bool(record_order(left, right)? == Ordering::Less))
}

/// `record_le(record, record)`.
fn record_le(args: &[Datum]) -> Result<Datum, FuncError> {
    let (left, right) = record_args(args)?;
    Ok(Datum::Bool(record_order(left, right)? != Ordering::Greater))
}

/// `record_gt(record, record)`.
fn record_gt(args: &[Datum]) -> Result<Datum, FuncError> {
    let (left, right) = record_args(args)?;
    Ok(Datum::Bool(record_order(left, right)? == Ordering::Greater))
}

/// `record_ge(record, record)`.
fn record_ge(args: &[Datum]) -> Result<Datum, FuncError> {
    let (left, right) = record_args(args)?;
    Ok(Datum::Bool(record_order(left, right)? != Ordering::Less))
}

/// `btrecordcmp(record, record)`.
fn btrecordcmp(args: &[Datum]) -> Result<Datum, FuncError> {
    let (left, right) = record_args(args)?;
    Ok(Datum::Int4(ordering_code(record_order(left, right)?)))
}

/// `record_image_eq(record, record)`.
fn record_image_eq(args: &[Datum]) -> Result<Datum, FuncError> {
    let (left, right) = record_args(args)?;
    Ok(Datum::Bool(
        record_image_order(left, right)? == Ordering::Equal,
    ))
}

/// `record_image_ne(record, record)`.
fn record_image_ne(args: &[Datum]) -> Result<Datum, FuncError> {
    let (left, right) = record_args(args)?;
    Ok(Datum::Bool(
        record_image_order(left, right)? != Ordering::Equal,
    ))
}

/// `record_image_lt(record, record)`.
fn record_image_lt(args: &[Datum]) -> Result<Datum, FuncError> {
    let (left, right) = record_args(args)?;
    Ok(Datum::Bool(
        record_image_order(left, right)? == Ordering::Less,
    ))
}

/// `record_image_le(record, record)`.
fn record_image_le(args: &[Datum]) -> Result<Datum, FuncError> {
    let (left, right) = record_args(args)?;
    Ok(Datum::Bool(
        record_image_order(left, right)? != Ordering::Greater,
    ))
}

/// `record_image_gt(record, record)`.
fn record_image_gt(args: &[Datum]) -> Result<Datum, FuncError> {
    let (left, right) = record_args(args)?;
    Ok(Datum::Bool(
        record_image_order(left, right)? == Ordering::Greater,
    ))
}

/// `record_image_ge(record, record)`.
fn record_image_ge(args: &[Datum]) -> Result<Datum, FuncError> {
    let (left, right) = record_args(args)?;
    Ok(Datum::Bool(
        record_image_order(left, right)? != Ordering::Less,
    ))
}

/// `btrecordimagecmp(record, record)`.
fn btrecordimagecmp(args: &[Datum]) -> Result<Datum, FuncError> {
    let (left, right) = record_args(args)?;
    Ok(Datum::Int4(ordering_code(record_image_order(left, right)?)))
}

/// Encodes a comparison result as `-1`, `0` or `1`.
const fn ordering_code(ordering: Ordering) -> i32 {
    match ordering {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

/// `record_larger(record, record)`.
fn record_larger(args: &[Datum]) -> Result<Datum, FuncError> {
    let (left, right) = record_args(args)?;
    let selected = if record_order(left, right)? == Ordering::Greater {
        left
    } else {
        right
    };
    Ok(Datum::Text(record_text(selected)?))
}

/// `record_smaller(record, record)`.
fn record_smaller(args: &[Datum]) -> Result<Datum, FuncError> {
    let (left, right) = record_args(args)?;
    let selected = if record_order(left, right)? == Ordering::Less {
        left
    } else {
        right
    };
    Ok(Datum::Text(record_text(selected)?))
}

/// `record_out(record)`.
fn record_out(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = args
        .first()
        .ok_or_else(|| FuncError::InvalidArgument("missing record argument".to_owned()))?;
    Ok(Datum::Text(record_text(value)?))
}

/// Extracts an OID-like argument.
fn oid_arg(args: &[Datum], index: usize) -> Result<u32, FuncError> {
    match args.get(index) {
        Some(Datum::Oid(value)) => Ok(*value),
        Some(Datum::Int4(value)) => u32::try_from(*value).map_err(|_| FuncError::Overflow),
        Some(Datum::Int8(value)) => u32::try_from(*value).map_err(|_| FuncError::Overflow),
        Some(other) => Err(FuncError::InvalidArgument(format!(
            "expected oid, got {}",
            other.type_name()
        ))),
        None => Err(FuncError::InvalidArgument(
            "missing oid argument".to_owned(),
        )),
    }
}

/// Extracts the text argument.
fn text_arg(args: &[Datum], index: usize) -> Result<&str, FuncError> {
    match args.get(index) {
        Some(Datum::Text(value)) => Ok(value.as_str()),
        Some(other) => Err(FuncError::InvalidArgument(format!(
            "expected text, got {}",
            other.type_name()
        ))),
        None => Err(FuncError::InvalidArgument(
            "missing text argument".to_owned(),
        )),
    }
}

/// Extracts the bytea argument.
fn bytea_arg(args: &[Datum], index: usize) -> Result<&[u8], FuncError> {
    match args.get(index) {
        Some(Datum::Bytea(value)) => Ok(value.as_slice()),
        Some(other) => Err(FuncError::InvalidArgument(format!(
            "expected bytea, got {}",
            other.type_name()
        ))),
        None => Err(FuncError::InvalidArgument(
            "missing bytea argument".to_owned(),
        )),
    }
}

/// Extracts an optional typmod argument; negative or absent means none.
fn typmod_arg(args: &[Datum], index: usize) -> i32 {
    match args.get(index) {
        Some(Datum::Int4(value)) => *value,
        Some(Datum::Int8(value)) => i32::try_from(*value).unwrap_or(-1),
        _ => -1,
    }
}

/// Reports the anonymous-record input error when no type description exists.
fn check_record_type(oid: u32, typmod: i32) -> Result<(), FuncError> {
    if oid == OID_RECORD && typmod < 0 {
        return Err(FuncError::Runtime {
            sqlstate: "0A000",
            message: "input of anonymous composite types is not implemented".to_owned(),
        });
    }
    Ok(())
}

/// `record_in(text, oid [, int4])`.
fn record_in(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let oid = oid_arg(args, 1)?;
    let typmod = typmod_arg(args, 2);
    check_record_type(oid, typmod)?;
    let parsed = parse_composite_text(text)?;
    let datums: Vec<Datum> = parsed
        .into_iter()
        .map(|field| match field {
            Some(text) => Datum::Text(text),
            None => Datum::Null,
        })
        .collect();
    Ok(Datum::Text(composite::format(&datums)))
}

/// `record_send(record)`.
fn record_send(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = args
        .first()
        .ok_or_else(|| FuncError::InvalidArgument("missing record argument".to_owned()))?;
    let fields = record_fields(value)?;
    let mut bytes = Vec::new();
    let count = i32::try_from(fields.len()).map_err(|_| FuncError::Overflow)?;
    bytes.extend_from_slice(&count.to_be_bytes());
    for field in fields {
        match field {
            RecordValue::Null => {
                bytes.extend_from_slice(&OID_TEXT.to_be_bytes());
                bytes.extend_from_slice(&(-1i32).to_be_bytes());
            }
            RecordValue::Typed(datum) => {
                let type_oid = datum.type_oid();
                let encoded = match TypeIo::to_binary_oid(type_oid, &datum) {
                    Ok(encoded) => (type_oid, encoded),
                    Err(_) => (OID_TEXT, datum.to_string().into_bytes()),
                };
                bytes.extend_from_slice(&encoded.0.to_be_bytes());
                let length = i32::try_from(encoded.1.len()).map_err(|_| FuncError::Overflow)?;
                bytes.extend_from_slice(&length.to_be_bytes());
                bytes.extend_from_slice(&encoded.1);
            }
            RecordValue::Text(text) => {
                bytes.extend_from_slice(&OID_TEXT.to_be_bytes());
                let length = i32::try_from(text.len()).map_err(|_| FuncError::Overflow)?;
                bytes.extend_from_slice(&length.to_be_bytes());
                bytes.extend_from_slice(text.as_bytes());
            }
        }
    }
    Ok(Datum::Bytea(bytes))
}

/// Reads a big-endian i32 from `bytes` at `position`.
fn read_i32(bytes: &[u8], position: &mut usize) -> Result<i32, FuncError> {
    let short = || FuncError::InvalidTextRepresentation("insufficient binary data".into());
    let end = position.checked_add(4).ok_or_else(short)?;
    let slice = bytes.get(*position..end).ok_or_else(short)?;
    *position = end;
    Ok(i32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// `record_recv(bytea, oid [, int4])`.
fn record_recv(args: &[Datum]) -> Result<Datum, FuncError> {
    let bytes = bytea_arg(args, 0)?;
    let oid = oid_arg(args, 1)?;
    let typmod = typmod_arg(args, 2);
    check_record_type(oid, typmod)?;
    let mut position = 0usize;
    let count = read_i32(bytes, &mut position)?;
    if count < 0 || count as usize > bytes.len().saturating_sub(position) / 8 {
        return Err(FuncError::InvalidTextRepresentation(
            "insufficient binary data".into(),
        ));
    }
    let mut values = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let field_oid = read_i32(bytes, &mut position)? as u32;
        let length = read_i32(bytes, &mut position)?;
        if length == -1 {
            values.push(Datum::Null);
            continue;
        }
        if length < 0 {
            return Err(FuncError::InvalidTextRepresentation(
                "insufficient binary data".into(),
            ));
        }
        let end = position.checked_add(length as usize).ok_or_else(|| {
            FuncError::InvalidTextRepresentation("insufficient binary data".into())
        })?;
        let data = bytes.get(position..end).ok_or_else(|| {
            FuncError::InvalidTextRepresentation("insufficient binary data".into())
        })?;
        position = end;
        let decoded = match TypeIo::from_binary(field_oid, data) {
            Ok(datum) => datum,
            Err(error) if error.sqlstate() == "42704" || field_oid == OID_TEXT => {
                let text = std::str::from_utf8(data)
                    .map_err(|_| {
                        FuncError::InvalidTextRepresentation(
                            "invalid byte sequence in record field".to_owned(),
                        )
                    })?
                    .to_owned();
                Datum::Text(text)
            }
            Err(error) => {
                return Err(match error.sqlstate() {
                    "22P02" => FuncError::InvalidTextRepresentation(error.message().to_owned()),
                    "22003" => FuncError::OutOfRange(error.message().to_owned()),
                    _ => FuncError::InvalidArgument(error.message().to_owned()),
                });
            }
        };
        values.push(decoded);
    }
    Ok(Datum::Text(composite::format(&values)))
}
