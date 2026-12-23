//! Character-encoding, case-conversion, digest and collation functions.

use std::cmp::Ordering;

use rusty_encoding::{
    CollationRegistry, Encoding, NormalizationForm, char_length as encoded_char_length,
    convert_from_utf8, convert_to_utf8, initcap as fold_initcap,
    is_normalized as encoding_is_normalized, like_escape, lower as fold_lower,
    normalize as encoding_normalize, octet_length as encoded_octet_length, upper as fold_upper,
};
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_BYTEA, OID_INT4, OID_TEXT};

use crate::codec;
use crate::error::FuncError;
use crate::registry::{Registry, scalar};

/// Registers the encoding-aware text functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    let text = &[OID_TEXT];
    let text_text = &[OID_TEXT, OID_TEXT];

    scalar(registry, "length", text, OID_INT4, true, length)?;
    scalar(registry, "char_length", text, OID_INT4, true, length)?;
    scalar(registry, "octet_length", text, OID_INT4, true, octet_length)?;
    scalar(registry, "bit_length", text, OID_INT4, true, bit_length)?;
    scalar(
        registry,
        "bit_length",
        &[OID_BYTEA],
        OID_INT4,
        true,
        bit_length_bytea,
    )?;
    scalar(registry, "normalize", text, OID_TEXT, true, normalize)?;
    scalar(
        registry,
        "normalize",
        text_text,
        OID_TEXT,
        true,
        normalize_form,
    )?;
    scalar(
        registry,
        "is_normalized",
        text,
        OID_BOOL,
        true,
        is_normalized,
    )?;
    scalar(
        registry,
        "is_normalized",
        text_text,
        OID_BOOL,
        true,
        is_normalized_form,
    )?;
    scalar(registry, "lower", text, OID_TEXT, true, lower)?;
    scalar(registry, "upper", text, OID_TEXT, true, upper)?;
    scalar(registry, "initcap", text, OID_TEXT, true, initcap)?;
    scalar(registry, "md5", text, OID_TEXT, true, md5)?;
    scalar(
        registry,
        "encode",
        &[OID_BYTEA, OID_TEXT],
        OID_TEXT,
        true,
        encode,
    )?;
    scalar(registry, "decode", text_text, OID_BYTEA, true, decode)?;
    scalar(
        registry,
        "convert_from",
        &[OID_BYTEA, OID_TEXT],
        OID_TEXT,
        true,
        convert_from,
    )?;
    scalar(
        registry,
        "convert_to",
        text_text,
        OID_BYTEA,
        true,
        convert_to,
    )?;
    scalar(
        registry,
        "convert",
        &[OID_BYTEA, OID_TEXT, OID_TEXT],
        OID_BYTEA,
        true,
        convert,
    )?;

    for (name, function) in [
        (
            "text_eq_collate",
            text_eq_collate as crate::function::ScalarFn,
        ),
        ("text_ne_collate", text_ne_collate),
        ("text_lt_collate", text_lt_collate),
        ("text_le_collate", text_le_collate),
        ("text_gt_collate", text_gt_collate),
        ("text_ge_collate", text_ge_collate),
    ] {
        registry.register_builtin(
            name,
            &[OID_TEXT, OID_TEXT, OID_TEXT],
            OID_BOOL,
            crate::function::FunctionKind::Scalar,
            crate::function::Volatility::Immutable,
            true,
            crate::function::Implementation::Scalar(function),
        )?;
    }
    Ok(())
}

/// Extracts a text argument.
fn text_arg(args: &[Datum], index: usize) -> Result<&str, FuncError> {
    match args.get(index) {
        Some(Datum::Text(value)) => Ok(value),
        other => Err(wrong_type("text", other)),
    }
}

