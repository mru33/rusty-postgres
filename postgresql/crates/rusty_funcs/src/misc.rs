//! Miscellaneous functions: `format`, `to_char`, `pg_typeof` and NULL
//! counting.

use std::f64::consts::PI;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_FLOAT8, OID_INT4, OID_INT4_ARRAY, OID_NUMERIC, OID_TEXT, OID_TIMESTAMP,
};

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, Volatility};
use crate::registry::{OID_ANY, Registry, scalar};
use crate::text::{quote_identifier, quote_literal_text};

/// `void`, the result type of `setseed`.
const OID_VOID: u32 = 2278;

/// Maximum number of values a stub series will materialize.
const MAX_SERIES: usize = 1_000_000;

/// State of the deterministic pseudo-random generator.
static RANDOM_STATE: Mutex<Option<u64>> = Mutex::new(None);

/// Registers the miscellaneous functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    scalar(
        registry,
        "format",
        &[OID_TEXT, OID_ANY],
        OID_TEXT,
        false,
        format,
    )?;
    scalar(
        registry,
        "to_char",
        &[OID_NUMERIC, OID_TEXT],
        OID_TEXT,
        true,
        to_char_numeric,
    )?;
    scalar(
        registry,
        "to_char",
        &[OID_TIMESTAMP, OID_TEXT],
        OID_TEXT,
        true,
        to_char_timestamp,
    )?;
    scalar(
        registry,
        "pg_typeof",
        &[OID_ANY],
        OID_TEXT,
        false,
        pg_typeof,
    )?;
    scalar(
        registry,
        "num_nulls",
        &[OID_ANY],
        OID_INT4,
        false,
        num_nulls,
    )?;
    scalar(
        registry,
        "num_nonnulls",
        &[OID_ANY],
        OID_INT4,
        false,
        num_nonnulls,
    )?;
    scalar(
        registry,
        "generate_series",
        &[OID_INT4, OID_INT4],
        OID_INT4_ARRAY,
        true,
        generate_series,
    )?;
    scalar(
        registry,
        "generate_series",
        &[OID_INT4, OID_INT4, OID_INT4],
        OID_INT4_ARRAY,
        true,
        generate_series,
    )?;
    for (name, function) in [
        ("random", random as crate::function::ScalarFn),
        ("random_normal", random_normal),
    ] {
        registry.register_builtin(
            name,
            &[],
            OID_FLOAT8,
            FunctionKind::Scalar,
            Volatility::Volatile,
            true,
            Implementation::Scalar(function),
        )?;
    }
    registry.register_builtin(
        "setseed",
        &[OID_FLOAT8],
        OID_VOID,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(setseed),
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

/// Builds an error for an argument of an unexpected type.
fn wrong_type(expected: &str, actual: Option<&Datum>) -> FuncError {
    match actual {
        Some(value) => {
            FuncError::InvalidArgument(format!("expected {expected}, got {}", value.type_name()))
        }
        None => FuncError::InvalidArgument(format!("missing {expected} argument")),
    }
}

/// `format(template, ...)` with `%s`, `%I`, `%L` and `%%`.
fn format(args: &[Datum]) -> Result<Datum, FuncError> {
    let template = match args.first() {
        Some(Datum::Text(template)) => template,
        Some(Datum::Null) | None => return Ok(Datum::Null),
        Some(other) => return Err(wrong_type("text", Some(other))),
    };
    let values = &args[1..];
    let mut out = String::new();
    let mut next = 0;
    let mut characters = template.chars();
    while let Some(character) = characters.next() {
        if character != '%' {
            out.push(character);
            continue;
        }
        match characters.next() {
            Some('%') => out.push('%'),
            Some(specifier @ ('s' | 'I' | 'L')) => {
                let value = values.get(next).unwrap_or(&Datum::Null);
                next += 1;
                match specifier {
                    's' => {
                        if !value.is_null() {
                            out.push_str(&value.to_string());
                        }
                    }
                    'I' => match value {
                        Datum::Null => {
                            return Err(FuncError::InvalidArgument(
                                "null values cannot be formatted as an SQL identifier".into(),
                            ));
                        }
                        other => out.push_str(&quote_identifier(&other.to_string())),
                    },
                    _ => match value {
                        Datum::Null => out.push_str("NULL"),
                        other => out.push_str(&quote_literal_text(&other.to_string())),
                    },
                }
            }
            Some(other) => {
                return Err(FuncError::InvalidArgument(format!(
                    "unrecognized format() type specifier \"{other}\""
                )));
            }
            None => {
                return Err(FuncError::InvalidArgument(
                    "unterminated format() type specifier".into(),
                ));
            }
        }
    }
    Ok(Datum::Text(out))
}

/// Returns the numeric value of a datum as `f64` for template formatting.
fn numeric_as_f64(value: &Datum) -> Result<f64, FuncError> {
    match value {
        Datum::Int2(value) => Ok(f64::from(*value)),
        Datum::Int4(value) => Ok(f64::from(*value)),
        Datum::Int8(value) => Ok(*value as f64),
        Datum::Float4(value) => Ok(f64::from(*value)),
        Datum::Float8(value) => Ok(*value),
        Datum::Numeric(value) => Ok(value.to_string().parse().unwrap_or(f64::NAN)),
        other => Err(wrong_type("numeric", Some(other))),
    }
}

/// Formats a number with a basic `to_char` template (`9`, `0`, `.`, `,`).
fn format_numeric(value: f64, pattern: &str) -> String {
    let (integer_pattern, fraction_pattern) = match pattern.split_once('.') {
        Some((integer, fraction)) => (integer, fraction),
        None => (pattern, ""),
    };
    let integer_places = integer_pattern
        .chars()
        .filter(|character| matches!(character, '9' | '0'))
        .count();
    let fraction_places = fraction_pattern
        .chars()
        .filter(|character| matches!(character, '9' | '0'))
        .count();
    let negative = value.is_sign_negative() && value != 0.0;
    let rendered = format!("{:.*}", fraction_places, value.abs());
    let (integer_text, fraction_text) = match rendered.split_once('.') {
        Some((integer, fraction)) => (integer, fraction),
        None => (rendered.as_str(), ""),
    };
    let mut integer_text = integer_text.to_owned();
    if integer_pattern.contains(',') {
        integer_text = group_thousands(&integer_text);
    }
    let digit_count = integer_text.chars().filter(char::is_ascii_digit).count();
    if digit_count > integer_places {
        return "#".repeat(integer_places.max(digit_count));
    }
    let pad_character = if integer_pattern.starts_with('0') {
        '0'
    } else {
        ' '
    };
    let padding = integer_places.saturating_sub(digit_count);
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    for _ in 0..padding {
        out.push(pad_character);
    }
    out.push_str(&integer_text);
    if fraction_places > 0 {
        out.push('.');
        out.push_str(fraction_text);
    }
    out
}

/// Inserts thousands separators into a digit string.
fn group_thousands(digits: &str) -> String {
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, character) in digits.chars().enumerate() {
        if index != 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(character);
    }
    out
}

