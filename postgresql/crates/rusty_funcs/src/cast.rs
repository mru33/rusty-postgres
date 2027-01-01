//! Explicit casts between the core [`Datum`] types.

use rusty_types::TypeError;
use rusty_types::bitstring::BitString;
use rusty_types::catalog::{PgLsn, Xid8};
use rusty_types::datetime::{Date, Interval, Time, TimeTz, Timestamp, TimestampTz};
use rusty_types::datum::Datum;
use rusty_types::json::JsonValue;
use rusty_types::money::Money;
use rusty_types::network::{Cidr, Inet, MacAddr, MacAddr8};
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BIT, OID_BOOL, OID_BPCHAR, OID_BYTEA, OID_CHAR, OID_CIDR, OID_CSTRING, OID_DATE,
    OID_DATEMULTIRANGE, OID_DATERANGE, OID_EVENT_TRIGGER, OID_FDW_HANDLER, OID_FLOAT4, OID_FLOAT8,
    OID_INDEX_AM_HANDLER, OID_INET, OID_INT2, OID_INT4, OID_INT4MULTIRANGE, OID_INT4RANGE,
    OID_INT8, OID_INT8MULTIRANGE, OID_INT8RANGE, OID_INTERNAL, OID_INTERVAL, OID_JSON, OID_JSONB,
    OID_JSONPATH, OID_LANGUAGE_HANDLER, OID_MACADDR, OID_MACADDR8, OID_MONEY, OID_NAME,
    OID_NUMERIC, OID_NUMMULTIRANGE, OID_NUMRANGE, OID_OID, OID_PG_DDL_COMMAND, OID_PG_DEPENDENCIES,
    OID_PG_LSN, OID_PG_MCV_LIST, OID_PG_NDISTINCT, OID_PG_NODE_TREE, OID_PG_SNAPSHOT, OID_REGCLASS,
    OID_REGCOLLATION, OID_REGCONFIG, OID_REGDICTIONARY, OID_REGNAMESPACE, OID_REGOPER,
    OID_REGOPERATOR, OID_REGPROC, OID_REGPROCEDURE, OID_REGROLE, OID_REGTYPE,
    OID_TABLE_AM_HANDLER, OID_TEXT, OID_TIME, OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_TIMETZ,
    OID_TRIGGER, OID_TSM_HANDLER, OID_TSMULTIRANGE, OID_TSQUERY, OID_TSRANGE, OID_TSVECTOR,
    OID_TXID_SNAPSHOT, OID_UNKNOWN, OID_UUID, OID_VARBIT, OID_VARCHAR, OID_VOID, OID_XID8, OID_XML,
};
use rusty_types::tsquery::TsQuery;
use rusty_types::tsvector::TsVector;
use rusty_types::uuid::Uuid;
use rusty_types::xml::Xml;

use crate::error::FuncError;
use crate::oid_names::OID_TEXT_ARRAY;
use crate::registry::OID_ANY;
use crate::type_name;

/// Microseconds in one day, as stored by [`Timestamp`].
const MICROS_PER_DAY: i64 = 86_400_000_000;

/// Converts `value` to the type identified by `target_oid`.
///
/// `NULL` stays `NULL` whatever the target type. Supported conversions
/// mirror PostgreSQL's explicit cast graph for the core types:
///
/// * any type to `text` (using its output format);
/// * `int2`/`int4`/`int8` widening and narrowing (range checked), integer to
///   and from `numeric` and floating point, and `bool` (0/1);
/// * `text` to every type through its input parser;
/// * `date` to `timestamp`/`timestamptz`, `timestamp` to `date`/`time`, and
///   `timestamp` to and from `timestamptz`.
///
/// # Errors
///
/// Returns [`FuncError::UndefinedCast`] when no conversion exists,
/// [`FuncError::Overflow`] when the value does not fit the target type, and
/// [`FuncError::InvalidArgument`] when the text or value is malformed.
pub fn cast(value: &Datum, target_oid: u32) -> Result<Datum, FuncError> {
    if target_oid == OID_ANY || value.type_oid() == target_oid {
        return Ok(value.clone());
    }
    if value.is_null() {
        if let Ok(definition) = crate::hooks::resolve_enum(&Datum::Oid(target_oid)) {
            return Ok(Datum::Enum {
                oid: definition.oid,
                label: String::new(),
            });
        }
        return Ok(Datum::Null);
    }
    match target_oid {
        OID_TEXT => to_text(value),
        OID_NAME => to_name(value),
        OID_BPCHAR | OID_VARCHAR => to_bpchar(value),
        OID_CHAR => to_char_value(value),
        OID_OID => to_oid(value),
        OID_REGCLASS
        | OID_REGTYPE
        | OID_REGPROC
        | OID_REGPROCEDURE
        | OID_REGOPER
        | OID_REGOPERATOR
        | OID_REGCONFIG
        | OID_REGDICTIONARY
        | OID_REGCOLLATION
        | OID_REGNAMESPACE
        | OID_REGROLE => to_reg_oid(value, target_oid),
        OID_BOOL => to_bool(value),
        OID_INT2 => to_integer(value, OID_INT2, i128::from(i16::MIN), i128::from(i16::MAX)),
        OID_INT4 => to_integer(value, OID_INT4, i128::from(i32::MIN), i128::from(i32::MAX)),
        OID_INT8 => to_integer(value, OID_INT8, i128::from(i64::MIN), i128::from(i64::MAX)),
        OID_NUMERIC => to_numeric(value),
        OID_FLOAT4 => to_float4(value),
        OID_FLOAT8 => to_float8(value),
        OID_DATE => to_date(value),
        OID_TIME => to_time(value),
        OID_TIMETZ => to_timetz(value),
        OID_TIMESTAMP => to_timestamp(value),
        OID_TIMESTAMPTZ => to_timestamptz(value),
        OID_INTERVAL => to_interval(value),
        OID_JSON | OID_JSONB => to_json(value, target_oid),
        OID_JSONPATH => to_jsonpath(value),
        OID_BYTEA => to_bytea(value),
        OID_TEXT_ARRAY => to_text_array(value),
        target if rusty_types::typeio::array_element_oid(target).is_some() => {
            to_array(value, target)
        }
        OID_PG_LSN => to_pg_lsn(value),
        OID_XID8 => to_xid8(value),
        OID_UUID => to_uuid(value),
        OID_INET => to_inet(value),
        OID_CIDR => to_cidr(value),
        OID_MACADDR => to_macaddr(value),
        OID_MACADDR8 => to_macaddr8(value),
        OID_BIT | OID_VARBIT => to_bit(value, target_oid),
        OID_MONEY => to_money(value),
        OID_INT4RANGE
        | OID_INT8RANGE
        | OID_NUMRANGE
        | OID_DATERANGE
        | OID_TSRANGE
        | rusty_types::oid::OID_TSTZRANGE => to_range(value, target_oid),
        OID_INT4MULTIRANGE
        | OID_INT8MULTIRANGE
        | OID_NUMMULTIRANGE
        | OID_DATEMULTIRANGE
        | OID_TSMULTIRANGE => to_range(value, target_oid),
        OID_TSVECTOR => to_tsvector(value),
        OID_TSQUERY => to_tsquery(value),
        OID_XML => to_xml(value),
        OID_CSTRING
        | OID_UNKNOWN
        | OID_VOID
        | OID_INTERNAL
        | OID_TRIGGER
        | OID_EVENT_TRIGGER
        | OID_LANGUAGE_HANDLER
        | OID_FDW_HANDLER
        | OID_INDEX_AM_HANDLER
        | OID_TABLE_AM_HANDLER
        | OID_TSM_HANDLER
        | OID_PG_DDL_COMMAND
        | OID_PG_NODE_TREE
        | OID_PG_NDISTINCT
        | OID_PG_DEPENDENCIES
        | OID_PG_MCV_LIST
        | OID_PG_SNAPSHOT
        | OID_TXID_SNAPSHOT => Ok(match value {
            Datum::Text(_) | Datum::Null | Datum::Bytea(_) => value.clone(),
            other => Datum::Text(other.to_string()),
        }),
        _ => {
            if let Ok(definition) = crate::hooks::resolve_enum(&Datum::Oid(target_oid)) {
                let label = match value {
                    Datum::Enum { label, .. } | Datum::Text(label) => label.as_str(),
                    other => return Err(undefined_cast(other, target_oid)),
                };
                definition
                    .validate_label(label)
                    .map_err(|error| FuncError::InvalidTextRepresentation(error.to_string()))?;
                return Ok(Datum::Enum {
                    oid: definition.oid,
                    label: label.to_owned(),
                });
            }
            Err(undefined_cast(value, target_oid))
        }
    }
}