/// Extracts a bytea argument.
fn bytea_arg(args: &[Datum], index: usize) -> Result<&[u8], FuncError> {
    match args.get(index) {
        Some(Datum::Bytea(value)) => Ok(value),
        other => Err(wrong_type("bytea", other)),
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

/// Converts a length to the `int4` PostgreSQL returns.
fn count(value: usize) -> Result<Datum, FuncError> {
    i32::try_from(value)
        .map(Datum::Int4)
        .map_err(|_| FuncError::Overflow)
}

/// `length(text)` and `char_length(text)`.
fn length(args: &[Datum]) -> Result<Datum, FuncError> {
    count(encoded_char_length(text_arg(args, 0)?))
}

/// `octet_length(text)`.
fn octet_length(args: &[Datum]) -> Result<Datum, FuncError> {
    count(encoded_octet_length(text_arg(args, 0)?))
}

/// `bit_length(text)`.
fn bit_length(args: &[Datum]) -> Result<Datum, FuncError> {
    let bytes = encoded_octet_length(text_arg(args, 0)?);
    let bits = bytes.checked_mul(8).ok_or(FuncError::Overflow)?;
    i32::try_from(bits)
        .map(Datum::Int4)
        .map_err(|_| FuncError::Overflow)
}

/// `bit_length(bytea)`.
fn bit_length_bytea(args: &[Datum]) -> Result<Datum, FuncError> {
    let bytes = bytea_arg(args, 0)?;
    let bits = bytes.len().checked_mul(8).ok_or(FuncError::Overflow)?;
    i32::try_from(bits)
        .map(Datum::Int4)
        .map_err(|_| FuncError::Overflow)
}

/// Parses a normalization form name, defaulting to NFC.
fn normalization_form(args: &[Datum], index: usize) -> Result<NormalizationForm, FuncError> {
    let Some(form) = args.get(index) else {
        return Ok(NormalizationForm::Nfc);
    };
    let form = match form {
        Datum::Text(form) => form,
        other => return Err(wrong_type("text", Some(other))),
    };
    match form.to_ascii_uppercase().as_str() {
        "NFC" => Ok(NormalizationForm::Nfc),
        "NFD" => Ok(NormalizationForm::Nfd),
        "NFKC" => Ok(NormalizationForm::Nfkc),
        "NFKD" => Ok(NormalizationForm::Nfkd),
        _ => Err(FuncError::InvalidArgument(
            "invalid normalization form".into(),
        )),
    }
}

/// `normalize(text)`.
fn normalize(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    Ok(Datum::Text(encoding_normalize(
        text,
        NormalizationForm::Nfc,
    )))
}

/// `normalize(text, form)`.
fn normalize_form(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let form = normalization_form(args, 1)?;
    Ok(Datum::Text(encoding_normalize(text, form)))
}

/// `is_normalized(text)`.
fn is_normalized(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    Ok(Datum::Bool(encoding_is_normalized(
        text,
        NormalizationForm::Nfc,
    )))
}

/// `is_normalized(text, form)`.
fn is_normalized_form(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let form = normalization_form(args, 1)?;
    Ok(Datum::Bool(encoding_is_normalized(text, form)))
}

/// `lower(text)`.
fn lower(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text(fold_lower(text_arg(args, 0)?)))
}

/// `upper(text)`.
fn upper(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text(fold_upper(text_arg(args, 0)?)))
}

/// `initcap(text)`.
fn initcap(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text(fold_initcap(text_arg(args, 0)?)))
}

/// `md5(text)`.
fn md5(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text(codec::md5_hex(text_arg(args, 0)?)))
}

/// `encode(bytea, format)` with `base64`, `hex` or `escape`.
fn encode(args: &[Datum]) -> Result<Datum, FuncError> {
    let bytes = bytea_arg(args, 0)?;
    let format = text_arg(args, 1)?;
    let encoded = match format.to_ascii_lowercase().as_str() {
        "base64" => codec::base64_encode(bytes),
        "hex" => codec::hex_encode(bytes),
        "escape" => codec::escape_encode(bytes),
        other => {
            return Err(FuncError::InvalidArgument(format!(
                "unrecognized encoding: \"{other}\""
            )));
        }
    };
    Ok(Datum::Text(encoded))
}

