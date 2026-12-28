//! Size formatting, parsing and sizing functions.

use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{OID_INT4, OID_INT8, OID_NUMERIC, OID_OID, OID_TEXT};

use crate::error::FuncError;
use crate::registry::{Registry, scalar};

/// One unit of PostgreSQL's `pg_size_pretty` ladder.
struct SizeUnit {
    /// Unit name.
    name: &'static str,
    /// Upper limit before switching to the next unit.
    limit: u64,
    /// Whether values in this unit are rounded.
    round: bool,
    /// `log2` of the number of bytes in this unit.
    unitbits: u8,
}

/// The units used by `pg_size_pretty`, all powers of two.
const SIZE_UNITS: [SizeUnit; 6] = [
    SizeUnit {
        name: "bytes",
        limit: 10 * 1024,
        round: false,
        unitbits: 0,
    },
    SizeUnit {
        name: "kB",
        limit: 20 * 1024 - 1,
        round: true,
        unitbits: 10,
    },
    SizeUnit {
        name: "MB",
        limit: 20 * 1024 - 1,
        round: true,
        unitbits: 20,
    },
    SizeUnit {
        name: "GB",
        limit: 20 * 1024 - 1,
        round: true,
        unitbits: 30,
    },
    SizeUnit {
        name: "TB",
        limit: 20 * 1024 - 1,
        round: true,
        unitbits: 40,
    },
    SizeUnit {
        name: "PB",
        limit: 20 * 1024 - 1,
        round: true,
        unitbits: 50,
    },
];

/// Registers size functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    scalar(
        registry,
        "pg_size_pretty",
        &[OID_INT8],
        OID_TEXT,
        true,
        pg_size_pretty_int8,
    )?;
    scalar(
        registry,
        "pg_size_pretty",
        &[OID_NUMERIC],
        OID_TEXT,
        true,
        pg_size_pretty_numeric,
    )?;
    scalar(
        registry,
        "pg_size_bytes",
        &[OID_TEXT],
        OID_INT8,
        true,
        pg_size_bytes,
    )?;
    scalar(
        registry,
        "pg_column_size",
        &[crate::registry::OID_ANY],
        OID_INT4,
        true,
        pg_column_size,
    )?;
    for (name, args) in [
        ("pg_tablespace_size", &[OID_OID][..]),
        ("pg_tablespace_size", &[OID_TEXT]),
        ("pg_relation_size", &[OID_OID]),
        ("pg_relation_size", &[OID_OID, OID_TEXT]),
    ] {
        registry.register_builtin(
            name,
            args,
            OID_INT8,
            crate::function::FunctionKind::Scalar,
            crate::function::Volatility::Stable,
            true,
            crate::function::Implementation::Scalar(missing_storage),
        )?;
    }
    scalar(
        registry,
        "pg_relation_size",
        &[OID_TEXT],
        OID_INT8,
        true,
        relation_size,
    )?;
    scalar(
        registry,
        "pg_total_relation_size",
        &[OID_TEXT],
        OID_INT8,
        true,
        relation_size,
    )?;
    scalar(
        registry,
        "pg_total_relation_size",
        &[OID_OID],
        OID_INT8,
        true,
        relation_size,
    )?;
    scalar(
        registry,
        "pg_total_relation_size",
        &[rusty_types::oid::OID_REGCLASS],
        OID_INT8,
        true,
        relation_size,
    )?;
    scalar(
        registry,
        "pg_database_size",
        &[OID_TEXT],
        OID_INT8,
        true,
        live_storage,
    )?;
    scalar(
        registry,
        "pg_database_size",
        &[OID_OID],
        OID_INT8,
        true,
        live_storage,
    )?;
    scalar(
        registry,
        "pg_table_size",
        &[OID_TEXT],
        OID_INT8,
        true,
        relation_size,
    )?;
    scalar(
        registry,
        "pg_table_size",
        &[OID_OID],
        OID_INT8,
        true,
        relation_size,
    )?;
    scalar(
        registry,
        "pg_table_size",
        &[rusty_types::oid::OID_REGCLASS],
        OID_INT8,
        true,
        relation_size,
    )?;
    scalar(
        registry,
        "pg_indexes_size",
        &[OID_TEXT],
        OID_INT8,
        true,
        relation_size,
    )?;
    scalar(
        registry,
        "pg_indexes_size",
        &[OID_OID],
        OID_INT8,
        true,
        relation_size,
    )?;
    scalar(
        registry,
        "pg_indexes_size",
        &[rusty_types::oid::OID_REGCLASS],
        OID_INT8,
        true,
        relation_size,
    )?;
    Ok(())
}

