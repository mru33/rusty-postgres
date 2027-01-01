//! Character-encoding, case-conversion, digest and collation functions.

use std::cmp::Ordering;

use rusty_encoding::{
    CollationRegistry, Encoding, NormalizationForm, case_fold, char_length as encoded_char_length,
    convert as convert_bytes, convert_from_utf8, convert_to_utf8, initcap as fold_initcap,
    is_normalized as encoding_is_normalized, like_escape, lower as fold_lower,
    normalize as encoding_normalize, octet_length as encoded_octet_length,
    to_ascii as encode_to_ascii, upper as fold_upper,
};
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_BYTEA, OID_INT4, OID_INT8, OID_NAME, OID_TEXT};

use crate::codec;
use crate::error::FuncError;
use crate::registry::{Registry, scalar};
use crate::sha2;

/// Registers the encoding-aware text functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    let text = &[OID_TEXT];
    let text_text = &[OID_TEXT, OID_TEXT];

    scalar(registry, "length", text, OID_INT4, true, length)?;
    scalar(registry, "char_length", text, OID_INT4, true, length)?;
    scalar(registry, "character_length", text, OID_INT4, true, length)?;
    scalar(registry, "textlen", text, OID_INT4, true, length)?;
    scalar(registry, "to_ascii", text, OID_TEXT, true, to_ascii)?;
    scalar(
        registry,
        "to_ascii",
        text_text,
        OID_TEXT,
        true,
        to_ascii_encoding_name,
    )?;
    scalar(
        registry,
        "to_ascii",
        &[OID_TEXT, OID_INT4],
        OID_TEXT,
        true,
        to_ascii_encoding_code,
    )?;
    scalar(
        registry,
        "pg_encoding_to_char",
        &[OID_INT4],
        OID_TEXT,
        true,
        pg_encoding_to_char,
    )?;
    scalar(
        registry,
        "pg_char_to_encoding",
        text,
        OID_INT4,
        true,
        pg_char_to_encoding,
    )?;
    scalar(
        registry,
        "pg_client_encoding",
        &[],
        OID_NAME,
        true,
        pg_client_encoding,
    )?;
    scalar(
        registry,
        "pg_encoding_max_length",
        &[OID_INT4],
        OID_INT4,
        true,
        pg_encoding_max_length,
    )?;
    scalar(registry, "octet_length", text, OID_INT4, true, octet_length)?;
    scalar(registry, "bit_length", text, OID_INT4, true, bit_length)?;
    scalar(
        registry,
        "length",
        &[OID_BYTEA],
        OID_INT4,
        true,
        bytea_length,
    )?;
    scalar(
        registry,
        "octet_length",
        &[OID_BYTEA],
        OID_INT4,
        true,
        bytea_length,
    )?;
    scalar(
        registry,
        "substring",
        &[OID_BYTEA, OID_INT4, OID_INT4],
        OID_BYTEA,
        true,
        bytea_substring,
    )?;
    scalar(
        registry,
        "substring",
        &[OID_BYTEA, OID_INT4],
        OID_BYTEA,
        true,
        bytea_substring_from,
    )?;
    scalar(
        registry,
        "substr",
        &[OID_BYTEA, OID_INT4, OID_INT4],
        OID_BYTEA,
        true,
        bytea_substring,
    )?;
    scalar(
        registry,
        "substr",
        &[OID_BYTEA, OID_INT4],
        OID_BYTEA,
        true,
        bytea_substring_from,
    )?;
    scalar(
        registry,
        "position",
        &[OID_BYTEA, OID_BYTEA],
        OID_INT4,
        true,
        bytea_position,
    )?;
    scalar(
        registry,
        "get_byte",
        &[OID_BYTEA, OID_INT4],
        OID_INT4,
        true,
        bytea_get_byte,
    )?;
    scalar(
        registry,
        "set_byte",
        &[OID_BYTEA, OID_INT4, OID_INT4],
        OID_BYTEA,
        true,
        bytea_set_byte,
    )?;
    scalar(
        registry,
        "get_bit",
        &[OID_BYTEA, OID_INT4],
        OID_INT4,
        true,
        bytea_get_bit,
    )?;
    scalar(
        registry,
        "set_bit",
        &[OID_BYTEA, OID_INT4, OID_INT4],
        OID_BYTEA,
        true,
        bytea_set_bit,
    )?;
    scalar(
        registry,
        "getdatabaseencoding",
        &[],
        OID_TEXT,
        true,
        getdatabaseencoding,
    )?;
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
    scalar(registry, "casefold", text, OID_TEXT, true, casefold)?;
    scalar(
        registry,
        "unicode_version",
        &[],
        OID_TEXT,
        true,
        unicode_version,
    )?;
    scalar(
        registry,
        "icu_unicode_version",
        &[],
        OID_TEXT,
        true,
        icu_unicode_version,
    )?;
    scalar(
        registry,
        "unicode_assigned",
        text,
        OID_BOOL,
        true,
        unicode_assigned,
    )?;
    scalar(registry, "md5", text, OID_TEXT, true, md5)?;
    scalar(registry, "sha224", &[OID_BYTEA], OID_BYTEA, true, sha224)?;
    scalar(registry, "sha256", &[OID_BYTEA], OID_BYTEA, true, sha256)?;
    scalar(registry, "sha384", &[OID_BYTEA], OID_BYTEA, true, sha384)?;
    scalar(registry, "sha512", &[OID_BYTEA], OID_BYTEA, true, sha512)?;
    scalar(registry, "crc32", &[OID_BYTEA], OID_INT8, true, crc32)?;
    scalar(registry, "crc32c", &[OID_BYTEA], OID_INT8, true, crc32c)?;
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

    scalar(
        registry,
        "pg_collation_for",
        &[crate::registry::OID_ANY],
        OID_TEXT,
        false,
        pg_collation_for,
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

    for (name, function) in [
        ("utf8_to_koi8r", utf8_to_koi8r as crate::function::ScalarFn),
        ("koi8r_to_utf8", koi8r_to_utf8),
        ("utf8_to_koi8u", utf8_to_koi8u),
        ("koi8u_to_utf8", koi8u_to_utf8),
        ("utf8_to_win", utf8_to_win),
        ("win_to_utf8", win_to_utf8),
        ("iso_to_koi8r", iso_to_koi8r),
        ("koi8r_to_iso", koi8r_to_iso),
        ("iso_to_win1251", iso_to_win1251),
        ("win1251_to_iso", win1251_to_iso),
        ("win1250_to_latin2", win1250_to_latin2),
        ("latin2_to_win1250", latin2_to_win1250),
        ("win1251_to_koi8r", win1251_to_koi8r),
        ("koi8r_to_win1251", koi8r_to_win1251),
        ("iso8859_1_to_utf8", iso8859_1_to_utf8),
        ("utf8_to_iso8859_1", utf8_to_iso8859_1),
        ("iso8859_to_utf8", iso8859_to_utf8),
        ("utf8_to_iso8859", utf8_to_iso8859),
        // UTF8 <-> multibyte
        ("utf8_to_euc_jp", utf8_to_euc_jp),
        ("euc_jp_to_utf8", euc_jp_to_utf8),
        ("utf8_to_sjis", utf8_to_sjis),
        ("sjis_to_utf8", sjis_to_utf8),
        ("utf8_to_big5", utf8_to_big5),
        ("big5_to_utf8", big5_to_utf8),
        ("utf8_to_euc_kr", utf8_to_euc_kr),
        ("euc_kr_to_utf8", euc_kr_to_utf8),
        ("utf8_to_euc_cn", utf8_to_euc_cn),
        ("euc_cn_to_utf8", euc_cn_to_utf8),
        ("utf8_to_euc_tw", utf8_to_euc_tw),
        ("euc_tw_to_utf8", euc_tw_to_utf8),
        ("utf8_to_gbk", utf8_to_gbk),
        ("gbk_to_utf8", gbk_to_utf8),
        ("utf8_to_gb18030", utf8_to_gb18030),
        ("gb18030_to_utf8", gb18030_to_utf8),
        ("utf8_to_johab", utf8_to_johab),
        ("johab_to_utf8", johab_to_utf8),
        ("utf8_to_uhc", utf8_to_uhc),
        ("uhc_to_utf8", uhc_to_utf8),
        ("utf8_to_shift_jis_2004", utf8_to_shift_jis_2004),
        ("shift_jis_2004_to_utf8", shift_jis_2004_to_utf8),
        ("utf8_to_euc_jis_2004", utf8_to_euc_jis_2004),
        ("euc_jis_2004_to_utf8", euc_jis_2004_to_utf8),
        // Cross multibyte
        ("euc_jp_to_sjis", euc_jp_to_sjis),
        ("sjis_to_euc_jp", sjis_to_euc_jp),
        ("euc_tw_to_big5", euc_tw_to_big5),
        ("big5_to_euc_tw", big5_to_euc_tw),
        ("euc_jis_2004_to_shift_jis_2004", euc_jis_2004_to_shift_jis_2004),
        ("shift_jis_2004_to_euc_jis_2004", shift_jis_2004_to_euc_jis_2004),
        // MIC single-byte
        ("latin1_to_mic", latin1_to_mic),
        ("mic_to_latin1", mic_to_latin1),
        ("latin2_to_mic", latin2_to_mic),
        ("mic_to_latin2", mic_to_latin2),
        ("latin3_to_mic", latin3_to_mic),
        ("mic_to_latin3", mic_to_latin3),
        ("latin4_to_mic", latin4_to_mic),
        ("mic_to_latin4", mic_to_latin4),
        ("koi8r_to_mic", koi8r_to_mic),
        ("mic_to_koi8r", mic_to_koi8r),
        ("iso_to_mic", iso_to_mic),
        ("mic_to_iso", mic_to_iso),
        ("win1250_to_mic", win1250_to_mic),
        ("mic_to_win1250", mic_to_win1250),
        ("win1251_to_mic", win1251_to_mic),
        ("mic_to_win1251", mic_to_win1251),
        ("win866_to_mic", win866_to_mic),
        ("mic_to_win866", mic_to_win866),
        ("iso_to_win866", iso_to_win866),
        ("win866_to_iso", win866_to_iso),
        ("koi8r_to_win866", koi8r_to_win866),
        ("win866_to_koi8r", win866_to_koi8r),
        ("win1251_to_win866", win1251_to_win866),
        ("win866_to_win1251", win866_to_win1251),
        // MIC multibyte
        ("euc_jp_to_mic", euc_jp_to_mic),
        ("mic_to_euc_jp", mic_to_euc_jp),
        ("sjis_to_mic", sjis_to_mic),
        ("mic_to_sjis", mic_to_sjis),
        ("euc_kr_to_mic", euc_kr_to_mic),
        ("mic_to_euc_kr", mic_to_euc_kr),
        ("euc_cn_to_mic", euc_cn_to_mic),
        ("mic_to_euc_cn", mic_to_euc_cn),
        ("euc_tw_to_mic", euc_tw_to_mic),
        ("mic_to_euc_tw", mic_to_euc_tw),
        ("big5_to_mic", big5_to_mic),
        ("mic_to_big5", mic_to_big5),
    ] {
        scalar(registry, name, text, OID_TEXT, true, function)?;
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

/// Extracts an `int4` argument.
fn int_arg(args: &[Datum], index: usize) -> Result<i32, FuncError> {
    match args.get(index) {
        Some(Datum::Int4(value)) => Ok(*value),
        other => Err(wrong_type("integer", other)),
    }
}

/// `length(bytea)` and `octet_length(bytea)`.
fn bytea_length(args: &[Datum]) -> Result<Datum, FuncError> {
    count(bytea_arg(args, 0)?.len())
}

/// `substring(bytea, start, length)`.
fn bytea_substring(args: &[Datum]) -> Result<Datum, FuncError> {
    let bytes = bytea_arg(args, 0)?;
    let start = int_arg(args, 1)?;
    let length = int_arg(args, 2)?;
    bytea_substring_impl(bytes, start, Some(length))
}

/// `substring(bytea, start)`.
fn bytea_substring_from(args: &[Datum]) -> Result<Datum, FuncError> {
    let bytes = bytea_arg(args, 0)?;
    let start = int_arg(args, 1)?;
    bytea_substring_impl(bytes, start, None)
}

/// Shared substring logic for `bytea`, matching `bytea_substring`.
fn bytea_substring_impl(bytes: &[u8], start: i32, length: Option<i32>) -> Result<Datum, FuncError> {
    let adjusted_start = start.max(1);
    let adjusted_length = match length {
        None => None,
        Some(length) if length < 0 => {
            return Err(FuncError::Runtime {
                sqlstate: "22011",
                message: "negative substring length not allowed".into(),
            });
        }
        Some(length) => match start.checked_add(length) {
            None => None,
            Some(end) if end < 1 => return Ok(Datum::Bytea(Vec::new())),
            Some(end) => Some(end - adjusted_start),
        },
    };
    let offset = (adjusted_start - 1) as usize;
    if offset >= bytes.len() {
        return Ok(Datum::Bytea(Vec::new()));
    }
    let end = match adjusted_length {
        Some(length) if length >= 0 => offset.saturating_add(length as usize).min(bytes.len()),
        _ => bytes.len(),
    };
    Ok(Datum::Bytea(bytes[offset..end].to_vec()))
}

/// `position(needle in haystack)` for `bytea`.
fn bytea_position(args: &[Datum]) -> Result<Datum, FuncError> {
    let needle = bytea_arg(args, 0)?;
    let haystack = bytea_arg(args, 1)?;
    if needle.is_empty() {
        return Ok(Datum::Int4(1));
    }
    let position = haystack
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|index| index + 1)
        .unwrap_or(0);
    count(position)
}

/// Validates a byte index and reports PostgreSQL's range error.
fn bytea_index(bytes: &[u8], index: i32) -> Result<usize, FuncError> {
    let maximum = bytes.len() as i64 - 1;
    if index < 0 || i64::from(index) > maximum {
        return Err(FuncError::Runtime {
            sqlstate: "2202E",
            message: format!("index {index} out of valid range, 0..{maximum}"),
        });
    }
    Ok(index as usize)
}

/// `get_byte(bytea, index)`.
fn bytea_get_byte(args: &[Datum]) -> Result<Datum, FuncError> {
    let bytes = bytea_arg(args, 0)?;
    let index = bytea_index(bytes, int_arg(args, 1)?)?;
    Ok(Datum::Int4(i32::from(bytes[index])))
}

/// `set_byte(bytea, index, value)`.
fn bytea_set_byte(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut bytes = bytea_arg(args, 0)?.to_vec();
    let index = bytea_index(&bytes, int_arg(args, 1)?)?;
    bytes[index] = int_arg(args, 2)? as u8;
    Ok(Datum::Bytea(bytes))
}

/// Validates a bit index and reports PostgreSQL's range error.
fn bytea_bit_index(bytes: &[u8], index: i32) -> Result<usize, FuncError> {
    let maximum = bytes.len() as i64 * 8 - 1;
    if index < 0 || i64::from(index) > maximum {
        return Err(FuncError::Runtime {
            sqlstate: "2202E",
            message: format!("index {index} out of valid range, 0..{maximum}"),
        });
    }
    Ok(index as usize)
}

/// `get_bit(bytea, index)`.
fn bytea_get_bit(args: &[Datum]) -> Result<Datum, FuncError> {
    let bytes = bytea_arg(args, 0)?;
    let index = bytea_bit_index(bytes, int_arg(args, 1)?)?;
    let value = (bytes[index / 8] >> (index % 8)) & 1;
    Ok(Datum::Int4(i32::from(value)))
}

/// `set_bit(bytea, index, value)`.
fn bytea_set_bit(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut bytes = bytea_arg(args, 0)?.to_vec();
    let index = bytea_bit_index(&bytes, int_arg(args, 1)?)?;
    let value = int_arg(args, 2)?;
    if value != 0 && value != 1 {
        return Err(FuncError::InvalidArgument(
            "new bit must be 0 or 1".to_owned(),
        ));
    }
    let mask = 1u8 << (index % 8);
    if value == 1 {
        bytes[index / 8] |= mask;
    } else {
        bytes[index / 8] &= !mask;
    }
    Ok(Datum::Bytea(bytes))
}

/// `getdatabaseencoding()`.
///
/// The server currently creates UTF-8 databases only, so the answer is
/// constant; a per-database encoding setting would live in the server.
fn getdatabaseencoding(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text("UTF8".to_owned()))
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

/// `pg_collation_for(any)`: the collation of the argument.
///
/// The registry has no per-expression collation metadata; this server's
/// default collation is named `default`, matching
/// [`rusty_encoding::DefaultCollation`].
fn pg_collation_for(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text("default".to_owned()))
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

/// `sha224(bytea)`.
fn sha224(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bytea(sha2::sha224(bytea_arg(args, 0)?).to_vec()))
}