/// Builds the standard no-cast error.
fn undefined_cast(value: &Datum, target: u32) -> FuncError {
    FuncError::UndefinedCast {
        source: value.type_oid(),
        target,
    }
}

/// Renders any value as text using its output format.
fn to_text(value: &Datum) -> Result<Datum, FuncError> {
    Ok(Datum::Text(value.to_string()))
}

/// Parses or converts a value to `boolean`.
fn to_bool(value: &Datum) -> Result<Datum, FuncError> {
    match value {
        Datum::Bool(value) => Ok(Datum::Bool(*value)),
        Datum::Int2(value) => Ok(Datum::Bool(*value != 0)),
        Datum::Int4(value) => Ok(Datum::Bool(*value != 0)),
        Datum::Int8(value) => Ok(Datum::Bool(*value != 0)),
        Datum::Float4(value) => Ok(Datum::Bool(*value != 0.0)),
        Datum::Float8(value) => Ok(Datum::Bool(*value != 0.0)),
        Datum::Numeric(value) => Ok(Datum::Bool(!value.is_zero())),
        Datum::Text(text) => parse_bool(text)
            .map(Datum::Bool)
            .ok_or_else(|| invalid_text("boolean", text)),
        other => Err(undefined_cast(other, OID_BOOL)),
    }
}

/// Renders a value as `name` (a text-like type truncated to 63 bytes at a
/// character boundary, as PostgreSQL stores it).
fn to_name(value: &Datum) -> Result<Datum, FuncError> {
    let text = match value {
        Datum::Text(text) => text.clone(),
        other => other.to_string(),
    };
    // A name holds at most 63 bytes; truncate on a character boundary.
    let mut end = text.len().min(63);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    Ok(Datum::Text(text[..end].to_owned()))
}

/// Converts `value` to `target_oid` and applies `typmod` with explicit-cast
/// semantics.
///
/// A negative `typmod` means there is no type modifier. `bpchar(n)` is padded
/// (or truncated) to `n` characters and `varchar(n)` is truncated to `n`
/// characters.
///
/// # Errors
///
/// Returns the same errors as [`cast`], or an invalid-typmod error when the
/// modifier is not valid for the target type.
pub fn cast_with_typmod(
    value: &Datum,
    target_oid: u32,
    typmod: i32,
) -> Result<Datum, FuncError> {
    let cast_value = cast(value, target_oid)?;
    if typmod < 0 || cast_value.is_null() {
        return Ok(cast_value);
    }
    rusty_types::typeio::TypeIo::coerce_typmod(target_oid, cast_value, Some(typmod)).map_err(
        |error| FuncError::Runtime {
            sqlstate: error.sqlstate(),
            message: error.message().to_owned(),
        },
    )
}

/// Renders a value as `bpchar`/`varchar` (represented by [`Datum::Text`]).
fn to_bpchar(value: &Datum) -> Result<Datum, FuncError> {
    match value {
        Datum::Text(text) => Ok(Datum::Text(text.clone())),
        other => Ok(Datum::Text(other.to_string())),
    }
}

/// Renders a value as `"char"` (a one-byte value represented by
/// [`Datum::Text`]).
fn to_char_value(value: &Datum) -> Result<Datum, FuncError> {
    let text = match value {
        Datum::Text(text) => text.clone(),
        other => other.to_string(),
    };
    Ok(Datum::Text(
        text.chars()
            .next()
            .map(|character| character.to_string())
            .unwrap_or_default(),
    ))
}

/// Parses or converts a value to `oid` (an unsigned 32-bit object identifier).
fn to_oid(value: &Datum) -> Result<Datum, FuncError> {
    let parsed: i128 = match value {
        Datum::Oid(value) => i128::from(*value),
        Datum::Int2(value) => i128::from(*value),
        Datum::Int4(value) => i128::from(*value),
        Datum::Int8(value) => i128::from(*value),
        Datum::Float4(value) => round_float(f64::from(*value)).map_err(map_oid_overflow)?,
        Datum::Float8(value) => round_float(*value).map_err(map_oid_overflow)?,
        Datum::Numeric(value) => round_numeric(value).map_err(map_oid_overflow)?,
        Datum::Bool(value) => i128::from(*value),
        Datum::Text(text) => {
            let trimmed = text.trim();
            match trimmed.parse::<i128>() {
                Ok(parsed) => parsed,
                Err(_) => {
                    // PostgreSQL accepts unsigned 32-bit input for oid.
                    match trimmed.parse::<u32>() {
                        Ok(parsed) => i128::from(parsed),
                        Err(_) => {
                            let digits = trimmed
                                .strip_prefix('+')
                                .or_else(|| trimmed.strip_prefix('-'))
                                .unwrap_or(trimmed);
                            if !digits.is_empty()
                                && digits.bytes().all(|b| b.is_ascii_digit())
                            {
                                return Err(oid_out_of_range());
                            }
                            return Err(invalid_text("oid", text));
                        }
                    }
                }
            }
        }
        other => return Err(undefined_cast(other, OID_OID)),
    };
    if !(0..=i128::from(u32::MAX)).contains(&parsed) {
        return Err(oid_out_of_range());
    }
    Ok(Datum::Oid(parsed as u32))
}