/// `decode(text, format)` with `base64`, `hex` or `escape`.
fn decode(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let format = text_arg(args, 1)?;
    let decoded = match format.to_ascii_lowercase().as_str() {
        "base64" => codec::base64_decode(text),
        "hex" => codec::hex_decode(text),
        "escape" => codec::escape_decode(text),
        other => {
            return Err(FuncError::InvalidArgument(format!(
                "unrecognized encoding: \"{other}\""
            )));
        }
    }
    .map_err(FuncError::InvalidArgument)?;
    Ok(Datum::Bytea(decoded))
}

/// Resolves an encoding name.
fn resolve_encoding(name: &str) -> Result<Encoding, FuncError> {
    Encoding::from_name(name).map_err(|error| FuncError::InvalidArgument(error.to_string()))
}

/// `convert_from(bytea, source_encoding)`.
fn convert_from(args: &[Datum]) -> Result<Datum, FuncError> {
    let bytes = bytea_arg(args, 0)?;
    let encoding = resolve_encoding(text_arg(args, 1)?)?;
    let text = convert_to_utf8(bytes, encoding)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    Ok(Datum::Text(text))
}

/// `convert_to(text, destination_encoding)`.
fn convert_to(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let encoding = resolve_encoding(text_arg(args, 1)?)?;
    let bytes = convert_from_utf8(text, encoding)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    Ok(Datum::Bytea(bytes))
}

/// `convert(bytea, source_encoding, destination_encoding)`.
fn convert(args: &[Datum]) -> Result<Datum, FuncError> {
    let bytes = bytea_arg(args, 0)?;
    let source = resolve_encoding(text_arg(args, 1)?)?;
    let destination = resolve_encoding(text_arg(args, 2)?)?;
    let text = convert_to_utf8(bytes, source)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    let bytes = convert_from_utf8(&text, destination)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    Ok(Datum::Bytea(bytes))
}

/// Compares two strings using a named collation and applies `predicate`.
fn collate(args: &[Datum], predicate: fn(Ordering) -> bool) -> Result<Datum, FuncError> {
    let left = text_arg(args, 0)?;
    let right = text_arg(args, 1)?;
    let name = text_arg(args, 2)?;
    let registry = CollationRegistry::new();
    let collation = registry
        .resolve(name)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    Ok(Datum::Bool(predicate(collation.compare(left, right))))
}

/// `text_eq_collate(a, b, collation)`.
fn text_eq_collate(args: &[Datum]) -> Result<Datum, FuncError> {
    collate(args, Ordering::is_eq)
}

/// `text_ne_collate(a, b, collation)`.
fn text_ne_collate(args: &[Datum]) -> Result<Datum, FuncError> {
    collate(args, Ordering::is_ne)
}

/// `text_lt_collate(a, b, collation)`.
fn text_lt_collate(args: &[Datum]) -> Result<Datum, FuncError> {
    collate(args, Ordering::is_lt)
}

/// `text_le_collate(a, b, collation)`.
fn text_le_collate(args: &[Datum]) -> Result<Datum, FuncError> {
    collate(args, Ordering::is_le)
}

/// `text_gt_collate(a, b, collation)`.
fn text_gt_collate(args: &[Datum]) -> Result<Datum, FuncError> {
    collate(args, Ordering::is_gt)
}

/// `text_ge_collate(a, b, collation)`.
fn text_ge_collate(args: &[Datum]) -> Result<Datum, FuncError> {
    collate(args, Ordering::is_ge)
}

/// Matches `text` against a `LIKE` pattern with the given escape character.
///
/// rusty_encoding needs a concrete escape character; with no escape, any
/// character absent from the pattern behaves identically.
pub(crate) fn like_with_escape(
    text: &str,
    pattern: &str,
    escape: Option<char>,
    case_insensitive: bool,
) -> bool {
    let escape = escape.unwrap_or_else(|| unused_character(pattern));
    like_escape(text, pattern, escape, &rusty_encoding::C, case_insensitive)
}

/// Returns a character that does not occur in `pattern`.
fn unused_character(pattern: &str) -> char {
    (0_u32..=0x10ffff)
        .filter_map(char::from_u32)
        .find(|candidate| !pattern.contains(*candidate))
        .unwrap_or('\u{0}')
}
