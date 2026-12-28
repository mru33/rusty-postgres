//! Bare type cast functions such as `int4(smallint)`, `text(bpchar)` and
//! `date(timestamp)`, plus the `nameconcatoid` and `oidvectortypes` helpers.

use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BOOL, OID_BPCHAR, OID_BYTEA, OID_CHAR, OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INET,
    OID_INT2, OID_INT4, OID_INT8, OID_INTERVAL, OID_JSONB, OID_MONEY, OID_NAME, OID_NUMERIC,
    OID_OID, OID_OIDVECTOR, OID_TEXT, OID_TIME, OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_VARCHAR,
    OID_XML,
};

use crate::cast::cast;
use crate::error::FuncError;
use crate::function::ScalarFn;
use crate::registry::{Registry, scalar};
use crate::type_name;

/// PostgreSQL's `NAMEDATALEN`, including the terminating NUL byte.
const NAMEDATALEN: usize = 64;

/// Registers the bare type cast and helper functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    register_integer_casts(registry)?;
    register_float_and_numeric_casts(registry)?;
    register_text_and_name_casts(registry)?;
    register_datetime_casts(registry)?;

    scalar(
        registry,
        "nameconcatoid",
        &[OID_NAME, OID_OID],
        OID_NAME,
        true,
        nameconcatoid,
    )?;
    scalar(
        registry,
        "oidvectortypes",
        &[OID_OIDVECTOR],
        OID_TEXT,
        true,
        oidvectortypes,
    )?;
    Ok(())
}

/// Registers the smallint, integer and bigint cast overloads.
fn register_integer_casts(registry: &mut Registry) -> Result<(), FuncError> {
    for (arg, function) in [
        (OID_INT4, cast_to_int2 as ScalarFn),
        (OID_INT8, cast_to_int2),
        (OID_FLOAT4, cast_to_int2),
        (OID_FLOAT8, cast_to_int2),
        (OID_NUMERIC, cast_to_int2),
        (OID_BYTEA, cast_to_int2),
        (OID_JSONB, cast_to_int2),
    ] {
        scalar(registry, "int2", type_args(arg), OID_INT2, true, function)?;
    }
    for (arg, function) in [
        (OID_INT2, cast_to_int4 as ScalarFn),
        (OID_INT8, cast_to_int4),
        (OID_FLOAT4, cast_to_int4),
        (OID_FLOAT8, cast_to_int4),
        (OID_NUMERIC, cast_to_int4),
        (OID_BOOL, cast_to_int4),
        (OID_JSONB, cast_to_int4),
        (OID_BYTEA, cast_to_int4),
    ] {
        scalar(registry, "int4", type_args(arg), OID_INT4, true, function)?;
    }
    for (arg, function) in [
        (OID_INT2, cast_to_int8 as ScalarFn),
        (OID_INT4, cast_to_int8),
        (OID_FLOAT4, cast_to_int8),
        (OID_FLOAT8, cast_to_int8),
        (OID_NUMERIC, cast_to_int8),
        (OID_OID, cast_to_int8),
        (OID_JSONB, cast_to_int8),
        (OID_BYTEA, cast_to_int8),
    ] {
        scalar(registry, "int8", type_args(arg), OID_INT8, true, function)?;
    }
    Ok(())
}