/// `to_char(numeric, template)`.
fn to_char_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = numeric_as_f64(args.first().unwrap_or(&Datum::Null))?;
    let pattern = text_arg(args, 1)?;
    Ok(Datum::Text(format_numeric(value, pattern)))
}

/// `to_char(timestamp, template)` with the common date fields.
fn to_char_timestamp(args: &[Datum]) -> Result<Datum, FuncError> {
    let timestamp = match args.first() {
        Some(Datum::Timestamp(value)) => *value,
        Some(Datum::Date(value)) => rusty_types::datetime::Timestamp::from_date_time(
            *value,
            rusty_types::datetime::Time::MIDNIGHT,
        )
        .map_err(|_| FuncError::Overflow)?,
        other => return Err(wrong_type("timestamp", other)),
    };
    let pattern = text_arg(args, 1)?;
    let (year, month, day) = timestamp.date().to_ymd();
    let (hour, minute, second, _) = timestamp.time().hms_micro();
    let tokens: [(&str, String); 8] = [
        ("YYYY", format!("{year:04}")),
        ("YY", format!("{:02}", year.rem_euclid(100))),
        ("MM", format!("{month:02}")),
        ("DD", format!("{day:02}")),
        ("HH24", format!("{hour:02}")),
        ("MI", format!("{minute:02}")),
        ("SS", format!("{second:02}")),
        (
            "HH12",
            format!("{:02}", if hour % 12 == 0 { 12 } else { hour % 12 }),
        ),
    ];
    let mut out = String::new();
    let mut position = 0;
    while position < pattern.len() {
        let rest = &pattern[position..];
        let mut matched = false;
        for (token, replacement) in &tokens {
            if rest.starts_with(token) {
                out.push_str(replacement);
                position += token.len();
                matched = true;
                break;
            }
        }
        if !matched {
            let character = rest.chars().next().unwrap_or(' ');
            out.push(character);
            position += character.len_utf8();
        }
    }
    Ok(Datum::Text(out))
}

