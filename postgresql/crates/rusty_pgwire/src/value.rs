//! Parameter codecs for text and binary wire formats.
//!
//! Values are represented by [`rusty_types::Datum`]. Text encoding uses the
//! `Display` implementation of each datum, and text decoding uses the parsers
//! in `rusty_types`. Binary encoding and decoding follow PostgreSQL's binary
//! representations.
//!
//! # Arrays
//!
//! Text arrays use PostgreSQL's `{...}` syntax. Binary arrays use the standard
//! header (dimension count, NULL flag, element OID, dimensions) followed by
//! length-prefixed elements. Nested [`Datum::Array`] values map to multiple
//! dimensions.

use std::str::FromStr;

use rusty_types::array::{self, ArrayDimension};
use rusty_types::oid::{
    OID_BOOL, OID_BOOL_ARRAY, OID_BPCHAR, OID_BYTEA, OID_BYTEA_ARRAY, OID_CHAR, OID_DATE,
    OID_DATE_ARRAY, OID_FLOAT4, OID_FLOAT4_ARRAY, OID_FLOAT8, OID_FLOAT8_ARRAY, OID_INT2,
    OID_INT2_ARRAY, OID_INT4, OID_INT4_ARRAY, OID_INT8, OID_INT8_ARRAY, OID_INTERVAL,
    OID_INTERVAL_ARRAY, OID_INVALID, OID_NAME, OID_NUMERIC, OID_NUMERIC_ARRAY, OID_TEXT,
    OID_TEXT_ARRAY, OID_TIME, OID_TIME_ARRAY, OID_TIMESTAMP, OID_TIMESTAMP_ARRAY, OID_TIMESTAMPTZ,
    OID_TIMESTAMPTZ_ARRAY, OID_TIMETZ, OID_TIMETZ_ARRAY, OID_UUID, OID_UUID_ARRAY, OID_VARCHAR,
};
use rusty_types::typeio::decode_bytea_text;
use rusty_types::{Date, Datum, Interval, Numeric, Time, TimeTz, Timestamp, TimestampTz, Uuid};

use crate::PgWireError;
use crate::backend::data_row_into;
use crate::format::{ColumnFormats, FormatCode};
use crate::util::PayloadReader;

/// Maximum array dimensions accepted by the array codecs.
pub const MAX_ARRAY_DIMENSIONS: usize = 32;

const MAX_VALUE_NESTING: usize = 32;

/// Returns the element OID for a supported array type OID.
pub fn array_element_oid(array_oid: u32) -> Option<u32> {
    let oid = match array_oid {
        OID_BOOL_ARRAY => OID_BOOL,
        OID_BYTEA_ARRAY => OID_BYTEA,
        OID_INT2_ARRAY => OID_INT2,
        OID_INT4_ARRAY => OID_INT4,
        OID_TEXT_ARRAY => OID_TEXT,
        OID_INT8_ARRAY => OID_INT8,
        OID_FLOAT4_ARRAY => OID_FLOAT4,
        OID_FLOAT8_ARRAY => OID_FLOAT8,
        OID_NUMERIC_ARRAY => OID_NUMERIC,
        OID_DATE_ARRAY => OID_DATE,
        OID_TIME_ARRAY => OID_TIME,
        OID_TIMETZ_ARRAY => OID_TIMETZ,
        OID_TIMESTAMP_ARRAY => OID_TIMESTAMP,
        OID_TIMESTAMPTZ_ARRAY => OID_TIMESTAMPTZ,
        OID_INTERVAL_ARRAY => OID_INTERVAL,
        OID_UUID_ARRAY => OID_UUID,
        _ => return None,
    };
    Some(oid)
}

/// Returns the array OID for a supported element OID.
pub fn array_oid(element_oid: u32) -> Option<u32> {
    let oid = match element_oid {
        OID_BOOL => OID_BOOL_ARRAY,
        OID_BYTEA => OID_BYTEA_ARRAY,
        OID_INT2 => OID_INT2_ARRAY,
        OID_INT4 => OID_INT4_ARRAY,
        OID_TEXT => OID_TEXT_ARRAY,
        OID_INT8 => OID_INT8_ARRAY,
        OID_FLOAT4 => OID_FLOAT4_ARRAY,
        OID_FLOAT8 => OID_FLOAT8_ARRAY,
        OID_NUMERIC => OID_NUMERIC_ARRAY,
        OID_DATE => OID_DATE_ARRAY,
        OID_TIME => OID_TIME_ARRAY,
        OID_TIMETZ => OID_TIMETZ_ARRAY,
        OID_TIMESTAMP => OID_TIMESTAMP_ARRAY,
        OID_TIMESTAMPTZ => OID_TIMESTAMPTZ_ARRAY,
        OID_INTERVAL => OID_INTERVAL_ARRAY,
        OID_UUID => OID_UUID_ARRAY,
        _ => return None,
    };
    Some(oid)
}

/// Encodes a parameter value in `format`.
///
/// Returns `Ok(None)` for SQL `NULL`, which is carried by a `-1` length in the
/// protocol rather than by payload bytes.
///
/// # Errors
///
/// Returns [`PgWireError::Protocol`] for datums without a binary
/// representation of the requested kind.
pub fn encode_parameter(value: &Datum, format: FormatCode) -> Result<Option<Vec<u8>>, PgWireError> {
    if value.is_null() {
        return Ok(None);
    }
    match format {
        FormatCode::Text => Ok(Some(value.to_string().into_bytes())),
        FormatCode::Binary => encode_binary(value, 0).map(Some),
    }
}