/// Returns PostgreSQL's OID out-of-range error.
fn oid_out_of_range() -> FuncError {
    FuncError::OutOfRange("oid out of range".into())
}

/// Maps generic numeric overflow to OID out-of-range.
fn map_oid_overflow(err: FuncError) -> FuncError {
    match err {
        FuncError::Overflow => oid_out_of_range(),
        other => other,
    }
}

/// Converts a value to one of the `reg*` object-reference types.
///
/// Text is first matched against the live catalog (for `regclass`) or the
/// registry's well-known catalog names (for example `pg_class` for `regclass`
/// and `public` for `regnamespace`) and then parsed as an OID. Unknown
/// relation names report SQLSTATE `42P01`, matching PostgreSQL. Other values go
/// through the `oid` conversion.
fn to_reg_oid(value: &Datum, target: u32) -> Result<Datum, FuncError> {
    if let Datum::Text(text) = value {
        let trimmed = text.trim();
        if target == OID_REGCLASS {
            if let Some(oid) = crate::typeinfo::resolve_relation_name(trimmed) {
                return Ok(Datum::Oid(oid));
            }
            return to_oid(value).map_err(|_| FuncError::Runtime {
                sqlstate: "42P01",
                message: format!("relation \"{trimmed}\" does not exist"),
            });
        }
        let resolved = match target {
            OID_REGTYPE => crate::typeinfo::resolve_type_name(trimmed),
            OID_REGNAMESPACE => crate::typeinfo::resolve_namespace_name(trimmed),
            OID_REGROLE => crate::typeinfo::resolve_role_name(trimmed),
            OID_REGCOLLATION => crate::typeinfo::resolve_collation_name(trimmed),
            OID_REGDICTIONARY => {
                if let Ok(oid) = trimmed.parse::<u32>() {
                    return Ok(Datum::Oid(oid));
                }
                let resolved = crate::textsearch_state::resolve_dictionary_name(trimmed);
                if resolved.is_none() {
                    return Err(FuncError::Runtime {
                        sqlstate: "42704",
                        message: format!("text search dictionary \"{trimmed}\" does not exist"),
                    });
                }
                resolved
            }
            OID_REGCONFIG => {
                if let Ok(oid) = trimmed.parse::<u32>() {
                    return Ok(Datum::Oid(oid));
                }
                let resolved = crate::textsearch_state::resolve_configuration_name(trimmed);
                if resolved.is_none() {
                    return Err(FuncError::Runtime {
                        sqlstate: "42704",
                        message: format!(
                            "text search configuration \"{trimmed}\" does not exist"
                        ),
                    });
                }
                resolved
            }
            _ => None,
        };
        if let Some(oid) = resolved {
            return Ok(Datum::Oid(oid));
        }
    }
    to_oid(value)
}

/// Converts a text value to a range or multirange datum.
fn to_range(value: &Datum, target: u32) -> Result<Datum, FuncError> {
    match value {
        Datum::Text(text) => {
            rusty_types::typeio::TypeIo::from_text(target, text).map_err(|error| {
                FuncError::Runtime {
                    sqlstate: error.sqlstate(),
                    message: error.message().to_owned(),
                }
            })
        }
        other => Err(undefined_cast(other, target)),
    }
}

/// Parses PostgreSQL's boolean input syntax.
///
/// Accepts `1`/`0` and any non-empty prefix of `true`, `false`, `yes`, `no`,
/// `on` or `off`, case-insensitively, after trimming whitespace.
fn parse_bool(text: &str) -> Option<bool> {
    let word = text.trim().to_ascii_lowercase();
    if word.is_empty() {
        return None;
    }
    let matches = |keyword: &str| keyword.starts_with(&word);
    match word.as_bytes()[0] {
        b't' if matches("true") => Some(true),
        b'f' if matches("false") => Some(false),
        b'y' if matches("yes") => Some(true),
        b'n' if matches("no") => Some(false),
        b'o' => {
            if matches("on") && !matches("off") {
                Some(true)
            } else if matches("off") && !matches("on") {
                Some(false)
            } else {
                None
            }
        }
        b'1' if word == "1" => Some(true),
        b'0' if word == "0" => Some(false),
        _ => None,
    }
}

/// Converts a value to one of the integer types, checking its range.
fn to_integer(value: &Datum, target: u32, min: i128, max: i128) -> Result<Datum, FuncError> {
    if let Datum::Bytea(bytes) = value {
        return bytea_to_integer(bytes, target);
    }
    let rounded = match value {
        Datum::Int2(value) => i128::from(*value),
        Datum::Int4(value) => i128::from(*value),
        Datum::Int8(value) => i128::from(*value),
        Datum::Oid(value) => i128::from(*value),
        Datum::Float4(value) => round_float(f64::from(*value)).map_err(|e| map_int_overflow(e, target))?,
        Datum::Float8(value) => round_float(*value).map_err(|e| map_int_overflow(e, target))?,
        Datum::Numeric(value) => round_numeric(value).map_err(|e| map_int_overflow(e, target))?,
        Datum::Money(value) => round_numeric(&value.to_numeric()).map_err(|e| map_int_overflow(e, target))?,
        Datum::Bool(value) => i128::from(*value),
        Datum::Bit(bits) | Datum::VarBit(bits) => bits
            .to_i64()
            .map(i128::from)
            .ok_or_else(|| FuncError::InvalidArgument("bit string too long".into()))?,
        Datum::Jsonb(text) => {
            let Some(number) = jsonb_number(text, integer_type_name(target))? else {
                return Ok(Datum::Null);
            };
            let numeric = Numeric::parse(&number)
                .map_err(|_| FuncError::InvalidTextRepresentation(number.clone()))?;
            round_numeric(&numeric).map_err(|e| map_int_overflow(e, target))?
        }
        Datum::Text(text) => {
            let parsed = parse_integer_text(text, target)?;
            if parsed < min || parsed > max {
                return Err(integer_text_out_of_range(text, target));
            }
            parsed
        }
        other => return Err(undefined_cast(other, target)),
    };
    if rounded < min || rounded > max {
        return Err(out_of_range_for(target));
    }
    Ok(match target {
        OID_INT2 => Datum::Int2(rounded as i16),
        OID_INT4 => Datum::Int4(rounded as i32),
        _ => Datum::Int8(rounded as i64),
    })
}