/// `sha256(bytea)`.
fn sha256(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bytea(sha2::sha256(bytea_arg(args, 0)?).to_vec()))
}

/// `sha384(bytea)`.
fn sha384(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bytea(sha2::sha384(bytea_arg(args, 0)?).to_vec()))
}

/// `sha512(bytea)`.
fn sha512(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bytea(sha2::sha512(bytea_arg(args, 0)?).to_vec()))
}

/// Computes a reflected CRC-32 with the given polynomial.
fn crc32_with_polynomial(data: &[u8], polynomial: u32) -> u32 {
    let mut crc: u32 = 0xffff_ffff;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ polynomial;
            } else {
                crc >>= 1;
            }
        }
    }
    crc ^ 0xffff_ffff
}

/// `crc32(bytea)`: CRC-32 (IEEE, reflected polynomial `0xEDB88320`).
fn crc32(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = crc32_with_polynomial(bytea_arg(args, 0)?, 0xedb8_8320);
    Ok(Datum::Int8(i64::from(value)))
}

/// `crc32c(bytea)`: CRC-32C (Castagnoli, reflected polynomial `0x82F63B78`).
fn crc32c(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = crc32_with_polynomial(bytea_arg(args, 0)?, 0x82f6_3b78);
    Ok(Datum::Int8(i64::from(value)))
}