/// Decodes a parameter value of `type_oid` in `format`.
///
/// # Errors
///
/// Returns [`PgWireError::Protocol`] for unsupported OIDs, malformed text or
/// binary values, and [`PgWireError::InvalidUtf8`] for invalid UTF-8 in text
/// payloads.
pub fn decode_parameter(
    type_oid: u32,
    format: FormatCode,
    bytes: &[u8],
) -> Result<Datum, PgWireError> {
    decode_parameter_at(type_oid, format, bytes, 0)
}

fn decode_parameter_at(
    type_oid: u32,
    format: FormatCode,
    bytes: &[u8],
    depth: usize,
) -> Result<Datum, PgWireError> {
    if depth > MAX_VALUE_NESTING {
        return Err(PgWireError::Protocol("parameter nesting is too deep"));
    }
    match format {
        FormatCode::Text => {
            let text = std::str::from_utf8(bytes).map_err(|_| PgWireError::InvalidUtf8)?;
            decode_text(type_oid, text, depth)
        }
        FormatCode::Binary => decode_binary(type_oid, bytes, depth),
    }
}

fn decode_text(type_oid: u32, text: &str, depth: usize) -> Result<Datum, PgWireError> {
    if let Some(element_oid) = array_element_oid(type_oid) {
        return decode_text_array(element_oid, text, depth);
    }
    let datum = match type_oid {
        OID_BOOL => Datum::Bool(parse_bool(text)?),
        OID_INT2 => Datum::Int2(parse_number(text, "invalid int2 value")?),
        OID_INT4 => Datum::Int4(parse_number(text, "invalid int4 value")?),
        OID_INT8 => Datum::Int8(parse_number(text, "invalid int8 value")?),
        OID_FLOAT4 => Datum::Float4(parse_number(text, "invalid float4 value")?),
        OID_FLOAT8 => Datum::Float8(parse_number(text, "invalid float8 value")?),
        OID_TEXT | OID_VARCHAR | OID_BPCHAR | OID_NAME | OID_CHAR => Datum::Text(text.to_owned()),
        OID_BYTEA => Datum::Bytea(
            decode_bytea_text(text.as_bytes())
                .map_err(|_| PgWireError::Protocol("invalid bytea text"))?,
        ),
        OID_NUMERIC => Datum::Numeric(
            Numeric::parse(text).map_err(|_| PgWireError::Protocol("invalid numeric value"))?,
        ),
        OID_DATE => Datum::Date(
            Date::from_str(text).map_err(|_| PgWireError::Protocol("invalid date value"))?,
        ),
        OID_TIME => Datum::Time(
            Time::from_str(text).map_err(|_| PgWireError::Protocol("invalid time value"))?,
        ),
        OID_TIMETZ => Datum::TimeTz(
            TimeTz::from_str(text).map_err(|_| PgWireError::Protocol("invalid timetz value"))?,
        ),
        OID_TIMESTAMP => Datum::Timestamp(
            Timestamp::from_str(text)
                .map_err(|_| PgWireError::Protocol("invalid timestamp value"))?,
        ),
        OID_TIMESTAMPTZ => Datum::TimestampTz(
            TimestampTz::from_str(text)
                .map_err(|_| PgWireError::Protocol("invalid timestamptz value"))?,
        ),
        OID_INTERVAL => Datum::Interval(
            Interval::parse(text).map_err(|_| PgWireError::Protocol("invalid interval value"))?,
        ),
        OID_UUID => Datum::Uuid(
            Uuid::from_str(text).map_err(|_| PgWireError::Protocol("invalid uuid value"))?,
        ),
        _ => return Err(PgWireError::Protocol("unsupported parameter type OID")),
    };
    Ok(datum)
}

fn decode_text_array(element_oid: u32, text: &str, depth: usize) -> Result<Datum, PgWireError> {
    if depth >= MAX_VALUE_NESTING {
        return Err(PgWireError::Protocol("parameter nesting is too deep"));
    }
    let parsed =
        array::parse(text).map_err(|_| PgWireError::Protocol("invalid array text value"))?;
    let dimensions: Vec<usize> = parsed
        .dimensions()
        .iter()
        .map(ArrayDimension::length)
        .collect();
    let mut elements = Vec::with_capacity(parsed.elements().len());
    for element in parsed.elements() {
        elements.push(match element {
            None => Datum::Null,
            Some(element) => decode_text(element_oid, element, depth + 1)?,
        });
    }
    Ok(nested_array(&dimensions, &mut elements.into_iter()))
}

fn parse_bool(text: &str) -> Result<bool, PgWireError> {
    let value = text.trim();
    if value.eq_ignore_ascii_case("t")
        || value.eq_ignore_ascii_case("true")
        || value == "1"
        || value.eq_ignore_ascii_case("yes")
        || value.eq_ignore_ascii_case("on")
    {
        Ok(true)
    } else if value.eq_ignore_ascii_case("f")
        || value.eq_ignore_ascii_case("false")
        || value == "0"
        || value.eq_ignore_ascii_case("no")
        || value.eq_ignore_ascii_case("off")
    {
        Ok(false)
    } else {
        Err(PgWireError::Protocol("invalid bool value"))
    }
}

fn parse_number<T: FromStr>(text: &str, reason: &'static str) -> Result<T, PgWireError> {
    text.trim()
        .parse()
        .map_err(|_| PgWireError::Protocol(reason))
}