/// The SQL type name used in jsonb-to-integer error messages.
const fn integer_type_name(target: u32) -> &'static str {
    match target {
        OID_INT2 => "smallint",
        OID_INT4 => "integer",
        _ => "bigint",
    }
}

/// Converts a `bytea` value to an integer, reading big-endian unsigned bytes
/// exactly like PostgreSQL's `bytea_int2`, `bytea_int4` and `bytea_int8`.
fn bytea_to_integer(bytes: &[u8], target: u32) -> Result<Datum, FuncError> {
    let width = match target {
        OID_INT2 => 2,
        OID_INT4 => 4,
        _ => 8,
    };
    if bytes.len() > width {
        return Err(out_of_range_for(target));
    }
    let mut result: u64 = 0;
    for byte in bytes {
        result = (result << 8) | u64::from(*byte);
    }
    Ok(match target {
        OID_INT2 => Datum::Int2(result as u16 as i16),
        OID_INT4 => Datum::Int4(result as u32 as i32),
        _ => Datum::Int8(result as i64),
    })
}

/// Rounds a float to an integer using PostgreSQL's round-half-to-even.
fn round_float(value: f64) -> Result<i128, FuncError> {
    if value.is_nan() || value.is_infinite() {
        // PostgreSQL reports NaN/Infinity integer casts as out of range
        // (SQLSTATE 22003), not as a generic invalid-argument error.
        return Err(FuncError::Overflow);
    }
    let rounded = value.round_ties_even();
    if rounded < i128::MIN as f64 || rounded > i128::MAX as f64 {
        return Err(FuncError::Overflow);
    }
    Ok(rounded as i128)
}

/// Rounds a numeric to an integer, half away from zero.
fn round_numeric(value: &Numeric) -> Result<i128, FuncError> {
    if value.scale() == 0 {
        return Ok(value.coefficient());
    }
    let divisor = 10i128
        .checked_pow(u32::from(value.scale() as u16))
        .ok_or(FuncError::Overflow)?;
    let quotient = value.coefficient() / divisor;
    let remainder = value.coefficient() % divisor;
    let rounded = if remainder.unsigned_abs() * 2 >= divisor.unsigned_abs() {
        quotient + value.signum() as i128
    } else {
        quotient
    };
    Ok(rounded)
}

/// Returns the type-specific out-of-range error for an integer target.
fn out_of_range_for(target: u32) -> FuncError {
    match target {
        OID_INT2 => FuncError::SmallintOverflow,
        OID_INT8 => FuncError::BigintOverflow,
        _ => FuncError::Overflow,
    }
}

/// Maps a generic integer overflow to the target type's overflow error.
fn map_int_overflow(err: FuncError, target: u32) -> FuncError {
    match err {
        FuncError::Overflow => out_of_range_for(target),
        other => other,
    }
}

/// Parses an integer literal in PostgreSQL's integer input syntax.
fn parse_integer_text(text: &str, target: u32) -> Result<i128, FuncError> {
    let trimmed = text.trim();
    let (sign, unsigned) = match trimmed.as_bytes().first() {
        Some(b'+') => (1i8, &trimmed[1..]),
        Some(b'-') => (-1i8, &trimmed[1..]),
        _ => (1i8, trimmed),
    };
    let (radix, digits, prefixed) = integer_radix_prefix(unsigned);
    if !is_valid_integer_digits(digits, radix, prefixed) {
        return Err(invalid_text(integer_type_name(target), text));
    }
    let mut magnitude: u128 = 0;
    for &byte in digits.as_bytes() {
        if byte == b'_' {
            continue;
        }
        let digit = integer_digit_value(byte, radix)
            .ok_or_else(|| invalid_text(integer_type_name(target), text))?;
        magnitude = magnitude
            .checked_mul(u128::from(radix))
            .and_then(|value| value.checked_add(u128::from(digit)))
            .ok_or_else(|| integer_text_out_of_range(text, target))?;
    }
    let signed = if sign < 0 {
        let limit = (i128::MAX as u128) + 1;
        if magnitude > limit {
            return Err(integer_text_out_of_range(text, target));
        }
        if magnitude == limit {
            i128::MIN
        } else {
            -(magnitude as i128)
        }
    } else {
        if magnitude > i128::MAX as u128 {
            return Err(integer_text_out_of_range(text, target));
        }
        magnitude as i128
    };
    Ok(signed)
}

/// Splits an unsigned integer literal into radix, digit text, and whether a
/// non-decimal prefix was present.
fn integer_radix_prefix(text: &str) -> (u32, &str, bool) {
    let bytes = text.as_bytes();
    if bytes.len() >= 2 && bytes[0] == b'0' {
        match bytes[1] {
            b'x' | b'X' => return (16, &text[2..], true),
            b'o' | b'O' => return (8, &text[2..], true),
            b'b' | b'B' => return (2, &text[2..], true),
            _ => {}
        }
    }
    (10, text, false)
}

/// Validates integer digit syntax for the given radix.
fn is_valid_integer_digits(digits: &str, radix: u32, prefixed: bool) -> bool {
    if digits.is_empty() {
        return false;
    }
    let bytes = digits.as_bytes();
    let mut saw_digit = false;
    let mut prev_underscore = false;
    for (index, &byte) in bytes.iter().enumerate() {
        if byte == b'_' {
            if prev_underscore || index + 1 >= bytes.len() {
                return false;
            }
            if index == 0 {
                if !prefixed || !is_digit_for_radix(bytes[index + 1], radix) {
                    return false;
                }
            } else {
                if !is_digit_for_radix(bytes[index - 1], radix)
                    || !is_digit_for_radix(bytes[index + 1], radix)
                {
                    return false;
                }
            }
            prev_underscore = true;
            continue;
        }
        if !is_digit_for_radix(byte, radix) {
            return false;
        }
        saw_digit = true;
        prev_underscore = false;
    }
    saw_digit && !prev_underscore
}

/// Returns whether `byte` is a valid digit for `radix`.
fn is_digit_for_radix(byte: u8, radix: u32) -> bool {
    integer_digit_value(byte, radix).is_some()
}

/// Converts an ASCII digit to its numeric value for `radix`.
fn integer_digit_value(byte: u8, radix: u32) -> Option<u32> {
    let value = match byte {
        b'0'..=b'9' => (byte - b'0') as u32,
        b'a'..=b'f' => (byte - b'a' + 10) as u32,
        b'A'..=b'F' => (byte - b'A' + 10) as u32,
        _ => return None,
    };
    (value < radix).then_some(value)
}

/// Returns PostgreSQL's out-of-range error for an integer text input.
fn integer_text_out_of_range(text: &str, target: u32) -> FuncError {
    FuncError::OutOfRange(format!(
        "value \"{}\" is out of range for type {}",
        text,
        integer_type_name(target)
    ))
}