/// Maximum bytes per character for each PostgreSQL encoding number.
const ENCODING_MAX_LENGTH: [i32; 42] = [
    1, // SQL_ASCII
    3, // EUC_JP
    3, // EUC_CN
    3, // EUC_KR
    4, // EUC_TW
    3, // EUC_JIS_2004
    4, // UTF8
    4, // MULE_INTERNAL
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, // LATIN1 .. LATIN10
    1, 1, 1, 1, 1, 1, 1, 1, // WIN1256 .. ISO_8859_5
    1, 1, 1, 1, // ISO_8859_6 .. WIN1250
    1, 1, 1, 1, 1, // WIN1253 .. KOI8U
    2, // SJIS
    2, // BIG5
    2, // GBK
    3, // UHC
    4, // GB18030
    3, // JOHAB
    2, // SHIFT_JIS_2004
];

/// Official PostgreSQL encoding names indexed by encoding number.
const ENCODING_NAMES: [&str; 42] = [
    "SQL_ASCII",
    "EUC_JP",
    "EUC_CN",
    "EUC_KR",
    "EUC_TW",
    "EUC_JIS_2004",
    "UTF8",
    "MULE_INTERNAL",
    "LATIN1",
    "LATIN2",
    "LATIN3",
    "LATIN4",
    "LATIN5",
    "LATIN6",
    "LATIN7",
    "LATIN8",
    "LATIN9",
    "LATIN10",
    "WIN1256",
    "WIN1258",
    "WIN866",
    "WIN874",
    "KOI8R",
    "WIN1251",
    "WIN1252",
    "ISO_8859_5",
    "ISO_8859_6",
    "ISO_8859_7",
    "ISO_8859_8",
    "WIN1250",
    "WIN1253",
    "WIN1254",
    "WIN1255",
    "WIN1257",
    "KOI8U",
    "SJIS",
    "BIG5",
    "GBK",
    "UHC",
    "GB18030",
    "JOHAB",
    "SHIFT_JIS_2004",
];