/// Extracts an `int8` argument.
fn int8_arg(args: &[Datum], index: usize) -> Result<i64, FuncError> {
    match args.get(index) {
        Some(Datum::Int8(value)) => Ok(*value),
        other => Err(FuncError::InvalidArgument(match other {
            Some(value) => format!("expected bigint, got {}", value.type_name()),
            None => "missing bigint argument".to_owned(),
        })),
    }
}

/// Extracts a text argument.
fn text_arg(args: &[Datum], index: usize) -> Result<&str, FuncError> {
    match args.get(index) {
        Some(Datum::Text(value)) => Ok(value),
        other => Err(FuncError::InvalidArgument(match other {
            Some(value) => format!("expected text, got {}", value.type_name()),
            None => "missing text argument".to_owned(),
        })),
    }
}

/// Rounds half away from zero, as PostgreSQL's `pg_size_pretty` does.
fn half_rounded(value: i128) -> i128 {
    if value == i128::MIN {
        return value / 2;
    }
    (value + if value < 0 { -1 } else { 1 }) / 2
}

/// Formats a byte count with PostgreSQL's unit ladder.
fn pretty(mut size: i128) -> String {
    for (index, unit) in SIZE_UNITS.iter().enumerate() {
        let absolute = size.unsigned_abs();
        if index + 1 == SIZE_UNITS.len() || absolute < u128::from(unit.limit) {
            if unit.round {
                size = half_rounded(size);
            }
            return format!("{size} {}", unit.name);
        }
        let next = &SIZE_UNITS[index + 1];
        let bits = next.unitbits - unit.unitbits - u8::from(next.round) + u8::from(unit.round);
        size /= 1_i128 << bits;
    }
    format!("{size} bytes")
}

/// `pg_size_pretty(bigint)`.
fn pg_size_pretty_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text(pretty(i128::from(int8_arg(args, 0)?))))
}

/// `pg_size_pretty(numeric)`.
///
/// The numeric is truncated toward zero to an `i128`; values outside that
/// range report overflow.
fn pg_size_pretty_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = match args.first() {
        Some(Datum::Numeric(value)) => value,
        other => {
            return Err(FuncError::InvalidArgument(match other {
                Some(value) => format!("expected numeric, got {}", value.type_name()),
                None => "missing numeric argument".to_owned(),
            }));
        }
    };
    let integer = value.to_string();
    let integer = integer.split('.').next().unwrap_or("0");
    let size: i128 = integer.parse().map_err(|_| FuncError::Overflow)?;
    Ok(Datum::Text(pretty(size)))
}

/// Splits `10 MB` into its numeric prefix and unit.
fn split_size(input: &str) -> Option<(&str, &str)> {
    let text = input.trim();
    let bytes = text.as_bytes();
    let mut index = 0;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        index += 1;
    }
    let digits_start = index;
    while bytes.get(index).is_some_and(u8::is_ascii_digit) {
        index += 1;
    }
    let mut saw_digit = index > digits_start;
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let fraction_start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        saw_digit |= index > fraction_start;
    }
    if !saw_digit {
        return None;
    }
    if matches!(bytes.get(index), Some(b'e' | b'E')) {
        let mut exponent = index + 1;
        if matches!(bytes.get(exponent), Some(b'+' | b'-')) {
            exponent += 1;
        }
        let exponent_start = exponent;
        while bytes.get(exponent).is_some_and(u8::is_ascii_digit) {
            exponent += 1;
        }
        if exponent > exponent_start {
            index = exponent;
        }
    }
    Some((&text[..index], text[index..].trim()))
}

/// Returns the byte multiplier for a unit name.
fn unit_multiplier(unit: &str) -> Option<i64> {
    let multiplier = match unit.to_ascii_lowercase().as_str() {
        "" | "bytes" | "b" => 1,
        "kb" => 1024,
        "mb" => 1024 * 1024,
        "gb" => 1024 * 1024 * 1024,
        "tb" => 1024_i64.pow(4),
        "pb" => 1024_i64.pow(5),
        _ => return None,
    };
    Some(multiplier)
}