/// Converts a value to `numeric`.
fn to_numeric(value: &Datum) -> Result<Datum, FuncError> {
    let numeric = match value {
        Datum::Bool(value) => Numeric::from_i64(i64::from(*value)),
        Datum::Int2(value) => Numeric::from_i64(i64::from(*value)),
        Datum::Int4(value) => Numeric::from_i64(i64::from(*value)),
        Datum::Int8(value) => Numeric::from_i64(*value),
        Datum::Float4(value) => float_to_numeric(f64::from(*value), &value.to_string())?,
        Datum::Float8(value) => float_to_numeric(*value, &value.to_string())?,
        Datum::Numeric(value) => value.clone(),
        Datum::Money(value) => value.to_numeric(),
        Datum::Jsonb(text) => {
            let Some(number) = jsonb_number(text, "numeric")? else {
                return Ok(Datum::Null);
            };
            Numeric::parse(&number)
                .map_err(|_| FuncError::InvalidTextRepresentation(number.clone()))?
        }
        Datum::Text(text) => {
            Numeric::parse(text).map_err(|error| map_type_error(error, "numeric", text))?
        }
        other => return Err(undefined_cast(other, OID_NUMERIC)),
    };
    Ok(Datum::Numeric(numeric))
}

/// Extracts a JSON number from a `jsonb` scalar for a cast to `target`.
///
/// JSON `null` returns `Ok(None)`, matching PostgreSQL's casts to numeric
/// types which produce SQL NULL. Other non-number JSON values raise an error
/// with PostgreSQL's wording.
fn jsonb_number(text: &str, target: &str) -> Result<Option<String>, FuncError> {
    let value = JsonValue::parse(text)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    match value {
        JsonValue::Number(number) => Ok(Some(number)),
        JsonValue::Null => Ok(None),
        other => Err(FuncError::InvalidArgument(format!(
            "cannot cast jsonb {} to type {target}",
            other.type_name()
        ))),
    }
}

/// Converts a float to numeric, preserving NaN and infinities.
///
/// PostgreSQL allows casting float NaN/Infinity to numeric.
fn float_to_numeric(value: f64, _rendered: &str) -> Result<Numeric, FuncError> {
    if value.is_nan() {
        return Ok(Numeric::nan());
    }
    if value.is_infinite() {
        return Ok(if value.is_sign_negative() {
            Numeric::neg_infinity()
        } else {
            Numeric::infinity()
        });
    }
    Numeric::parse(_rendered).map_err(|_| FuncError::Overflow)
}

/// Converts a value to `real`.
fn to_float4(value: &Datum) -> Result<Datum, FuncError> {
    let float = match value {
        Datum::Bool(value) => if *value { 1.0 } else { 0.0 },
        Datum::Int2(value) => f64::from(*value),
        Datum::Int4(value) => f64::from(*value),
        Datum::Int8(value) => *value as f64,
        Datum::Float4(value) => f64::from(*value),
        Datum::Float8(value) => *value,
        Datum::Numeric(value) => numeric_to_float(value)?,
        Datum::Jsonb(text) => {
            let Some(number) = jsonb_number(text, "real")? else {
                return Ok(Datum::Null);
            };
            let numeric = Numeric::parse(&number)
                .map_err(|_| FuncError::InvalidTextRepresentation(number.clone()))?;
            numeric_to_float(&numeric)?
        }
        Datum::Text(text) => parse_float_text(text, "real")?,
        other => return Err(undefined_cast(other, OID_FLOAT4)),
    };
    let narrowed = float as f32;
    if narrowed.is_infinite() && float.is_finite() {
        return Err(FuncError::OutOfRange(
            "value out of range: overflow".into(),
        ));
    }
    Ok(Datum::Float4(narrowed))
}

/// Converts a value to `double precision`.
fn to_float8(value: &Datum) -> Result<Datum, FuncError> {
    let float = match value {
        Datum::Bool(value) => if *value { 1.0 } else { 0.0 },
        Datum::Int2(value) => f64::from(*value),
        Datum::Int4(value) => f64::from(*value),
        Datum::Int8(value) => *value as f64,
        Datum::Float4(value) => f64::from(*value),
        Datum::Float8(value) => *value,
        Datum::Numeric(value) => numeric_to_float(value)?,
        Datum::Jsonb(text) => {
            let Some(number) = jsonb_number(text, "double precision")? else {
                return Ok(Datum::Null);
            };
            let numeric = Numeric::parse(&number)
                .map_err(|_| FuncError::InvalidTextRepresentation(number.clone()))?;
            numeric_to_float(&numeric)?
        }
        Datum::Text(text) => parse_float_text(text, "double precision")?,
        other => return Err(undefined_cast(other, OID_FLOAT8)),
    };
    Ok(Datum::Float8(float))
}

/// Converts a numeric to a float, preserving NaN and infinities.
///
/// Finite values that overflow `f64` are reported as out of range.
fn numeric_to_float(value: &Numeric) -> Result<f64, FuncError> {
    if value.is_nan() {
        return Ok(f64::NAN);
    }
    if value.is_infinite() {
        return Ok(if value.to_string().starts_with('-') {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        });
    }
    let text = value.to_string();
    let float: f64 = text.parse().map_err(|_| {
        FuncError::InvalidArgument(format!(
            "invalid input syntax for type double precision: \"{text}\""
        ))
    })?;
    if float.is_infinite() {
        return Err(FuncError::Overflow);
    }
    Ok(float)
}

/// Parses float input text, including PostgreSQL's special values.
fn parse_float_text(text: &str, type_name: &str) -> Result<f64, FuncError> {
    let trimmed = text.trim();
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "nan" | "+nan" | "-nan" => return Ok(f64::NAN),
        "infinity" | "inf" | "+infinity" | "+inf" => return Ok(f64::INFINITY),
        "-infinity" | "-inf" => return Ok(f64::NEG_INFINITY),
        _ => {}
    }
    let value: f64 = trimmed
        .parse()
        .map_err(|_| invalid_text(type_name, text))?;
    if value.is_infinite() || (value == 0.0 && has_nonzero_mantissa(trimmed)) {
        return Err(float_out_of_range(type_name, trimmed));
    }
    if type_name == "real" {
        let narrowed = value as f32;
        if narrowed.is_infinite() && value.is_finite() {
            return Err(float_out_of_range(type_name, trimmed));
        }
        if narrowed == 0.0 && has_nonzero_mantissa(trimmed) {
            return Err(float_out_of_range(type_name, trimmed));
        }
    }
    Ok(value)
}

