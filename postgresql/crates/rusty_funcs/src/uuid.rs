//! UUID functions.

use rusty_types::datetime::TimestampTz;
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_INT2, OID_INT4, OID_TEXT, OID_TIMESTAMPTZ, OID_UUID};
use rusty_types::uuid::Uuid;

use crate::error::FuncError;
use crate::registry::{Registry, scalar};

/// Registers UUID generators, comparisons and output.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    registry.register_builtin(
        "gen_random_uuid",
        &[],
        OID_UUID,
        crate::function::FunctionKind::Scalar,
        crate::function::Volatility::Volatile,
        true,
        crate::function::Implementation::Scalar(gen_random_uuid),
    )?;
    registry.register_builtin(
        "uuid_generate_v4",
        &[],
        OID_UUID,
        crate::function::FunctionKind::Scalar,
        crate::function::Volatility::Volatile,
        true,
        crate::function::Implementation::Scalar(gen_random_uuid),
    )?;
    registry.register_builtin(
        "uuidv4",
        &[],
        OID_UUID,
        crate::function::FunctionKind::Scalar,
        crate::function::Volatility::Volatile,
        true,
        crate::function::Implementation::Scalar(gen_random_uuid),
    )?;
    registry.register_builtin(
        "uuidv7",
        &[],
        OID_UUID,
        crate::function::FunctionKind::Scalar,
        crate::function::Volatility::Volatile,
        true,
        crate::function::Implementation::Scalar(uuidv7),
    )?;
    scalar(
        registry,
        "uuid_extract_timestamp",
        &[OID_UUID],
        OID_TIMESTAMPTZ,
        true,
        uuid_extract_timestamp,
    )?;
    scalar(
        registry,
        "uuid_extract_version",
        &[OID_UUID],
        OID_INT2,
        true,
        uuid_extract_version,
    )?;
    scalar(
        registry,
        "uuid_send",
        &[OID_UUID],
        OID_TEXT,
        true,
        uuid_send,
    )?;
    scalar(
        registry,
        "uuid_cmp",
        &[OID_UUID, OID_UUID],
        OID_INT4,
        true,
        uuid_cmp,
    )?;
    scalar(
        registry,
        "uuid_eq",
        &[OID_UUID, OID_UUID],
        OID_BOOL,
        true,
        uuid_eq,
    )?;
    scalar(
        registry,
        "uuid_ne",
        &[OID_UUID, OID_UUID],
        OID_BOOL,
        true,
        uuid_ne,
    )?;
    scalar(
        registry,
        "uuid_lt",
        &[OID_UUID, OID_UUID],
        OID_BOOL,
        true,
        uuid_lt,
    )?;
    scalar(
        registry,
        "uuid_le",
        &[OID_UUID, OID_UUID],
        OID_BOOL,
        true,
        uuid_le,
    )?;
    scalar(
        registry,
        "uuid_gt",
        &[OID_UUID, OID_UUID],
        OID_BOOL,
        true,
        uuid_gt,
    )?;
    scalar(
        registry,
        "uuid_ge",
        &[OID_UUID, OID_UUID],
        OID_BOOL,
        true,
        uuid_ge,
    )?;
    Ok(())
}

/// Extracts a UUID argument.
fn uuid_arg(args: &[Datum], index: usize) -> Result<Uuid, FuncError> {
    match args.get(index) {
        Some(Datum::Uuid(value)) => Ok(*value),
        other => Err(FuncError::InvalidArgument(match other {
            Some(value) => format!("expected uuid, got {}", value.type_name()),
            None => "missing uuid argument".to_owned(),
        })),
    }
}

/// `gen_random_uuid()` and `uuidv4()`.
fn gen_random_uuid(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Uuid(Uuid::new_v4()))
}

/// `uuidv7()`.
fn uuidv7(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Uuid(Uuid::new_v7()))
}