fn encode_binary(value: &Datum, depth: usize) -> Result<Vec<u8>, PgWireError> {
    if depth > MAX_VALUE_NESTING {
        return Err(PgWireError::Protocol("parameter nesting is too deep"));
    }
    let bytes = match value {
        Datum::Null => {
            return Err(PgWireError::Protocol(
                "NULL has no binary representation as a value",
            ));
        }
        Datum::Bool(value) => vec![u8::from(*value)],
        Datum::Int2(value) => value.to_be_bytes().to_vec(),
        Datum::Int4(value) => value.to_be_bytes().to_vec(),
        Datum::Int8(value) => value.to_be_bytes().to_vec(),
        Datum::Oid(value) => value.to_be_bytes().to_vec(),
        Datum::Float4(value) => value.to_bits().to_be_bytes().to_vec(),
        Datum::Float8(value) => value.to_bits().to_be_bytes().to_vec(),
        Datum::Text(value) => value.as_bytes().to_vec(),
        Datum::Bytea(value) => value.clone(),
        Datum::Numeric(value) => encode_numeric(value)?,
        Datum::Date(value) => value.days().to_be_bytes().to_vec(),
        Datum::Time(value) => value.micros().to_be_bytes().to_vec(),
        Datum::TimeTz(value) => {
            let mut out = value.micros().to_be_bytes().to_vec();
            out.extend_from_slice(&(-value.offset_seconds()).to_be_bytes());
            out
        }
        Datum::Timestamp(value) => value.micros().to_be_bytes().to_vec(),
        Datum::TimestampTz(value) => value.micros().to_be_bytes().to_vec(),
        Datum::Interval(value) => {
            let mut out = Vec::with_capacity(16);
            out.extend_from_slice(&value.micros.to_be_bytes());
            out.extend_from_slice(&value.days.to_be_bytes());
            out.extend_from_slice(&value.months.to_be_bytes());
            out
        }
        Datum::Uuid(value) => value.as_bytes().to_vec(),
        Datum::Array(items) => encode_binary_array(items, depth)?,
        _ => {
            return Err(PgWireError::Protocol(
                "datum has no binary parameter representation",
            ));
        }
    };
    Ok(bytes)
}

fn decode_binary(type_oid: u32, bytes: &[u8], depth: usize) -> Result<Datum, PgWireError> {
    if array_element_oid(type_oid).is_some() {
        let array = decode_array_binary(bytes)?;
        if depth >= MAX_VALUE_NESTING {
            return Err(PgWireError::Protocol("parameter nesting is too deep"));
        }
        let mut elements = Vec::with_capacity(array.elements.len());
        for element in &array.elements {
            elements.push(match element {
                None => Datum::Null,
                Some(bytes) => {
                    decode_parameter_at(array.element_oid, FormatCode::Binary, bytes, depth + 1)?
                }
            });
        }
        let dimensions: Vec<usize> = array
            .dimensions
            .iter()
            .map(ArrayDimension::length)
            .collect();
        return Ok(nested_array(&dimensions, &mut elements.into_iter()));
    }

    let datum = match type_oid {
        OID_BOOL => {
            require_len(bytes, 1)?;
            Datum::Bool(bytes[0] != 0)
        }
        OID_INT2 => Datum::Int2(i16::from_be_bytes(fixed(bytes)?)),
        OID_INT4 => Datum::Int4(i32::from_be_bytes(fixed(bytes)?)),
        OID_INT8 => Datum::Int8(i64::from_be_bytes(fixed(bytes)?)),
        OID_FLOAT4 => Datum::Float4(f32::from_bits(u32::from_be_bytes(fixed(bytes)?))),
        OID_FLOAT8 => Datum::Float8(f64::from_bits(u64::from_be_bytes(fixed(bytes)?))),
        OID_TEXT | OID_VARCHAR | OID_BPCHAR | OID_NAME | OID_CHAR => Datum::Text(
            std::str::from_utf8(bytes)
                .map_err(|_| PgWireError::InvalidUtf8)?
                .to_owned(),
        ),
        OID_BYTEA => Datum::Bytea(bytes.to_vec()),
        OID_NUMERIC => Datum::Numeric(decode_numeric(bytes)?),
        OID_DATE => Datum::Date(Date::from_days(i32::from_be_bytes(fixed(bytes)?))),
        OID_TIME => Datum::Time(
            Time::from_micros(i64::from_be_bytes(fixed(bytes)?))
                .map_err(|_| PgWireError::Protocol("invalid time value"))?,
        ),
        OID_TIMETZ => {
            require_len(bytes, 12)?;
            let micros = i64::from_be_bytes(fixed(&bytes[..8])?);
            let zone_west = i32::from_be_bytes(fixed(&bytes[8..12])?);
            let offset = zone_west
                .checked_neg()
                .ok_or(PgWireError::Protocol("invalid timetz value"))?;
            Datum::TimeTz(
                TimeTz::from_micros(micros, offset)
                    .map_err(|_| PgWireError::Protocol("invalid timetz value"))?,
            )
        }
        OID_TIMESTAMP => {
            Datum::Timestamp(Timestamp::from_micros(i64::from_be_bytes(fixed(bytes)?)))
        }
        OID_TIMESTAMPTZ => {
            Datum::TimestampTz(TimestampTz::from_micros(i64::from_be_bytes(fixed(bytes)?)))
        }
        OID_INTERVAL => {
            require_len(bytes, 16)?;
            let micros = i64::from_be_bytes(fixed(&bytes[..8])?);
            let days = i32::from_be_bytes(fixed(&bytes[8..12])?);
            let months = i32::from_be_bytes(fixed(&bytes[12..16])?);
            Datum::Interval(Interval::new(months, days, micros))
        }
        OID_UUID => Datum::Uuid(Uuid::from_bytes(fixed(bytes)?)),
        _ => return Err(PgWireError::Protocol("unsupported parameter type OID")),
    };
    Ok(datum)
}

fn fixed<const N: usize>(bytes: &[u8]) -> Result<[u8; N], PgWireError> {
    bytes
        .try_into()
        .map_err(|_| PgWireError::Protocol("invalid binary parameter length"))
}