/// Returns PostgreSQL's out-of-range error for a float text input.
fn float_out_of_range(type_name: &str, text: &str) -> FuncError {
    FuncError::OutOfRange(format!("\"{text}\" is out of range for type {type_name}"))
}

/// Returns whether a float literal has a non-zero mantissa.
///
/// Used to distinguish true zero from underflowed-to-zero results.
fn has_nonzero_mantissa(text: &str) -> bool {
    let without_sign = text.trim_start_matches(['+', '-']);
    let mantissa = without_sign
        .split_once(['e', 'E'])
        .map_or(without_sign, |(mantissa, _)| mantissa);
    mantissa.bytes().any(|byte| matches!(byte, b'1'..=b'9'))
}

/// Converts a value to `date`.
fn to_date(value: &Datum) -> Result<Datum, FuncError> {
    let date = match value {
        Datum::Date(date) => *date,
        Datum::Timestamp(timestamp) => timestamp.date(),
        Datum::TimestampTz(timestamp) => timestamp.as_timestamp().date(),
        Datum::Text(text) => text
            .parse::<Date>()
            .map_err(|error| map_type_error(error, "date", text))?,
        other => return Err(undefined_cast(other, OID_DATE)),
    };
    Ok(Datum::Date(date))
}

/// Converts a value to `time`.
fn to_time(value: &Datum) -> Result<Datum, FuncError> {
    let time = match value {
        Datum::Time(time) => *time,
        Datum::TimeTz(time) => time.time(),
        Datum::Timestamp(timestamp) => {
            if !timestamp.is_finite() {
                return Ok(Datum::Null);
            }
            timestamp.time()
        }
        Datum::TimestampTz(timestamp) => {
            if !timestamp.is_finite() {
                return Ok(Datum::Null);
            }
            timestamp.as_timestamp().time()
        }
        Datum::Interval(interval) => {
            if !interval.is_finite() {
                return Err(FuncError::OutOfRange(
                    "cannot convert infinite interval to time".into(),
                ));
            }
            let micros = interval.micros.rem_euclid(MICROS_PER_DAY);
            Time::from_micros(micros).map_err(|_| FuncError::OutOfRange(
                "cannot convert interval to time".into(),
            ))?
        }
        Datum::Text(text) => text
            .parse::<Time>()
            .map_err(|error| map_type_error(error, "time", text))?,
        other => return Err(undefined_cast(other, OID_TIME)),
    };
    Ok(Datum::Time(time))
}

/// Converts a value to `timetz`.
fn to_timetz(value: &Datum) -> Result<Datum, FuncError> {
    let timetz = match value {
        Datum::TimeTz(timetz) => *timetz,
        Datum::Time(time) => TimeTz::from_time(*time, 0).map_err(map_timetz_error)?,
        Datum::Timestamp(timestamp) => {
            TimeTz::from_time(timestamp.time(), 0).map_err(map_timetz_error)?
        }
        Datum::TimestampTz(timestamp) => {
            TimeTz::from_time(timestamp.as_timestamp().time(), 0).map_err(map_timetz_error)?
        }
        Datum::Text(text) => text
            .parse::<TimeTz>()
            .map_err(|error| map_type_error(error, "time with time zone", text))?,
        other => return Err(undefined_cast(other, OID_TIMETZ)),
    };
    Ok(Datum::TimeTz(timetz))
}

/// Maps a `TimeTz` construction error.
fn map_timetz_error(error: TypeError) -> FuncError {
    match error {
        TypeError::TimeZoneOutOfRange(message) => FuncError::TimeZoneOutOfRange(format!(
            "time zone displacement out of range: \"{message}\""
        )),
        TypeError::OutOfRange(message) => FuncError::DateTimeFieldOutOfRange(format!(
            "date/time field value out of range: \"{message}\""
        )),
        other => FuncError::InvalidArgument(other.to_string()),
    }
}

/// Converts a value to `timestamp`.
fn to_timestamp(value: &Datum) -> Result<Datum, FuncError> {
    let timestamp = match value {
        Datum::Timestamp(timestamp) => *timestamp,
        Datum::TimestampTz(timestamp) => timestamp.as_timestamp(),
        Datum::Date(date) => {
            Timestamp::from_date_time(*date, Time::MIDNIGHT).map_err(|_| FuncError::Overflow)?
        }
        Datum::Text(text) => text
            .parse::<Timestamp>()
            .map_err(|error| map_type_error(error, "timestamp", text))?,
        other => return Err(undefined_cast(other, OID_TIMESTAMP)),
    };
    Ok(Datum::Timestamp(timestamp))
}

/// Converts a value to `timestamptz`.
fn to_timestamptz(value: &Datum) -> Result<Datum, FuncError> {
    let timestamp = match value {
        Datum::TimestampTz(timestamp) => *timestamp,
        Datum::Timestamp(timestamp) => TimestampTz::from_micros(timestamp.micros()),
        Datum::Date(date) => {
            let micros = i64::from(date.days())
                .checked_mul(MICROS_PER_DAY)
                .ok_or(FuncError::Overflow)?;
            TimestampTz::from_micros(micros)
        }
        Datum::Text(text) => text
            .parse::<TimestampTz>()
            .map_err(|error| map_type_error(error, "timestamp with time zone", text))?,
        other => return Err(undefined_cast(other, OID_TIMESTAMPTZ)),
    };
    Ok(Datum::TimestampTz(timestamp))
}

/// Converts a value to `interval`.
fn to_interval(value: &Datum) -> Result<Datum, FuncError> {
    let interval = match value {
        Datum::Interval(interval) => *interval,
        Datum::Time(time) => Interval::new(0, 0, time.micros()),
        Datum::Text(text) => {
            Interval::parse(text).map_err(|error| map_type_error(error, "interval", text))?
        }
        other => return Err(undefined_cast(other, OID_INTERVAL)),
    };
    Ok(Datum::Interval(interval))
}

/// Converts a value to `json` or `jsonb`.
///
/// `json` keeps the input text (validated); `jsonb` normalizes it.
fn to_json(value: &Datum, target: u32) -> Result<Datum, FuncError> {
    let source_text = match value {
        Datum::Json(text) | Datum::Jsonb(text) | Datum::Text(text) => text.clone(),
        other => rusty_types::jsonb::to_jsonb(other)
            .map_err(|_| invalid_json(other))?
            .to_string(),
    };
    if target == OID_JSON {
        rusty_types::json::JsonValue::parse(&source_text).map_err(|_| invalid_json(value))?;
        return Ok(Datum::Json(source_text));
    }
    let jsonb = rusty_types::jsonb::Jsonb::parse(&source_text).map_err(|_| invalid_json(value))?;
    Ok(Datum::Jsonb(jsonb.to_string()))
}