/// Returns the official name for an encoding number, or an empty string.
fn encoding_name(code: i32) -> &'static str {
    usize::try_from(code)
        .ok()
        .and_then(|index| ENCODING_NAMES.get(index))
        .copied()
        .unwrap_or("")
}

/// Resolves an encoding name the way PostgreSQL's `pg_char_to_encoding` does.
fn char_to_encoding(name: &str) -> i32 {
    let normalized: String = name
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .map(|character| character.to_ascii_lowercase())
        .collect();
    if normalized.is_empty() {
        return -1;
    }
    match normalized.as_str() {
        "abc" | "tcvn" | "tcvn5712" | "vscii" | "win1258" | "windows1258" => 19,
        "alt" | "win866" | "windows866" => 20,
        "big5" | "win950" | "windows950" => 36,
        "euccn" => 2,
        "eucjis2004" => 5,
        "eucjp" => 1,
        "euckr" => 3,
        "euctw" => 4,
        "gb18030" => 39,
        "gbk" | "win936" | "windows936" => 37,
        "iso88591" | "latin1" => 8,
        "iso885910" | "latin6" => 13,
        "iso885913" | "latin7" => 14,
        "iso885914" | "latin8" => 15,
        "iso885915" | "latin9" => 16,
        "iso885916" | "latin10" => 17,
        "iso88592" | "latin2" => 9,
        "iso88593" | "latin3" => 10,
        "iso88594" | "latin4" => 11,
        "iso88595" => 25,
        "iso88596" => 26,
        "iso88597" => 27,
        "iso88598" => 28,
        "iso88599" | "latin5" => 12,
        "johab" => 40,
        "koi8" | "koi8r" => 22,
        "koi8u" => 34,
        "mskanji" | "shiftjis" | "sjis" | "win932" | "windows932" => 35,
        "muleinternal" => 7,
        "shiftjis2004" => 41,
        "sqlascii" => 0,
        "uhc" | "win949" | "windows949" => 38,
        "unicode" | "utf8" => 6,
        "win" | "win1251" | "windows1251" => 23,
        "win1250" | "windows1250" => 29,
        "win1252" | "windows1252" => 24,
        "win1253" | "windows1253" => 30,
        "win1254" | "windows1254" => 31,
        "win1255" | "windows1255" => 32,
        "win1256" | "windows1256" => 18,
        "win1257" | "windows1257" => 33,
        "win874" | "windows874" => 21,
        _ => -1,
    }
}