fn require_len(bytes: &[u8], len: usize) -> Result<(), PgWireError> {
    if bytes.len() == len {
        Ok(())
    } else {
        Err(PgWireError::Protocol("invalid binary parameter length"))
    }
}

fn nested_array(dimensions: &[usize], elements: &mut impl Iterator<Item = Datum>) -> Datum {
    match dimensions {
        [] => Datum::Array(Vec::new()),
        [count] => Datum::Array(elements.take(*count).collect()),
        [count, rest @ ..] => {
            Datum::Array((0..*count).map(|_| nested_array(rest, elements)).collect())
        }
    }
}

fn flatten_array<'a>(
    items: &'a [Datum],
    out: &mut Vec<Option<&'a Datum>>,
) -> Result<Vec<usize>, PgWireError> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    if items.iter().any(|item| matches!(item, Datum::Array(_))) {
        if items.iter().any(|item| !matches!(item, Datum::Array(_))) {
            return Err(PgWireError::Protocol("ragged array"));
        }
        let mut child_shape: Option<Vec<usize>> = None;
        for item in items {
            let Datum::Array(child) = item else {
                return Err(PgWireError::Protocol("ragged array"));
            };
            let shape = flatten_array(child, out)?;
            match &child_shape {
                None => child_shape = Some(shape),
                Some(existing) if existing == &shape => {}
                Some(_) => return Err(PgWireError::Protocol("ragged array")),
            }
        }
        let mut shape = vec![items.len()];
        if let Some(child) = child_shape {
            if child.is_empty() {
                shape.push(0);
            } else {
                shape.extend(child);
            }
        }
        Ok(shape)
    } else {
        for item in items {
            out.push(match item {
                Datum::Null => None,
                other => Some(other),
            });
        }
        Ok(vec![items.len()])
    }
}

fn encode_binary_array(items: &[Datum], depth: usize) -> Result<Vec<u8>, PgWireError> {
    let mut flat = Vec::new();
    let shape = flatten_array(items, &mut flat)?;
    let mut element_oid = None;
    for item in flat.iter().flatten() {
        let oid = item.type_oid();
        if oid == OID_INVALID {
            return Err(PgWireError::Protocol("array element has no type"));
        }
        match element_oid {
            None => element_oid = Some(oid),
            Some(existing) if existing == oid => {}
            Some(_) => {
                return Err(PgWireError::Protocol("array elements have mixed types"));
            }
        }
    }
    let element_oid = element_oid.unwrap_or(OID_TEXT);
    let mut encoded = Vec::with_capacity(flat.len());
    for item in &flat {
        encoded.push(match item {
            None => None,
            Some(item) => Some(encode_binary(item, depth + 1)?),
        });
    }
    let mut dimensions = Vec::with_capacity(shape.len());
    for &length in &shape {
        let upper = i32::try_from(length)
            .map_err(|_| PgWireError::Protocol("array dimension is too large"))?;
        dimensions.push(
            ArrayDimension::new(1, upper)
                .map_err(|_| PgWireError::Protocol("invalid array dimension"))?,
        );
    }
    let refs: Vec<Option<&[u8]>> = encoded.iter().map(|value| value.as_deref()).collect();
    encode_array_binary(element_oid, &dimensions, &refs)
}

/// A decoded binary array.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BinaryArray {
    /// OID of the array element type.
    pub element_oid: u32,
    /// Dimensions with their lower bounds.
    pub dimensions: Vec<ArrayDimension>,
    /// Flattened elements; `None` is SQL `NULL`.
    pub elements: Vec<Option<Vec<u8>>>,
    /// Whether the sender marked the array as containing NULLs.
    pub has_null: bool,
}

/// Encodes a binary array from dimensions and already-encoded elements.
///
/// # Errors
///
/// Returns [`PgWireError::Protocol`] when the dimensions exceed
/// [`MAX_ARRAY_DIMENSIONS`], overflow, or do not match the element count.
pub fn encode_array_binary(
    element_oid: u32,
    dimensions: &[ArrayDimension],
    elements: &[Option<&[u8]>],
) -> Result<Vec<u8>, PgWireError> {
    if dimensions.len() > MAX_ARRAY_DIMENSIONS {
        return Err(PgWireError::Protocol("too many array dimensions"));
    }
    let mut expected: usize = if dimensions.is_empty() { 0 } else { 1 };
    for dimension in dimensions {
        expected = expected
            .checked_mul(dimension.length())
            .ok_or(PgWireError::Protocol("array dimensions overflow"))?;
    }
    if expected != elements.len() {
        return Err(PgWireError::Protocol(
            "array element count does not match dimensions",
        ));
    }

    let has_null = elements.iter().any(Option::is_none);
    let mut out = Vec::new();
    out.extend_from_slice(
        &i32::try_from(dimensions.len())
            .map_err(|_| PgWireError::Protocol("too many array dimensions"))?
            .to_be_bytes(),
    );
    out.extend_from_slice(&(if has_null { 1i32 } else { 0i32 }).to_be_bytes());
    out.extend_from_slice(&(element_oid as i32).to_be_bytes());
    for dimension in dimensions {
        out.extend_from_slice(
            &i32::try_from(dimension.length())
                .map_err(|_| PgWireError::Protocol("array dimension is too large"))?
                .to_be_bytes(),
        );
        out.extend_from_slice(&dimension.lower.to_be_bytes());
    }
    for element in elements {
        match element {
            None => out.extend_from_slice(&(-1i32).to_be_bytes()),
            Some(bytes) => {
                let len = i32::try_from(bytes.len()).unwrap_or(i32::MAX);
                out.extend_from_slice(&len.to_be_bytes());
                out.extend_from_slice(&bytes[..len as usize]);
            }
        }
    }
    Ok(out)
}