/// `pg_size_bytes(text)`.
fn pg_size_bytes(args: &[Datum]) -> Result<Datum, FuncError> {
    let input = text_arg(args, 0)?;
    let (number, unit) = split_size(input)
        .ok_or_else(|| FuncError::InvalidArgument(format!("invalid size: \"{input}\"")))?;
    let value = Numeric::parse(number)
        .map_err(|_| FuncError::InvalidArgument(format!("invalid size: \"{input}\"")))?;
    let multiplier = unit_multiplier(unit).ok_or_else(|| {
        FuncError::InvalidArgument(format!(
            "invalid size: \"{input}\": invalid size unit: \"{unit}\""
        ))
    })?;
    let scaled = value
        .checked_mul(&Numeric::from_i64(multiplier))
        .map_err(|_| FuncError::Overflow)?;
    crate::cast::cast(&Datum::Numeric(scaled), OID_INT8)
}

/// Estimates the stored size of a datum in bytes.
///
/// Fixed-width types use their PostgreSQL widths. Varlena types are estimated
/// as a four-byte header plus their text or binary payload, and arrays add a
/// header plus their elements.
fn datum_size(value: &Datum) -> usize {
    match value {
        Datum::Null => 0,
        Datum::Bool(_) => 1,
        Datum::Int2(_) => 2,
        Datum::Int4(_) | Datum::Oid(_) | Datum::Float4(_) | Datum::Date(_) => 4,
        Datum::Int8(_)
        | Datum::Float8(_)
        | Datum::Money(_)
        | Datum::Time(_)
        | Datum::Timestamp(_)
        | Datum::TimestampTz(_)
        | Datum::PgLsn(_)
        | Datum::Xid8(_) => 8,
        Datum::Interval(_) => 16,
        Datum::Uuid(_) => 16,
        Datum::MacAddr(_) => 6,
        Datum::Text(text) => 4 + text.len(),
        Datum::Bytea(bytes) => 4 + bytes.len(),
        Datum::Json(text) | Datum::Jsonb(text) => 4 + text.len(),
        Datum::Numeric(value) => 4 + value.to_string().len(),
        Datum::Array(items) => 12 + items.iter().map(datum_size).sum::<usize>(),
        Datum::Range(range) => 4 + range.to_string().len(),
        Datum::Multirange(range) => 4 + range.to_string().len(),
        Datum::Inet(address) => 4 + address_bytes(address.address()),
        Datum::Cidr(address) => 4 + address_bytes(address.address()),
        Datum::TsVector(vector) => 4 + vector.to_string().len(),
        Datum::TsQuery(query) => 4 + query.to_string().len(),
        Datum::Xml(xml) => 4 + xml.as_str().len(),
        other => 4 + other.to_string().len(),
    }
}

/// Returns the address width of an IP address.
fn address_bytes(address: std::net::IpAddr) -> usize {
    match address {
        std::net::IpAddr::V4(_) => 4,
        std::net::IpAddr::V6(_) => 16,
    }
}

/// `pg_column_size(any)`.
fn pg_column_size(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = args.first().unwrap_or(&Datum::Null);
    i32::try_from(datum_size(value))
        .map(Datum::Int4)
        .map_err(|_| FuncError::Overflow)
}

/// `pg_tablespace_size` and `pg_relation_size`.
///
/// The storage layer is owned by the server, so the registry returns `NULL`.
fn missing_storage(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

/// Relation size helpers without a relation catalog.
///
/// A non-zero OID reaches the server-owned storage layer and returns `NULL`,
/// like `pg_relation_size`. Text relation names cannot be resolved without a
/// catalog; the missing-relation fallback is zero bytes, as is the invalid
/// OID `0`.
fn relation_size(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.first() {
        Some(Datum::Text(_)) => Ok(Datum::Int8(0)),
        Some(Datum::Oid(0)) => Ok(Datum::Int8(0)),
        Some(Datum::RegClass(value)) if value.0 == 0 => Ok(Datum::Int8(0)),
        _ => missing_storage(args),
    }
}

/// Database size helper without storage access.
///
/// Like [`relation_size`], a non-zero database OID reaches the server-owned
/// storage layer (`NULL`) and an unresolvable name falls back to zero bytes.
fn live_storage(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.first() {
        Some(Datum::Text(_)) => Ok(Datum::Int8(0)),
        Some(Datum::Oid(0)) => Ok(Datum::Int8(0)),
        _ => missing_storage(args),
    }
}