/// `pg_encoding_to_char(encoding int4)`.
fn pg_encoding_to_char(args: &[Datum]) -> Result<Datum, FuncError> {
    let code = int_arg(args, 0)?;
    Ok(Datum::Text(encoding_name(code).to_owned()))
}

/// `pg_char_to_encoding(encoding text)`.
fn pg_char_to_encoding(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(char_to_encoding(text_arg(args, 0)?)))
}

/// `pg_client_encoding()`: the client encoding name.
///
/// This server always uses UTF-8, so the result is `UTF8`; the return type is
/// `name`, matching PostgreSQL.
fn pg_client_encoding(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text("UTF8".to_owned()))
}

/// `pg_encoding_max_length(encoding int4)`.
///
/// Returns the maximum bytes per character for a valid PostgreSQL encoding
/// number, or `NULL` for an invalid encoding, matching PostgreSQL.
fn pg_encoding_max_length(args: &[Datum]) -> Result<Datum, FuncError> {
    let code = int_arg(args, 0)?;
    let length = usize::try_from(code)
        .ok()
        .and_then(|index| ENCODING_MAX_LENGTH.get(index))
        .copied();
    Ok(length.map_or(Datum::Null, Datum::Int4))
}

/// `casefold(text)`: full Unicode case folding.
fn casefold(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text(case_fold(text_arg(args, 0)?)))
}

/// `unicode_version()`: Unicode version used by this build.
///
/// Matches the Unicode version PostgreSQL 18 reports.
fn unicode_version(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text("16.0".to_owned()))
}