/// Decodes a binary array.
///
/// # Errors
///
/// Returns [`PgWireError::Protocol`] for malformed headers, unsupported
/// dimension counts, dimension overflow, or truncated elements.
pub fn decode_array_binary(bytes: &[u8]) -> Result<BinaryArray, PgWireError> {
    let mut reader = PayloadReader::new(bytes);
    let ndim = reader.i32()?;
    if ndim < 0 || ndim as usize > MAX_ARRAY_DIMENSIONS {
        return Err(PgWireError::Protocol("invalid array dimension count"));
    }
    let flags = reader.i32()?;
    let element_oid = reader.i32()? as u32;
    let mut dimensions = Vec::with_capacity(ndim as usize);
    let mut count = if ndim == 0 { 0 } else { 1usize };
    for _ in 0..ndim {
        let length = reader.i32()?;
        if length < 0 {
            return Err(PgWireError::Protocol("negative array dimension length"));
        }
        let lower = reader.i32()?;
        let upper = i64::from(lower) + i64::from(length) - 1;
        let upper = i32::try_from(upper)
            .map_err(|_| PgWireError::Protocol("array dimension bounds overflow"))?;
        dimensions.push(
            ArrayDimension::new(lower, upper)
                .map_err(|_| PgWireError::Protocol("invalid array dimension"))?,
        );
        count = count
            .checked_mul(length as usize)
            .ok_or(PgWireError::Protocol("array element count overflow"))?;
    }
    if count > bytes.len() / 4 {
        return Err(PgWireError::Protocol("array element count exceeds payload"));
    }
    let mut elements = Vec::with_capacity(count);
    for _ in 0..count {
        let len = reader.i32()?;
        if len == -1 {
            elements.push(None);
        } else if len < 0 {
            return Err(PgWireError::Protocol("invalid array element length"));
        } else {
            elements.push(Some(reader.take(len as usize)?.to_vec()));
        }
    }
    reader.finish()?;
    Ok(BinaryArray {
        element_oid,
        dimensions,
        elements,
        has_null: flags != 0,
    })
}

fn encode_numeric(value: &Numeric) -> Result<Vec<u8>, PgWireError> {
    let scale = value.scale();
    if scale < 0 {
        return Err(PgWireError::Protocol("negative numeric scale"));
    }
    let scale = scale as usize;
    let coefficient = value.coefficient();
    let negative = coefficient < 0;
    let digits = coefficient.unsigned_abs().to_string();
    let decimal = digits.len() as i64 - scale as i64;
    let integer_end = if decimal > 0 {
        (decimal as usize).min(digits.len())
    } else {
        0
    };
    let integer_part = &digits[..integer_end];

    let mut fraction = String::new();
    if decimal < 0 {
        fraction.push_str(&"0".repeat((-decimal) as usize));
    }
    fraction.push_str(&digits[integer_end..]);

    let mut groups: Vec<i16> = Vec::new();
    if !integer_part.is_empty() {
        let pad = (4 - integer_part.len() % 4) % 4;
        let mut padded = String::with_capacity(pad + integer_part.len());
        padded.push_str(&"0".repeat(pad));
        padded.push_str(integer_part);
        for chunk in padded.as_bytes().chunks(4) {
            groups.push(group_from_digits(chunk));
        }
    }
    let mut weight = groups.len() as i32 - 1;
    if !fraction.is_empty() {
        let pad = (4 - fraction.len() % 4) % 4;
        fraction.push_str(&"0".repeat(pad));
        for chunk in fraction.as_bytes().chunks(4) {
            groups.push(group_from_digits(chunk));
        }
    }

    while groups.last() == Some(&0) {
        groups.pop();
    }
    if let Some(first) = groups.iter().position(|&group| group != 0) {
        groups.drain(..first);
        weight -= first as i32;
    }
    if groups.is_empty() {
        weight = 0;
    }

    let ndigits = i16::try_from(groups.len())
        .map_err(|_| PgWireError::Protocol("numeric has too many digits"))?;
    let weight = i16::try_from(weight)
        .map_err(|_| PgWireError::Protocol("numeric weight is out of range"))?;
    let sign: i16 = if negative { 0x4000 } else { 0 };

    let mut out = Vec::with_capacity(8 + groups.len() * 2);
    out.extend_from_slice(&ndigits.to_be_bytes());
    out.extend_from_slice(&weight.to_be_bytes());
    out.extend_from_slice(&sign.to_be_bytes());
    out.extend_from_slice(&value.scale().to_be_bytes());
    for group in groups {
        out.extend_from_slice(&group.to_be_bytes());
    }
    Ok(out)
}

fn group_from_digits(digits: &[u8]) -> i16 {
    digits
        .iter()
        .fold(0i16, |acc, &digit| acc * 10 + i16::from(digit - b'0'))
}