/// Julian day number of the Unix epoch (1970-01-01).
const UNIX_EPOCH_JDATE: i64 = 2_440_588;
/// Julian day number of the PostgreSQL epoch (2000-01-01).
const POSTGRES_EPOCH_JDATE: i64 = 2_451_545;
/// Julian day number of the Gregorian epoch (1582-10-15).
const GREGORIAN_EPOCH_JDATE: i64 = 2_299_161;
/// Microseconds in one day.
const USECS_PER_DAY: i64 = 86_400 * 1_000_000;

/// `uuid_extract_timestamp(uuid)`: extracts the timestamp embedded in a
/// version 1 or version 7 RFC 9562 UUID, returning NULL otherwise.
fn uuid_extract_timestamp(args: &[Datum]) -> Result<Datum, FuncError> {
    let uuid = uuid_arg(args, 0)?;
    let bytes = uuid.as_bytes();
    if bytes[8] & 0xc0 != 0x80 {
        return Ok(Datum::Null);
    }
    let version = bytes[6] >> 4;
    let micros = match version {
        1 => {
            let timestamp: u64 = (u64::from(bytes[0]) << 24)
                + (u64::from(bytes[1]) << 16)
                + (u64::from(bytes[2]) << 8)
                + u64::from(bytes[3])
                + (u64::from(bytes[4]) << 40)
                + (u64::from(bytes[5]) << 32)
                + (u64::from(bytes[6] & 0x0f) << 56)
                + (u64::from(bytes[7]) << 48);
            (timestamp / 10) as i64 - (POSTGRES_EPOCH_JDATE - GREGORIAN_EPOCH_JDATE) * USECS_PER_DAY
        }
        7 => {
            let timestamp: u64 = (u64::from(bytes[0]) << 40)
                + (u64::from(bytes[1]) << 32)
                + (u64::from(bytes[2]) << 24)
                + (u64::from(bytes[3]) << 16)
                + (u64::from(bytes[4]) << 8)
                + u64::from(bytes[5]);
            timestamp as i64 * 1_000 - (POSTGRES_EPOCH_JDATE - UNIX_EPOCH_JDATE) * USECS_PER_DAY
        }
        _ => return Ok(Datum::Null),
    };
    Ok(Datum::TimestampTz(TimestampTz::from_micros(micros)))
}

/// `uuid_extract_version(uuid)`: extracts the version nibble from an RFC 9562
/// variant UUID, returning NULL otherwise.
fn uuid_extract_version(args: &[Datum]) -> Result<Datum, FuncError> {
    let uuid = uuid_arg(args, 0)?;
    let bytes = uuid.as_bytes();
    if bytes[8] & 0xc0 != 0x80 {
        return Ok(Datum::Null);
    }
    Ok(Datum::Int2(i16::from(bytes[6] >> 4)))
}

/// `uuid_send(uuid)`: the canonical text form.
fn uuid_send(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text(uuid_arg(args, 0)?.to_string()))
}

/// `uuid_cmp(a, b)`.
fn uuid_cmp(args: &[Datum]) -> Result<Datum, FuncError> {
    let ordering = uuid_arg(args, 0)?.cmp(&uuid_arg(args, 1)?);
    Ok(Datum::Int4(match ordering {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }))
}

/// Defines one boolean UUID comparison.
macro_rules! uuid_compare {
    ($name:ident, $body:expr) => {
        fn $name(args: &[Datum]) -> Result<Datum, FuncError> {
            let left = uuid_arg(args, 0)?;
            let right = uuid_arg(args, 1)?;
            let predicate: fn(&Uuid, &Uuid) -> bool = $body;
            Ok(Datum::Bool(predicate(&left, &right)))
        }
    };
}

uuid_compare!(uuid_eq, |left, right| left == right);
uuid_compare!(uuid_ne, |left, right| left != right);
uuid_compare!(uuid_lt, |left, right| left < right);
uuid_compare!(uuid_le, |left, right| left <= right);
uuid_compare!(uuid_gt, |left, right| left > right);
uuid_compare!(uuid_ge, |left, right| left >= right);