/// `icu_unicode_version()`.
///
/// This build does not link ICU, so PostgreSQL's behavior is to return `NULL`.
fn icu_unicode_version(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

/// `unicode_assigned(text)`: whether every character is an assigned Unicode
/// code point.
///
/// Rust's standard library does not expose the general category property.
/// Assigned characters are approximated with the available `char` predicates
/// plus the common combining-mark, format, variation-selector and private-use
/// ranges; unassigned holes such as U+0378 are reported as unassigned.
fn unicode_assigned(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    Ok(Datum::Bool(text.chars().all(is_assigned_char)))
}

/// Approximation of "Unicode general category is not `Cn`".
fn is_assigned_char(character: char) -> bool {
    if character.is_alphanumeric()
        || character.is_whitespace()
        || character.is_control()
        || character.is_ascii_punctuation()
    {
        return true;
    }
    matches!(
        character as u32,
        0x0300..=0x036f // Combining Diacritical Marks
            | 0x1ab0..=0x1aff // Combining Diacritical Marks Extended
            | 0x1dc0..=0x1dff // Combining Diacritical Marks Supplement
            | 0x2000..=0x2bff // punctuation, currency symbols, arrows, math symbols
            | 0x3000..=0x303f // CJK punctuation
            | 0xe000..=0xf8ff // private use area
            | 0xfe00..=0xfe0f // variation selectors
            | 0xfe20..=0xfe2f // combining half marks
            | 0xfe30..=0xfe4f // CJK compatibility forms
            | 0xfeff
            | 0xff00..=0xffef // halfwidth and fullwidth forms
            | 0xf0000..=0xffffd // supplementary private use areas
            | 0x100000..=0x10fffd
    )
}

/// `to_ascii(text)`: approximate the database encoding (UTF-8) conversion.
fn to_ascii(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let converted = encode_to_ascii(text, Encoding::Utf8)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    Ok(Datum::Text(converted))
}

/// `to_ascii(text, encoding name)`.
fn to_ascii_encoding_name(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let name = text_arg(args, 1)?;
    let encoding = Encoding::from_name(name)
        .map_err(|_| FuncError::InvalidArgument(format!("{name} is not a valid encoding name")))?;
    let converted = encode_to_ascii(text, encoding)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    Ok(Datum::Text(converted))
}

/// `to_ascii(text, encoding integer)`.
fn to_ascii_encoding_code(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let code = int_arg(args, 1)?;
    let name = encoding_name(code);
    if name.is_empty() {
        return Err(FuncError::InvalidArgument(format!(
            "{code} is not a valid encoding code"
        )));
    }
    let encoding = Encoding::from_name(name).map_err(|_| {
        FuncError::InvalidArgument(format!(
            "encoding conversion from {name} to ASCII not supported"
        ))
    })?;
    let converted = encode_to_ascii(text, encoding)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    Ok(Datum::Text(converted))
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
        "base64" => codec::base64_decode(text).map_err(FuncError::InvalidArgument)?,
        "hex" => codec::hex_decode(text).map_err(FuncError::InvalidArgument)?,
        "escape" => codec::escape_decode(text).map_err(|_| {
            FuncError::InvalidTextRepresentation("invalid input syntax for type bytea".into())
        })?,
        other => {
            return Err(FuncError::InvalidArgument(format!(
                "unrecognized encoding: \"{other}\""
            )));
        }
    };
    Ok(Datum::Bytea(decoded))
}

/// Resolves an encoding name.
fn resolve_encoding(name: &str, kind: &str) -> Result<Encoding, FuncError> {
    Encoding::from_name(name).map_err(|_| {
        FuncError::InvalidArgument(format!("invalid {kind} encoding name \"{name}\""))
    })
}

/// `convert_from(bytea, source_encoding)`.
fn convert_from(args: &[Datum]) -> Result<Datum, FuncError> {
    let bytes = bytea_arg(args, 0)?;
    let encoding = resolve_encoding(text_arg(args, 1)?, "source")?;
    let text = convert_to_utf8(bytes, encoding)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    Ok(Datum::Text(text))
}

/// `convert_to(text, destination_encoding)`.
fn convert_to(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let encoding = resolve_encoding(text_arg(args, 1)?, "destination")?;
    let bytes = convert_from_utf8(text, encoding)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    Ok(Datum::Bytea(bytes))
}

/// `convert(bytea, source_encoding, destination_encoding)`.
fn convert(args: &[Datum]) -> Result<Datum, FuncError> {
    let bytes = bytea_arg(args, 0)?;
    let source = resolve_encoding(text_arg(args, 1)?, "source")?;
    let destination = resolve_encoding(text_arg(args, 2)?, "destination")?;
    let text = convert_to_utf8(bytes, source)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    let bytes = convert_from_utf8(&text, destination)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    Ok(Datum::Bytea(bytes))
}

/// Converts a text argument from one encoding to another.
///
/// A `text` datum is a Rust string and therefore valid UTF-8. When the source
/// is UTF8, the input is the actual Unicode text and the result of encoding
/// into a single-byte destination is represented with one Latin-1 character
/// per output byte (`byte as char`), so arbitrary single-byte encodings can
/// round-trip through `text`. When the destination is UTF8, the input is
/// decoded from that same byte-preserving representation and returned as real
/// UTF-8 text. Conversions between two non-UTF8 encodings treat both sides in
/// the byte-preserving representation.
fn convert_text_value(from: Encoding, to: Encoding, text: &str) -> Result<Datum, FuncError> {
    let converted = if from == Encoding::Utf8 {
        let bytes = convert_from_utf8(text, to)
            .map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
        bytes_to_text(&bytes)
    } else if to == Encoding::Utf8 {
        let bytes = text_to_bytes(text)?;
        convert_to_utf8(&bytes, from)
            .map_err(|error| FuncError::InvalidArgument(error.to_string()))?
    } else {
        let bytes = text_to_bytes(text)?;
        let converted = convert_bytes(&bytes, from, to)
            .map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
        bytes_to_text(&converted)
    };
    Ok(Datum::Text(converted))
}

/// Views each byte as the Latin-1 character with the same code point.
fn bytes_to_text(bytes: &[u8]) -> String {
    bytes.iter().map(|&byte| char::from(byte)).collect()
}

/// Recovers the bytes of a Latin-1 byte-preserving text value.
fn text_to_bytes(text: &str) -> Result<Vec<u8>, FuncError> {
    text.chars()
        .map(|character| {
            u8::try_from(character as u32).map_err(|_| {
                FuncError::InvalidArgument(format!(
                    "character {character:?} is not a single-byte character"
                ))
            })
        })
        .collect()
}