/// Registers the real, double precision and numeric cast overloads.
fn register_float_and_numeric_casts(registry: &mut Registry) -> Result<(), FuncError> {
    for (arg, function) in [
        (OID_INT2, cast_to_float4 as ScalarFn),
        (OID_INT4, cast_to_float4),
        (OID_INT8, cast_to_float4),
        (OID_FLOAT8, cast_to_float4),
        (OID_NUMERIC, cast_to_float4),
        (OID_JSONB, cast_to_float4),
    ] {
        scalar(
            registry,
            "float4",
            type_args(arg),
            OID_FLOAT4,
            true,
            function,
        )?;
    }
    for (arg, function) in [
        (OID_INT2, cast_to_float8 as ScalarFn),
        (OID_INT4, cast_to_float8),
        (OID_INT8, cast_to_float8),
        (OID_FLOAT4, cast_to_float8),
        (OID_NUMERIC, cast_to_float8),
        (OID_JSONB, cast_to_float8),
    ] {
        scalar(
            registry,
            "float8",
            type_args(arg),
            OID_FLOAT8,
            true,
            function,
        )?;
    }
    for (arg, function) in [
        (OID_INT2, cast_to_numeric as ScalarFn),
        (OID_INT4, cast_to_numeric),
        (OID_INT8, cast_to_numeric),
        (OID_FLOAT4, cast_to_numeric),
        (OID_FLOAT8, cast_to_numeric),
        (OID_MONEY, cast_to_numeric),
        (OID_JSONB, cast_to_numeric),
    ] {
        scalar(
            registry,
            "numeric",
            type_args(arg),
            OID_NUMERIC,
            true,
            function,
        )?;
    }
    Ok(())
}

/// Registers the text, name and bpchar cast overloads.
fn register_text_and_name_casts(registry: &mut Registry) -> Result<(), FuncError> {
    for (arg, function) in [
        (OID_BPCHAR, text_from_bpchar as ScalarFn),
        (OID_NAME, text_from_name),
        (OID_CHAR, cast_to_text),
        (OID_INET, text_from_inet),
        (OID_BOOL, text_from_bool),
        (OID_XML, text_from_xml),
    ] {
        scalar(registry, "text", type_args(arg), OID_TEXT, true, function)?;
    }
    for (arg, function) in [
        (OID_TEXT, name_from_text as ScalarFn),
        (OID_BPCHAR, name_from_bpchar),
        (OID_VARCHAR, name_from_text),
    ] {
        scalar(registry, "name", type_args(arg), OID_NAME, true, function)?;
    }
    scalar(
        registry,
        "bpchar",
        &[OID_NAME],
        OID_BPCHAR,
        true,
        cast_to_bpchar,
    )?;
    scalar(
        registry,
        "bpchar",
        &[OID_CHAR],
        OID_BPCHAR,
        true,
        cast_to_bpchar,
    )?;
    Ok(())
}

/// Registers the date, time, timestamp and interval cast overloads.
fn register_datetime_casts(registry: &mut Registry) -> Result<(), FuncError> {
    for (arg, function) in [
        (OID_TIMESTAMP, cast_to_date as ScalarFn),
        (OID_TIMESTAMPTZ, cast_to_date),
    ] {
        scalar(registry, "date", type_args(arg), OID_DATE, true, function)?;
    }
    for (arg, function) in [
        (OID_DATE, cast_to_timestamp as ScalarFn),
        (OID_TIMESTAMPTZ, cast_to_timestamp),
    ] {
        scalar(
            registry,
            "timestamp",
            type_args(arg),
            OID_TIMESTAMP,
            true,
            function,
        )?;
    }
    for (arg, function) in [
        (OID_DATE, cast_to_timestamptz as ScalarFn),
        (OID_TIMESTAMP, cast_to_timestamptz),
    ] {
        scalar(
            registry,
            "timestamptz",
            type_args(arg),
            OID_TIMESTAMPTZ,
            true,
            function,
        )?;
    }
    for (arg, function) in [
        (OID_TIMESTAMP, cast_to_time as ScalarFn),
        (OID_TIMESTAMPTZ, cast_to_time),
        (OID_INTERVAL, cast_to_time),
    ] {
        scalar(registry, "time", type_args(arg), OID_TIME, true, function)?;
    }
    scalar(
        registry,
        "interval",
        &[OID_TIME],
        OID_INTERVAL,
        true,
        cast_to_interval,
    )?;
    Ok(())
}

/// Extracts the first argument, defaulting to NULL.
fn first_arg(args: &[Datum]) -> &Datum {
    args.first().unwrap_or(&Datum::Null)
}