/// Converts a value to `jsonpath`.
fn to_jsonpath(value: &Datum) -> Result<Datum, FuncError> {
    match value {
        Datum::JsonPath(path) => Ok(Datum::JsonPath(path.clone())),
        Datum::Text(text) => rusty_types::jsonpath::JsonPath::parse(text)
            .map(Datum::JsonPath)
            .map_err(|_| {
                FuncError::InvalidTextRepresentation(format!(
                    "invalid input syntax for type jsonpath: \"{text}\""
                ))
            }),
        other => Err(undefined_cast(other, OID_JSONPATH)),
    }
}

/// Builds PostgreSQL's invalid-JSON-input error.
fn invalid_json(value: &Datum) -> FuncError {
    FuncError::InvalidTextRepresentation(format!(
        "invalid input syntax for type json: \"{value}\""
    ))
}

/// Converts a value to an array type: an existing array or a PostgreSQL array
/// literal parsed by the type I/O layer.
fn to_array(value: &Datum, target: u32) -> Result<Datum, FuncError> {
    match value {
        Datum::Array(_) => Ok(value.clone()),
        Datum::Text(text) => rusty_types::typeio::TypeIo::from_text(target, text)
            .map_err(|error| FuncError::InvalidArgument(error.to_string())),
        other => Err(undefined_cast(other, target)),
    }
}

/// Converts a value to `text[]`: an existing text array or a PostgreSQL array
/// literal.
fn to_text_array(value: &Datum) -> Result<Datum, FuncError> {
    match value {
        Datum::Array(items) => {
            if items.iter().all(|item| matches!(item, Datum::Text(_))) {
                Ok(value.clone())
            } else {
                Err(FuncError::InvalidArgument(
                    "text[] elements must be text".into(),
                ))
            }
        }
        Datum::Text(path) => {
            let elements = rusty_types::jsonb::parse_path(path).map_err(|_| {
                FuncError::InvalidArgument(format!("malformed array literal: \"{path}\""))
            })?;
            Ok(Datum::Array(
                elements.into_iter().map(Datum::Text).collect(),
            ))
        }
        other => Err(undefined_cast(other, OID_TEXT_ARRAY)),
    }
}

/// Converts a value to `uuid`.
fn to_uuid(value: &Datum) -> Result<Datum, FuncError> {
    match value {
        Datum::Uuid(uuid) => Ok(Datum::Uuid(*uuid)),
        Datum::Text(text) => Uuid::parse(text)
            .map(Datum::Uuid)
            .map_err(|_| invalid_text("uuid", text)),
        other => Err(undefined_cast(other, OID_UUID)),
    }
}

/// Converts a value to `inet`.
fn to_inet(value: &Datum) -> Result<Datum, FuncError> {
    match value {
        Datum::Inet(inet) => Ok(Datum::Inet(*inet)),
        Datum::Cidr(cidr) => Ok(Datum::Inet(Inet::from(*cidr))),
        Datum::Text(text) => text
            .parse::<Inet>()
            .map(Datum::Inet)
            .map_err(|_| invalid_text("inet", text)),
        other => Err(undefined_cast(other, OID_INET)),
    }
}

/// Converts a value to `cidr`.
fn to_cidr(value: &Datum) -> Result<Datum, FuncError> {
    match value {
        Datum::Cidr(cidr) => Ok(Datum::Cidr(*cidr)),
        Datum::Inet(inet) => Cidr::new(inet.network(), inet.prefix())
            .map(Datum::Cidr)
            .map_err(|_| FuncError::InvalidArgument("invalid cidr value".into())),
        Datum::Text(text) => text
            .parse::<Cidr>()
            .map(Datum::Cidr)
            .map_err(|_| invalid_text("cidr", text)),
        other => Err(undefined_cast(other, OID_CIDR)),
    }
}

/// Converts a value to `macaddr`.
fn to_macaddr(value: &Datum) -> Result<Datum, FuncError> {
    match value {
        Datum::MacAddr(mac) => Ok(Datum::MacAddr(*mac)),
        Datum::Text(text) => text
            .parse::<MacAddr>()
            .map(Datum::MacAddr)
            .map_err(|_| invalid_text("macaddr", text)),
        other => Err(undefined_cast(other, OID_MACADDR)),
    }
}

/// Converts a value to `macaddr8`.
fn to_macaddr8(value: &Datum) -> Result<Datum, FuncError> {
    match value {
        Datum::MacAddr8(mac) => Ok(Datum::MacAddr8(*mac)),
        Datum::MacAddr(mac) => Ok(Datum::MacAddr8(MacAddr8::from_macaddr(*mac))),
        Datum::Text(text) => text
            .parse::<MacAddr8>()
            .map(Datum::MacAddr8)
            .map_err(|_| invalid_text("macaddr8", text)),
        other => Err(undefined_cast(other, OID_MACADDR8)),
    }
}

/// Converts a value to `bit` or `varbit`.
fn to_bit(value: &Datum, target: u32) -> Result<Datum, FuncError> {
    let bits = match value {
        Datum::Bit(bits) | Datum::VarBit(bits) => bits.clone(),
        Datum::Text(text) => BitString::parse(text).map_err(|_| invalid_text("bit", text))?,
        Datum::Int2(value) => {
            BitString::from_i32(i32::from(*value), 16).map_err(|_| FuncError::Overflow)?
        }
        Datum::Int4(value) => BitString::from_i32(*value, 32).map_err(|_| FuncError::Overflow)?,
        Datum::Int8(value) => BitString::from_i64(*value, 64).map_err(|_| FuncError::Overflow)?,
        other => return Err(undefined_cast(other, target)),
    };
    if target == OID_BIT {
        Ok(Datum::Bit(bits))
    } else {
        Ok(Datum::VarBit(bits))
    }
}

/// Converts a value to `pg_lsn`.
fn to_pg_lsn(value: &Datum) -> Result<Datum, FuncError> {
    match value {
        Datum::PgLsn(lsn) => Ok(Datum::PgLsn(*lsn)),
        Datum::Text(text) => PgLsn::parse(text)
            .map(Datum::PgLsn)
            .map_err(|_| invalid_text("pg_lsn", text)),
        other => Err(undefined_cast(other, OID_PG_LSN)),
    }
}

/// Converts a value to `xid8`.
fn to_xid8(value: &Datum) -> Result<Datum, FuncError> {
    match value {
        Datum::Xid8(xid) => Ok(Datum::Xid8(*xid)),
        Datum::Text(text) => text
            .parse::<Xid8>()
            .map(Datum::Xid8)
            .map_err(|_| invalid_text("xid8", text)),
        Datum::Int2(number) => u64::try_from(*number)
            .map(|value| Datum::Xid8(Xid8(value)))
            .map_err(|_| invalid_text("xid8", &number.to_string())),
        Datum::Int4(number) => u64::try_from(*number)
            .map(|value| Datum::Xid8(Xid8(value)))
            .map_err(|_| invalid_text("xid8", &number.to_string())),
        Datum::Int8(number) => u64::try_from(*number)
            .map(|value| Datum::Xid8(Xid8(value)))
            .map_err(|_| invalid_text("xid8", &number.to_string())),
        other => Err(undefined_cast(other, OID_XID8)),
    }
}