fn decode_numeric(bytes: &[u8]) -> Result<Numeric, PgWireError> {
    let mut reader = PayloadReader::new(bytes);
    let ndigits = reader.i16()?;
    if ndigits < 0 {
        return Err(PgWireError::Protocol("negative numeric digit count"));
    }
    let weight = reader.i16()?;
    let sign = reader.i16()? as u16;
    let dscale = reader.i16()?;
    if dscale < 0 {
        return Err(PgWireError::Protocol("negative numeric display scale"));
    }
    let mut groups = Vec::with_capacity(ndigits as usize);
    for _ in 0..ndigits {
        let group = reader.i16()?;
        if !(0..=9999).contains(&group) {
            return Err(PgWireError::Protocol("invalid numeric digit group"));
        }
        groups.push(group);
    }
    reader.finish()?;

    let negative = match sign {
        0x0000 => false,
        0x4000 => true,
        0xC000 => return Err(PgWireError::Protocol("NaN numeric is not supported")),
        0xD000 | 0xF000 => {
            return Err(PgWireError::Protocol("infinite numeric is not supported"));
        }
        _ => return Err(PgWireError::Protocol("invalid numeric sign")),
    };

    let mut integer = String::new();
    if weight >= 0 {
        for index in 0..=weight as usize {
            let group = groups.get(index).copied().unwrap_or(0);
            if index == 0 {
                integer.push_str(&group.to_string());
            } else {
                integer.push_str(&format!("{group:04}"));
            }
        }
        if integer.is_empty() {
            integer.push('0');
        }
    } else {
        integer.push('0');
    }

    let mut fraction = String::new();
    let start = (i32::from(weight) + 1).max(0) as usize;
    for &group in groups.iter().skip(start) {
        fraction.push_str(&format!("{group:04}"));
    }
    let dscale = dscale as usize;
    if fraction.len() < dscale {
        fraction.push_str(&"0".repeat(dscale - fraction.len()));
    } else {
        fraction.truncate(dscale);
    }

    let mut text = String::new();
    if negative {
        text.push('-');
    }
    text.push_str(&integer);
    if dscale > 0 {
        text.push('.');
        text.push_str(&fraction);
    }
    Numeric::parse(&text).map_err(|_| PgWireError::Protocol("numeric value is out of range"))
}

/// Encodes a row whose columns are datums directly into `out`, applying
/// `formats` per column.
///
/// A `None` column and [`Datum::Null`] both encode as SQL `NULL`.
///
/// `scratch` is reused across calls to avoid reallocating the text rendering
/// buffer for every row; callers encoding many rows should clear it between
/// rows (the encoder clears it itself before each value).
///
/// For all-text rows the frame is written straight into `out` with no
/// per-column heap allocations. Rows containing binary columns take a
/// two-phase path that pre-encodes every value, so an encoding error never
/// leaves a partially written `DataRow` frame in `out`.
///
/// # Errors
///
/// Propagates errors from [`encode_parameter`] / binary encoding. On error in
/// the binary/mixed path, `out` is left unchanged; the all-text path is
/// infallible because text rendering into a `String` cannot fail.
pub fn data_row_from_datums_into(
    out: &mut Vec<u8>,
    values: &[Option<&Datum>],
    formats: &ColumnFormats,
    scratch: &mut String,
) -> Result<(), PgWireError> {
    let count = values.len().min(i16::MAX as usize);

    // Resolve the format of every encoded column. The simple-query and most
    // OLTP paths are all text; handle that with a single direct pass.
    let all_text = (0..count).all(|index| formats.get(index) == FormatCode::Text);
    if all_text {
        encode_text_data_row_into(out, &values[..count], scratch);
        return Ok(());
    }

    // Binary/mixed formats: pre-encode so we do not emit a partial DataRow on
    // error, then frame through the shared byte-slice encoder.
    let mut encoded: Vec<Option<Vec<u8>>> = Vec::with_capacity(count);
    for (index, value) in values.iter().take(count).enumerate() {
        encoded.push(match value {
            None => None,
            Some(value) => encode_parameter(value, formats.get(index))?,
        });
    }
    let columns: Vec<Option<&[u8]>> = encoded.iter().map(|value| value.as_deref()).collect();
    data_row_into(out, &columns);
    Ok(())
}

/// Writes one all-text `DataRow` frame directly into `out`, rendering values
/// into the reusable `scratch` buffer.
fn encode_text_data_row_into(
    out: &mut Vec<u8>,
    values: &[Option<&Datum>],
    scratch: &mut String,
) {
    // Cheap sizing hints so a standalone (empty) output buffer and a fresh
    // scratch string do not grow one reallocation per column. When the caller
    // already provides warmed buffers these are no-ops.
    out.reserve(7 + values.len() * 16);
    scratch.reserve(32);
    let start = out.len();
    out.push(b'D');
    out.extend_from_slice(&0i32.to_be_bytes()); // length placeholder
    out.extend_from_slice(&(values.len() as i16).to_be_bytes());
    for value in values {
        let Some(datum) = value else {
            out.extend_from_slice(&(-1i32).to_be_bytes());
            continue;
        };
        if datum.is_null() {
            out.extend_from_slice(&(-1i32).to_be_bytes());
            continue;
        }
        scratch.clear();
        // Rendering a `Datum` into a `String` is infallible.
        let _ = std::fmt::Write::write_fmt(scratch, format_args!("{datum}"));
        let bytes = scratch.as_bytes();
        let len = i32::try_from(bytes.len()).unwrap_or(i32::MAX);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&bytes[..len as usize]);
    }
    let msg_len = i32::try_from(out.len() - start - 1).unwrap_or(i32::MAX);
    out[start + 1..start + 5].copy_from_slice(&msg_len.to_be_bytes());
}