/// Returns the one-element static argument-type slice for an OID.
fn type_args(oid: u32) -> &'static [u32] {
    match oid {
        OID_INT2 => &[OID_INT2],
        OID_INT4 => &[OID_INT4],
        OID_INT8 => &[OID_INT8],
        OID_FLOAT4 => &[OID_FLOAT4],
        OID_FLOAT8 => &[OID_FLOAT8],
        OID_NUMERIC => &[OID_NUMERIC],
        OID_BOOL => &[OID_BOOL],
        OID_JSONB => &[OID_JSONB],
        OID_BYTEA => &[OID_BYTEA],
        OID_OID => &[OID_OID],
        OID_MONEY => &[OID_MONEY],
        OID_BPCHAR => &[OID_BPCHAR],
        OID_TEXT => &[OID_TEXT],
        OID_NAME => &[OID_NAME],
        OID_CHAR => &[OID_CHAR],
        OID_INET => &[OID_INET],
        OID_XML => &[OID_XML],
        OID_VARCHAR => &[OID_VARCHAR],
        OID_DATE => &[OID_DATE],
        OID_TIMESTAMP => &[OID_TIMESTAMP],
        OID_TIMESTAMPTZ => &[OID_TIMESTAMPTZ],
        OID_TIME => &[OID_TIME],
        OID_INTERVAL => &[OID_INTERVAL],
        _ => &[],
    }
}

/// Extracts a text argument.
fn text_arg(args: &[Datum]) -> Result<&str, FuncError> {
    match args.first() {
        Some(Datum::Text(text)) => Ok(text),
        other => Err(FuncError::InvalidArgument(format!(
            "expected text, got {}",
            other.map_or("nothing", Datum::type_name)
        ))),
    }
}

/// `int2(value)`.
fn cast_to_int2(args: &[Datum]) -> Result<Datum, FuncError> {
    cast(first_arg(args), OID_INT2)
}

/// `int4(value)`.
fn cast_to_int4(args: &[Datum]) -> Result<Datum, FuncError> {
    cast(first_arg(args), OID_INT4)
}

/// `int8(value)`.
fn cast_to_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    cast(first_arg(args), OID_INT8)
}

/// `float4(value)`.
fn cast_to_float4(args: &[Datum]) -> Result<Datum, FuncError> {
    cast(first_arg(args), OID_FLOAT4)
}

/// `float8(value)`.
fn cast_to_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    cast(first_arg(args), OID_FLOAT8)
}

/// `numeric(value)`.
fn cast_to_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    cast(first_arg(args), OID_NUMERIC)
}

/// `text(char)`.
fn cast_to_text(args: &[Datum]) -> Result<Datum, FuncError> {
    cast(first_arg(args), OID_TEXT)
}

/// `bpchar(name)` and `bpchar(char)`.
fn cast_to_bpchar(args: &[Datum]) -> Result<Datum, FuncError> {
    cast(first_arg(args), OID_BPCHAR)
}

/// `date(value)`.
fn cast_to_date(args: &[Datum]) -> Result<Datum, FuncError> {
    cast(first_arg(args), OID_DATE)
}

/// `timestamp(value)`.
fn cast_to_timestamp(args: &[Datum]) -> Result<Datum, FuncError> {
    cast(first_arg(args), OID_TIMESTAMP)
}

/// `timestamptz(value)`.
fn cast_to_timestamptz(args: &[Datum]) -> Result<Datum, FuncError> {
    cast(first_arg(args), OID_TIMESTAMPTZ)
}

/// `time(value)`.
fn cast_to_time(args: &[Datum]) -> Result<Datum, FuncError> {
    cast(first_arg(args), OID_TIME)
}

/// `interval(time)`.
fn cast_to_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    cast(first_arg(args), OID_INTERVAL)
}

/// `name(text)` and `name(varchar)`.
fn name_from_text(args: &[Datum]) -> Result<Datum, FuncError> {
    cast(first_arg(args), OID_NAME)
}

/// `name(bpchar)`: truncate to fit `name`, then remove trailing blanks.
fn name_from_bpchar(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args)?;
    let truncated = truncate_bytes(text, NAMEDATALEN - 1);
    let trimmed = truncated.trim_end_matches(' ');
    Ok(Datum::Text(trimmed.to_owned()))
}