/// Defines one `(text) -> text` encoding conversion function.
macro_rules! define_text_conversion {
    ($name:ident, $from:expr, $to:expr) => {
        fn $name(args: &[Datum]) -> Result<Datum, FuncError> {
            convert_text_value($from, $to, text_arg(args, 0)?)
        }
    };
}

define_text_conversion!(utf8_to_koi8r, Encoding::Utf8, Encoding::Koi8R);
define_text_conversion!(koi8r_to_utf8, Encoding::Koi8R, Encoding::Utf8);
define_text_conversion!(utf8_to_koi8u, Encoding::Utf8, Encoding::Koi8U);
define_text_conversion!(koi8u_to_utf8, Encoding::Koi8U, Encoding::Utf8);
// PostgreSQL's `utf8_to_win`/`win_to_utf8` are shared dispatchers for the
// Windows code pages. With a single-argument text signature we use WIN1251.
define_text_conversion!(utf8_to_win, Encoding::Utf8, Encoding::Win1251);
define_text_conversion!(win_to_utf8, Encoding::Win1251, Encoding::Utf8);
define_text_conversion!(iso_to_koi8r, Encoding::Iso88595, Encoding::Koi8R);
define_text_conversion!(koi8r_to_iso, Encoding::Koi8R, Encoding::Iso88595);
define_text_conversion!(iso_to_win1251, Encoding::Iso88595, Encoding::Win1251);
define_text_conversion!(win1251_to_iso, Encoding::Win1251, Encoding::Iso88595);
define_text_conversion!(win1250_to_latin2, Encoding::Win1250, Encoding::Latin2);
define_text_conversion!(latin2_to_win1250, Encoding::Latin2, Encoding::Win1250);
define_text_conversion!(win1251_to_koi8r, Encoding::Win1251, Encoding::Koi8R);
define_text_conversion!(koi8r_to_win1251, Encoding::Koi8R, Encoding::Win1251);
define_text_conversion!(iso8859_1_to_utf8, Encoding::Latin1, Encoding::Utf8);
define_text_conversion!(utf8_to_iso8859_1, Encoding::Utf8, Encoding::Latin1);
// Generic ISO8859 (LATIN1) aliases as in PostgreSQL
define_text_conversion!(iso8859_to_utf8, Encoding::Latin1, Encoding::Utf8);
define_text_conversion!(utf8_to_iso8859, Encoding::Utf8, Encoding::Latin1);

// UTF8 <-> multibyte
define_text_conversion!(utf8_to_euc_jp, Encoding::Utf8, Encoding::EucJp);
define_text_conversion!(euc_jp_to_utf8, Encoding::EucJp, Encoding::Utf8);
define_text_conversion!(utf8_to_sjis, Encoding::Utf8, Encoding::ShiftJis);
define_text_conversion!(sjis_to_utf8, Encoding::ShiftJis, Encoding::Utf8);
define_text_conversion!(utf8_to_big5, Encoding::Utf8, Encoding::Big5);
define_text_conversion!(big5_to_utf8, Encoding::Big5, Encoding::Utf8);
define_text_conversion!(utf8_to_euc_kr, Encoding::Utf8, Encoding::EucKr);
define_text_conversion!(euc_kr_to_utf8, Encoding::EucKr, Encoding::Utf8);
define_text_conversion!(utf8_to_euc_cn, Encoding::Utf8, Encoding::EucCn);
define_text_conversion!(euc_cn_to_utf8, Encoding::EucCn, Encoding::Utf8);
define_text_conversion!(utf8_to_euc_tw, Encoding::Utf8, Encoding::EucTw);
define_text_conversion!(euc_tw_to_utf8, Encoding::EucTw, Encoding::Utf8);
define_text_conversion!(utf8_to_gbk, Encoding::Utf8, Encoding::Gbk);
define_text_conversion!(gbk_to_utf8, Encoding::Gbk, Encoding::Utf8);
define_text_conversion!(utf8_to_gb18030, Encoding::Utf8, Encoding::Gb18030);
define_text_conversion!(gb18030_to_utf8, Encoding::Gb18030, Encoding::Utf8);
define_text_conversion!(utf8_to_johab, Encoding::Utf8, Encoding::Johab);
define_text_conversion!(johab_to_utf8, Encoding::Johab, Encoding::Utf8);
define_text_conversion!(utf8_to_uhc, Encoding::Utf8, Encoding::Uhc);
define_text_conversion!(uhc_to_utf8, Encoding::Uhc, Encoding::Utf8);
define_text_conversion!(utf8_to_shift_jis_2004, Encoding::Utf8, Encoding::ShiftJis2004);
define_text_conversion!(shift_jis_2004_to_utf8, Encoding::ShiftJis2004, Encoding::Utf8);
define_text_conversion!(utf8_to_euc_jis_2004, Encoding::Utf8, Encoding::EucJis2004);
define_text_conversion!(euc_jis_2004_to_utf8, Encoding::EucJis2004, Encoding::Utf8);