/// Converts a value to `bytea`.
fn to_bytea(value: &Datum) -> Result<Datum, FuncError> {
    match value {
        Datum::Bytea(bytes) => Ok(Datum::Bytea(bytes.clone())),
        Datum::Text(text) => Ok(Datum::Bytea(parse_bytea_text(text)?)),
        other => Err(undefined_cast(other, OID_BYTEA)),
    }
}

/// Parses PostgreSQL's `bytea` input: hex (`\x...`), escape, or raw text.
fn parse_bytea_text(text: &str) -> Result<Vec<u8>, FuncError> {
    if let Some(hex) = text.strip_prefix("\\x") {
        if hex.len() % 2 != 0 {
            return Err(invalid_text("bytea", text));
        }
        let mut bytes = Vec::with_capacity(hex.len() / 2);
        let digits = hex.as_bytes();
        for pair in digits.chunks(2) {
            let high = hex_digit(pair[0]).ok_or_else(|| invalid_text("bytea", text))?;
            let low = hex_digit(pair[1]).ok_or_else(|| invalid_text("bytea", text))?;
            bytes.push(high << 4 | low);
        }
        return Ok(bytes);
    }
    Ok(text.as_bytes().to_vec())
}

/// Decodes one hexadecimal digit.
fn hex_digit(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        b'A'..=b'F' => Some(digit - b'A' + 10),
        _ => None,
    }
}

/// Builds an invalid-input-syntax error for `text`.
fn invalid_text(type_name: &str, text: &str) -> FuncError {
    FuncError::InvalidTextRepresentation(format!(
        "invalid input syntax for type {type_name}: \"{text}\""
    ))
}

/// Maps a [`TypeError`] from a parser to a user-facing [`FuncError`].
fn map_type_error(error: TypeError, type_name: &str, input: &str) -> FuncError {
    match error {
        TypeError::NumericOverflow => {
            if type_name == "interval" {
                FuncError::DateTimeFieldOutOfRange("interval out of range".into())
            } else {
                FuncError::Overflow
            }
        }
        TypeError::InvalidInput(_) => {
            if matches!(
                type_name,
                "date"
                    | "time"
                    | "timestamp"
                    | "timestamp with time zone"
                    | "time with time zone"
                    | "interval"
            ) {
                FuncError::InvalidDatetimeFormat(format!(
                    "invalid input syntax for type {type_name}: \"{input}\""
                ))
            } else {
                invalid_text(type_name, input)
            }
        }
        TypeError::OutOfRange(_) => {
            if type_name == "interval" {
                FuncError::DateTimeFieldOutOfRange("interval out of range".into())
            } else if type_name == "numeric" {
                FuncError::OutOfRange("value overflows numeric format".into())
            } else {
                FuncError::DateTimeFieldOutOfRange(format!(
                    "date/time field value out of range: \"{input}\""
                ))
            }
        }
        TypeError::TimeZoneOutOfRange(_) => FuncError::TimeZoneOutOfRange(format!(
            "time zone displacement out of range: \"{input}\""
        )),
        TypeError::Scale(message) => FuncError::InvalidArgument(message),
        TypeError::DivisionByZero => FuncError::DivisionByZero,
    }
}

/// Converts a value to `money`.
fn to_money(value: &Datum) -> Result<Datum, FuncError> {
    let money = match value {
        Datum::Money(money) => *money,
        Datum::Text(text) => Money::parse(text).map_err(|error| match error {
            TypeError::NumericOverflow => FuncError::OutOfRange(format!(
                "value \"{text}\" is out of range for type money"
            )),
            _ => invalid_text("money", text),
        })?,
        Datum::Int2(value) => {
            Money::from_numeric(&Numeric::from_i64(i64::from(*value))).map_err(money_type_error)?
        }
        Datum::Int4(value) => {
            Money::from_numeric(&Numeric::from_i64(i64::from(*value))).map_err(money_type_error)?
        }
        Datum::Int8(value) => {
            Money::from_numeric(&Numeric::from_i64(*value)).map_err(money_type_error)?
        }
        Datum::Numeric(value) => Money::from_numeric(value).map_err(money_type_error)?,
        Datum::Float4(value) => {
            let numeric = float_to_numeric(f64::from(*value), &value.to_string())?;
            Money::from_numeric(&numeric).map_err(money_type_error)?
        }
        Datum::Float8(value) => {
            let numeric = float_to_numeric(*value, &value.to_string())?;
            Money::from_numeric(&numeric).map_err(money_type_error)?
        }
        other => return Err(undefined_cast(other, OID_MONEY)),
    };
    Ok(Datum::Money(money))
}

/// Maps a money conversion error.
fn money_type_error(error: TypeError) -> FuncError {
    match error {
        TypeError::NumericOverflow => FuncError::OutOfRange("money out of range".into()),
        other => FuncError::InvalidArgument(other.to_string()),
    }
}

/// Converts a value to `tsvector`.
fn to_tsvector(value: &Datum) -> Result<Datum, FuncError> {
    match value {
        Datum::TsVector(vector) => Ok(Datum::TsVector(vector.clone())),
        Datum::Text(text) => TsVector::parse(text)
            .map(Datum::TsVector)
            .map_err(|error| FuncError::InvalidArgument(error.to_string())),
        other => Err(undefined_cast(other, OID_TSVECTOR)),
    }
}

/// Converts a value to `tsquery`.
fn to_tsquery(value: &Datum) -> Result<Datum, FuncError> {
    match value {
        Datum::TsQuery(query) => Ok(Datum::TsQuery(query.clone())),
        Datum::Text(text) => TsQuery::parse(text)
            .map(Datum::TsQuery)
            .map_err(|_| FuncError::Runtime {
                sqlstate: "42601",
                message: format!("syntax error in tsquery: \"{text}\""),
            }),
        other => Err(undefined_cast(other, OID_TSQUERY)),
    }
}

/// Converts a value to `xml`, validating text input.
fn to_xml(value: &Datum) -> Result<Datum, FuncError> {
    match value {
        Datum::Xml(xml) => Ok(Datum::Xml(xml.clone())),
        Datum::Text(text) => Xml::parse(text)
            .map(Datum::Xml)
            .map_err(|error| FuncError::InvalidArgument(format!("invalid XML document: {error}"))),
        other => Err(undefined_cast(other, OID_XML)),
    }
}