/// `text(bpchar)`: PostgreSQL's `rtrim1` removes trailing spaces.
fn text_from_bpchar(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args)?;
    Ok(Datum::Text(text.trim_end_matches(' ').to_owned()))
}

/// `text(name)`.
fn text_from_name(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args)?;
    Ok(Datum::Text(
        text.split('\0').next().unwrap_or("").to_owned(),
    ))
}

/// `text(inet)`: PostgreSQL's `network_show` always includes `/<prefix>`.
fn text_from_inet(args: &[Datum]) -> Result<Datum, FuncError> {
    match first_arg(args) {
        Datum::Inet(value) => Ok(Datum::Text(format!(
            "{}/{}",
            value.address(),
            value.prefix()
        ))),
        Datum::Cidr(value) => Ok(Datum::Text(format!(
            "{}/{}",
            value.address(),
            value.prefix()
        ))),
        other => Err(FuncError::InvalidArgument(format!(
            "expected inet, got {}",
            other.type_name()
        ))),
    }
}

/// `text(bool)`: PostgreSQL's `booltext` returns `true` or `false`.
fn text_from_bool(args: &[Datum]) -> Result<Datum, FuncError> {
    match first_arg(args) {
        Datum::Bool(value) => Ok(Datum::Text(
            if *value { "true" } else { "false" }.to_owned(),
        )),
        other => Err(FuncError::InvalidArgument(format!(
            "expected boolean, got {}",
            other.type_name()
        ))),
    }
}

/// `text(xml)`.
fn text_from_xml(args: &[Datum]) -> Result<Datum, FuncError> {
    match first_arg(args) {
        Datum::Xml(value) => Ok(Datum::Text(value.as_str().to_owned())),
        other => Err(FuncError::InvalidArgument(format!(
            "expected xml, got {}",
            other.type_name()
        ))),
    }
}

/// Truncates a string to at most `max_bytes` bytes on a character boundary.
fn truncate_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// `nameconcatoid(name, oid)`: appends `_<oid>`, truncating the name part so
/// the result fits in a `name`.
fn nameconcatoid(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = match args.first() {
        Some(Datum::Text(name)) => name.split('\0').next().unwrap_or(""),
        other => {
            return Err(FuncError::InvalidArgument(format!(
                "expected name, got {}",
                other.map_or("nothing", Datum::type_name)
            )));
        }
    };
    let oid = match args.get(1) {
        Some(Datum::Oid(oid)) => *oid,
        other => {
            return Err(FuncError::InvalidArgument(format!(
                "expected oid, got {}",
                other.map_or("nothing", Datum::type_name)
            )));
        }
    };
    let suffix = format!("_{oid}");
    let max_name_bytes = NAMEDATALEN - 1 - suffix.len();
    let truncated = truncate_bytes(name, max_name_bytes);
    Ok(Datum::Text(format!("{truncated}{suffix}")))
}

/// `oidvectortypes(oidvector)`: comma-separated SQL names of the types.
fn oidvectortypes(args: &[Datum]) -> Result<Datum, FuncError> {
    let oids = match args.first() {
        Some(Datum::OidVector(vector)) => &vector.0,
        other => {
            return Err(FuncError::InvalidArgument(format!(
                "expected oidvector, got {}",
                other.map_or("nothing", Datum::type_name)
            )));
        }
    };
    let names: Vec<String> = oids.iter().map(|oid| oid_type_name(*oid)).collect();
    Ok(Datum::Text(names.join(", ")))
}

/// Formats one type OID the way `format_type` with `FORMAT_TYPE_ALLOW_INVALID`
/// does: `-` for 0, `???` for unknown OIDs and the SQL name otherwise.
fn oid_type_name(oid: u32) -> String {
    if oid == 0 {
        return "-".to_owned();
    }
    let name = type_name(oid);
    if name != "unknown" {
        return name.to_owned();
    }
    if let Some(element) = rusty_types::typeio::array_element_oid(oid) {
        let base = type_name(element);
        if base != "unknown" {
            return format!("{base}[]");
        }
    }
    "???".to_owned()
}