/// Encodes a row whose columns are datums, applying `formats` per column.
///
/// A `None` column and [`Datum::Null`] both encode as SQL `NULL`.
///
/// This is a convenience wrapper around [`data_row_from_datums_into`] that
/// allocates its own output and scratch buffers. Callers encoding many rows
/// should use the `_into` variant and reuse the buffers.
///
/// # Errors
///
/// Propagates errors from [`encode_parameter`].
pub fn data_row_from_datums(
    values: &[Option<&Datum>],
    formats: &ColumnFormats,
) -> Result<Vec<u8>, PgWireError> {
    let mut out = Vec::new();
    let mut scratch = String::new();
    data_row_from_datums_into(&mut out, values, formats, &mut scratch)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(oid: u32, datum: Datum) {
        for format in [FormatCode::Text, FormatCode::Binary] {
            let encoded = encode_parameter(&datum, format)
                .unwrap()
                .unwrap_or_else(|| panic!("unexpected NULL for {datum:?}"));
            let decoded = decode_parameter(oid, format, &encoded).unwrap();
            assert_eq!(decoded, datum, "roundtrip failed for {format:?}");
        }
    }

    #[test]
    fn integer_roundtrips() {
        roundtrip(OID_INT2, Datum::Int2(-2));
        roundtrip(OID_INT4, Datum::Int4(70_000));
        roundtrip(OID_INT8, Datum::Int8(-9_000_000_000));
    }

    #[test]
    fn float_roundtrips() {
        roundtrip(OID_FLOAT4, Datum::Float4(1.5));
        roundtrip(OID_FLOAT8, Datum::Float8(-2.25));
    }

    #[test]
    fn bool_text_and_binary() {
        for text in ["t", "true", "1", "yes", "on", "TRUE"] {
            assert_eq!(
                decode_parameter(OID_BOOL, FormatCode::Text, text.as_bytes()).unwrap(),
                Datum::Bool(true)
            );
        }
        for text in ["f", "false", "0", "no", "off"] {
            assert_eq!(
                decode_parameter(OID_BOOL, FormatCode::Text, text.as_bytes()).unwrap(),
                Datum::Bool(false)
            );
        }
        assert_eq!(
            decode_parameter(OID_BOOL, FormatCode::Binary, &[2]).unwrap(),
            Datum::Bool(true)
        );
        assert!(matches!(
            decode_parameter(OID_BOOL, FormatCode::Text, b"maybe"),
            Err(PgWireError::Protocol(_))
        ));
    }

    #[test]
    fn text_and_bytea_roundtrips() {
        roundtrip(OID_TEXT, Datum::Text("hello".to_owned()));
        roundtrip(OID_BYTEA, Datum::Bytea(vec![0, 1, 2, 255]));
        assert_eq!(
            decode_parameter(OID_BYTEA, FormatCode::Text, b"\\xdeadbeef").unwrap(),
            Datum::Bytea(vec![0xde, 0xad, 0xbe, 0xef])
        );
        assert!(matches!(
            decode_parameter(OID_TEXT, FormatCode::Text, &[0xff]),
            Err(PgWireError::InvalidUtf8)
        ));
    }

    #[test]
    fn bytea_text_decodes_escapes_and_validates_input() {
        for (text, expected) in [
            ("\\x00 ff", b"\0\xff".as_slice()),
            (r" \000\377\\ ", b" \0\xff\\ ".as_slice()),
            ("", b"".as_slice()),
        ] {
            assert_eq!(
                decode_parameter(OID_BYTEA, FormatCode::Text, text.as_bytes()).unwrap(),
                Datum::Bytea(expected.to_vec())
            );
        }
        for text in [r"\q", r"\12", r"\400", "\\x0 0", "x\0y"] {
            assert!(matches!(
                decode_parameter(OID_BYTEA, FormatCode::Text, text.as_bytes()),
                Err(PgWireError::Protocol(_))
            ));
        }
        assert!(matches!(
            decode_parameter(OID_BYTEA, FormatCode::Text, &[0xff]),
            Err(PgWireError::InvalidUtf8)
        ));
        assert_eq!(
            decode_parameter(OID_BYTEA, FormatCode::Binary, &[0, 255, b'\\']).unwrap(),
            Datum::Bytea(vec![0, 255, b'\\'])
        );
        assert_eq!(
            decode_parameter(
                OID_BYTEA_ARRAY,
                FormatCode::Text,
                br#"{"\\x00 ff","\\377",NULL}"#,
            )
            .unwrap(),
            Datum::Array(vec![
                Datum::Bytea(vec![0, 255]),
                Datum::Bytea(vec![255]),
                Datum::Null,
            ])
        );
    }

    #[test]
    fn numeric_roundtrips() {
        for text in [
            "0",
            "123.45",
            "-0.0012",
            "1.500",
            "-999999999999999999999999.000001",
        ] {
            roundtrip(OID_NUMERIC, Datum::Numeric(Numeric::parse(text).unwrap()));
        }
        let encoded = encode_parameter(
            &Datum::Numeric(Numeric::parse("123.45").unwrap()),
            FormatCode::Binary,
        )
        .unwrap()
        .unwrap();
        assert_eq!(encoded, vec![0, 2, 0, 0, 0, 0, 0, 2, 0, 123, 0x11, 0x94]);
    }

    #[test]
    fn datetime_roundtrips() {
        roundtrip(OID_DATE, Datum::Date(Date::from_ymd(2024, 2, 29).unwrap()));
        roundtrip(
            OID_TIME,
            Datum::Time(Time::from_hms_micro(12, 34, 56, 789_000).unwrap()),
        );
        roundtrip(
            OID_TIMESTAMP,
            Datum::Timestamp(Timestamp::from_micros(123_456)),
        );
        roundtrip(
            OID_TIMESTAMPTZ,
            Datum::TimestampTz(TimestampTz::from_micros(-123_456)),
        );
        roundtrip(
            OID_INTERVAL,
            Datum::Interval(Interval::new(14, 3, 4_500_000)),
        );
    }

    #[test]
    fn uuid_roundtrip() {
        let uuid = Uuid::from_bytes([
            0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab,
            0xcd, 0xef,
        ]);
        roundtrip(OID_UUID, Datum::Uuid(uuid));
    }

    #[test]
    fn array_text_and_binary_roundtrips() {
        let values = Datum::Array(vec![Datum::Int4(1), Datum::Null, Datum::Int4(3)]);
        roundtrip(OID_INT4_ARRAY, values);

        let nested = Datum::Array(vec![
            Datum::Array(vec![
                Datum::Text("a".to_owned()),
                Datum::Text("b".to_owned()),
            ]),
            Datum::Array(vec![Datum::Text("c".to_owned()), Datum::Null]),
        ]);
        roundtrip(OID_TEXT_ARRAY, nested);
    }

    #[test]
    fn binary_array_header_and_bounds() {
        let bytes = encode_array_binary(
            OID_INT2,
            &[ArrayDimension::new(1, 2).unwrap()],
            &[Some(&[0, 1][..]), None],
        )
        .unwrap();
        assert_eq!(
            bytes,
            vec![
                0, 0, 0, 1, // ndim
                0, 0, 0, 1, // has null
                0, 0, 0, 21, // int2
                0, 0, 0, 2, // length
                0, 0, 0, 1, // lower bound
                0, 0, 0, 2, 0, 1, // first element
                0xff, 0xff, 0xff, 0xff, // null
            ]
        );
        let decoded = decode_array_binary(&bytes).unwrap();
        assert_eq!(decoded.element_oid, OID_INT2);
        assert!(decoded.has_null);
        assert_eq!(decoded.elements.len(), 2);
    }

    #[test]
    fn array_errors() {
        assert!(matches!(
            encode_array_binary(
                OID_INT2,
                &[ArrayDimension::new(1, 2).unwrap()],
                &[Some(&[0, 1][..])]
            ),
            Err(PgWireError::Protocol(_))
        ));
        assert!(matches!(
            decode_array_binary(&[0, 0, 0, 1, 0, 0, 0, 0]),
            Err(PgWireError::Protocol(_))
        ));
        let ragged = Datum::Array(vec![Datum::Array(vec![Datum::Int4(1)]), Datum::Int4(2)]);
        assert!(matches!(
            encode_parameter(&ragged, FormatCode::Binary),
            Err(PgWireError::Protocol(_))
        ));
        let mixed = Datum::Array(vec![Datum::Int4(1), Datum::Text("x".to_owned())]);
        assert!(matches!(
            encode_parameter(&mixed, FormatCode::Binary),
            Err(PgWireError::Protocol(_))
        ));
    }

    #[test]
    fn null_and_unsupported_values() {
        assert_eq!(
            encode_parameter(&Datum::Null, FormatCode::Text).unwrap(),
            None
        );
        assert!(matches!(
            encode_parameter(&Datum::Json("{}".to_owned()), FormatCode::Binary),
            Err(PgWireError::Protocol(_))
        ));
        assert!(matches!(
            decode_parameter(OID_INVALID, FormatCode::Text, b"1"),
            Err(PgWireError::Protocol(_))
        ));
        assert!(matches!(
            decode_parameter(OID_INT4, FormatCode::Binary, &[0, 1]),
            Err(PgWireError::Protocol(_))
        ));
    }

    #[test]
    fn format_lists_apply_to_data_rows() {
        let values = [Some(&Datum::Int4(1)), Some(&Datum::Int4(2))];
        let formats = ColumnFormats::new(vec![FormatCode::Text, FormatCode::Binary]);
        let row = data_row_from_datums(&values, &formats).unwrap();
        assert_eq!(
            row,
            vec![
                b'D', 0, 0, 0, 19, 0, 2, 0, 0, 0, 1, b'1', 0, 0, 0, 4, 0, 0, 0, 2
            ]
        );
    }

    #[test]
    fn data_row_into_text_matches_builder_with_nulls() {
        let values: [Option<&Datum>; 4] = [
            Some(&Datum::Int4(42)),
            Some(&Datum::Text("hello".to_owned())),
            None,
            Some(&Datum::Null),
        ];
        let formats = ColumnFormats::all_text();
        let expected = data_row_from_datums(&values, &formats).unwrap();

        let mut out = Vec::new();
        let mut scratch = String::new();
        data_row_from_datums_into(&mut out, &values, &formats, &mut scratch).unwrap();
        assert_eq!(out, expected);

        // Reusing the output and scratch buffers across rows must concatenate
        // independent, byte-identical frames.
        let mut reused = Vec::new();
        let mut reused_scratch = String::new();
        for _ in 0..3 {
            data_row_from_datums_into(
                &mut reused,
                &values,
                &formats,
                &mut reused_scratch,
            )
            .unwrap();
        }
        let mut repeated = Vec::new();
        for _ in 0..3 {
            repeated.extend_from_slice(&expected);
        }
        assert_eq!(reused, repeated);
    }

    #[test]
    fn data_row_into_mixed_formats_matches_builder() {
        let values = [Some(&Datum::Int4(1)), Some(&Datum::Int4(2))];
        let formats = ColumnFormats::new(vec![FormatCode::Text, FormatCode::Binary]);
        let expected = data_row_from_datums(&values, &formats).unwrap();

        let mut out = Vec::new();
        let mut scratch = String::new();
        data_row_from_datums_into(&mut out, &values, &formats, &mut scratch).unwrap();
        assert_eq!(out, expected);
    }

    #[test]
    fn data_row_into_appends_to_existing_buffer() {
        let values = [Some(&Datum::Int4(7))];
        let formats = ColumnFormats::all_text();
        let expected = data_row_from_datums(&values, &formats).unwrap();

        // Prefix bytes must be preserved and the frame length backpatched
        // relative to the append position.
        let mut out = b"prefix".to_vec();
        let mut scratch = String::new();
        data_row_from_datums_into(&mut out, &values, &formats, &mut scratch).unwrap();
        assert_eq!(&out[..6], b"prefix");
        assert_eq!(&out[6..], expected.as_slice());
    }
}