// Cross multibyte
define_text_conversion!(euc_jp_to_sjis, Encoding::EucJp, Encoding::ShiftJis);
define_text_conversion!(sjis_to_euc_jp, Encoding::ShiftJis, Encoding::EucJp);
define_text_conversion!(euc_tw_to_big5, Encoding::EucTw, Encoding::Big5);
define_text_conversion!(big5_to_euc_tw, Encoding::Big5, Encoding::EucTw);
define_text_conversion!(euc_jis_2004_to_shift_jis_2004, Encoding::EucJis2004, Encoding::ShiftJis2004);
define_text_conversion!(shift_jis_2004_to_euc_jis_2004, Encoding::ShiftJis2004, Encoding::EucJis2004);

// MIC conversions (single-byte)
define_text_conversion!(latin1_to_mic, Encoding::Latin1, Encoding::MuleInternal);
define_text_conversion!(mic_to_latin1, Encoding::MuleInternal, Encoding::Latin1);
define_text_conversion!(latin2_to_mic, Encoding::Latin2, Encoding::MuleInternal);
define_text_conversion!(mic_to_latin2, Encoding::MuleInternal, Encoding::Latin2);
define_text_conversion!(latin3_to_mic, Encoding::Iso88593, Encoding::MuleInternal);
define_text_conversion!(mic_to_latin3, Encoding::MuleInternal, Encoding::Iso88593);
define_text_conversion!(latin4_to_mic, Encoding::Iso88594, Encoding::MuleInternal);
define_text_conversion!(mic_to_latin4, Encoding::MuleInternal, Encoding::Iso88594);
define_text_conversion!(koi8r_to_mic, Encoding::Koi8R, Encoding::MuleInternal);
define_text_conversion!(mic_to_koi8r, Encoding::MuleInternal, Encoding::Koi8R);
define_text_conversion!(iso_to_mic, Encoding::Iso88595, Encoding::MuleInternal);
define_text_conversion!(mic_to_iso, Encoding::MuleInternal, Encoding::Iso88595);
define_text_conversion!(win1250_to_mic, Encoding::Win1250, Encoding::MuleInternal);
define_text_conversion!(mic_to_win1250, Encoding::MuleInternal, Encoding::Win1250);
define_text_conversion!(win1251_to_mic, Encoding::Win1251, Encoding::MuleInternal);
define_text_conversion!(mic_to_win1251, Encoding::MuleInternal, Encoding::Win1251);
define_text_conversion!(win866_to_mic, Encoding::Win866, Encoding::MuleInternal);
define_text_conversion!(mic_to_win866, Encoding::MuleInternal, Encoding::Win866);
define_text_conversion!(iso_to_win866, Encoding::Iso88595, Encoding::Win866);
define_text_conversion!(win866_to_iso, Encoding::Win866, Encoding::Iso88595);
define_text_conversion!(koi8r_to_win866, Encoding::Koi8R, Encoding::Win866);
define_text_conversion!(win866_to_koi8r, Encoding::Win866, Encoding::Koi8R);
define_text_conversion!(win1251_to_win866, Encoding::Win1251, Encoding::Win866);
define_text_conversion!(win866_to_win1251, Encoding::Win866, Encoding::Win1251);

// MIC conversions (multibyte) - via UTF8 bridge
define_text_conversion!(euc_jp_to_mic, Encoding::EucJp, Encoding::MuleInternal);
define_text_conversion!(mic_to_euc_jp, Encoding::MuleInternal, Encoding::EucJp);
define_text_conversion!(sjis_to_mic, Encoding::ShiftJis, Encoding::MuleInternal);
define_text_conversion!(mic_to_sjis, Encoding::MuleInternal, Encoding::ShiftJis);
define_text_conversion!(euc_kr_to_mic, Encoding::EucKr, Encoding::MuleInternal);
define_text_conversion!(mic_to_euc_kr, Encoding::MuleInternal, Encoding::EucKr);
define_text_conversion!(euc_cn_to_mic, Encoding::EucCn, Encoding::MuleInternal);
define_text_conversion!(mic_to_euc_cn, Encoding::MuleInternal, Encoding::EucCn);
define_text_conversion!(euc_tw_to_mic, Encoding::EucTw, Encoding::MuleInternal);
define_text_conversion!(mic_to_euc_tw, Encoding::MuleInternal, Encoding::EucTw);
define_text_conversion!(big5_to_mic, Encoding::Big5, Encoding::MuleInternal);
define_text_conversion!(mic_to_big5, Encoding::MuleInternal, Encoding::Big5);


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

#[cfg(test)]
mod tests {
    use rusty_types::datum::Datum;

    use super::decode;

    #[test]
    fn decode_escape_invalid_input_reports_22p02() {
        let err = decode(&[
            Datum::Text("abc\\1".into()),
            Datum::Text("escape".into()),
        ])
        .expect_err("invalid escape");
        assert_eq!(err.sqlstate(), "22P02");
        assert_eq!(err.to_string(), "invalid input syntax for type bytea");
    }

    #[test]
    fn decode_escape_trailing_backslash_reports_22p02() {
        let err = decode(&[
            Datum::Text("abc\\".into()),
            Datum::Text("escape".into()),
        ])
        .expect_err("trailing backslash");
        assert_eq!(err.sqlstate(), "22P02");
        assert_eq!(err.to_string(), "invalid input syntax for type bytea");
    }
}