/// `pg_typeof(any)`: the SQL name of the argument type.
fn pg_typeof(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = match args.first() {
        None | Some(Datum::Null) => "unknown".to_owned(),
        Some(Datum::Array(items)) => match array_element_type(items) {
            Some(element) => format!("{}[]", crate::type_name(element.type_oid())),
            None => "unknown".to_owned(),
        },
        Some(value) => crate::type_name(value.type_oid()).to_owned(),
    };
    Ok(Datum::Text(name))
}

/// Finds the first non-null leaf of a possibly nested array.
fn array_element_type(items: &[Datum]) -> Option<&Datum> {
    for item in items {
        match item {
            Datum::Array(inner) => {
                if let Some(found) = array_element_type(inner) {
                    return Some(found);
                }
            }
            Datum::Null => {}
            other => return Some(other),
        }
    }
    None
}

/// `num_nulls(any, ...)`.
fn num_nulls(args: &[Datum]) -> Result<Datum, FuncError> {
    let count = args.iter().filter(|value| value.is_null()).count();
    i32::try_from(count)
        .map(Datum::Int4)
        .map_err(|_| FuncError::Overflow)
}

/// `num_nonnulls(any, ...)`.
fn num_nonnulls(args: &[Datum]) -> Result<Datum, FuncError> {
    let count = args.iter().filter(|value| !value.is_null()).count();
    i32::try_from(count)
        .map(Datum::Int4)
        .map_err(|_| FuncError::Overflow)
}

/// Extracts an `int4` argument.
fn int4_arg(args: &[Datum], index: usize) -> Result<i32, FuncError> {
    match args.get(index) {
        Some(Datum::Int4(value)) => Ok(*value),
        other => Err(wrong_type("integer", other)),
    }
}

/// `generate_series(start, stop [, step])`.
///
/// The registry has no row protocol, so the whole series is returned as an
/// `int4[]`.
fn generate_series(args: &[Datum]) -> Result<Datum, FuncError> {
    let start = i64::from(int4_arg(args, 0)?);
    let stop = i64::from(int4_arg(args, 1)?);
    let step = match args.get(2) {
        None => 1,
        Some(Datum::Int4(step)) => i64::from(*step),
        Some(Datum::Null) => return Ok(Datum::Null),
        Some(other) => return Err(wrong_type("integer", Some(other))),
    };
    if step == 0 {
        return Err(FuncError::InvalidArgument(
            "step size cannot equal zero".into(),
        ));
    }
    let mut values = Vec::new();
    let mut current = start;
    while (step > 0 && current <= stop) || (step < 0 && current >= stop) {
        if values.len() >= MAX_SERIES {
            return Err(FuncError::InvalidArgument(
                "generate_series result is too large".into(),
            ));
        }
        values.push(Datum::Int4(current as i32));
        match current.checked_add(step) {
            Some(next) => current = next,
            None => break,
        }
    }
    Ok(Datum::Array(values))
}

/// Returns the next uniformly distributed value in `[0, 1)`.
fn next_random_unit() -> f64 {
    let mut guard = RANDOM_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let state = guard.get_or_insert_with(initial_seed);
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    let value = *state >> 11;
    value as f64 / (1_u64 << 53) as f64
}

/// Seeds the generator from the clock on first use.
fn initial_seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    (nanos ^ 0x9E37_79B9_7F4A_7C15) | 1
}

/// `random()`: a `float8` in `[0, 1)`.
fn random(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(next_random_unit()))
}

/// `random_normal()`: a standard normal `float8` using the Box-Muller
/// transform.
fn random_normal(_: &[Datum]) -> Result<Datum, FuncError> {
    let first = next_random_unit().max(f64::MIN_POSITIVE);
    let second = next_random_unit();
    let value = (-2.0 * first.ln()).sqrt() * (2.0 * PI * second).cos();
    Ok(Datum::Float8(value))
}

/// `setseed(float8)`: seeds the generator, making `random()` reproducible.
fn setseed(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = match args.first() {
        Some(Datum::Float8(value)) => *value,
        Some(Datum::Int4(value)) => f64::from(*value),
        other => return Err(wrong_type("double precision", other)),
    };
    if !seed.is_finite() {
        return Err(FuncError::InvalidArgument(
            "setseed parameter must be finite".into(),
        ));
    }
    let bits = seed.to_bits() ^ 0x9E37_79B9_7F4A_7C15;
    let mut guard = RANDOM_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some(if bits == 0 { 1 } else { bits });
    Ok(Datum::Null)
}
