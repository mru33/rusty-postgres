//! PostgreSQL BRIN minmax-multi distance support functions.

use std::net::IpAddr;

use rusty_types::TypeError;
use rusty_types::catalog::{PgLsn, Tid};
use rusty_types::datetime::{Date, Interval, Time, TimeTz, Timestamp};
use rusty_types::datum::Datum;
use rusty_types::network::{Inet, MacAddr, MacAddr8};
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INET, OID_INT2, OID_INT4, OID_INT8, OID_INTERVAL,
    OID_MACADDR, OID_MACADDR8, OID_NUMERIC, OID_PG_LSN, OID_TID, OID_TIME, OID_TIMESTAMP,
    OID_TIMETZ, OID_UUID,
};
use rusty_types::uuid::Uuid;

use crate::error::FuncError;
use crate::registry::{Registry, scalar};

/// Microseconds in one day.
const MICROS_PER_DAY: i64 = 86_400_000_000;

/// Microseconds in one second.
const MICROS_PER_SECOND: i64 = 1_000_000;

/// PostgreSQL's `MaxHeapTuplesPerPage` for the default 8 KiB page size.
const MAX_HEAP_TUPLES_PER_PAGE: u32 = 291;

/// Registers the BRIN minmax-multi distance functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    let entries: [(&'static str, &'static [u32], crate::function::ScalarFn); 17] = [
        (
            "brin_minmax_multi_distance_int2",
            &[OID_INT2, OID_INT2],
            distance_int2,
        ),
        (
            "brin_minmax_multi_distance_int4",
            &[OID_INT4, OID_INT4],
            distance_int4,
        ),
        (
            "brin_minmax_multi_distance_int8",
            &[OID_INT8, OID_INT8],
            distance_int8,
        ),
        (
            "brin_minmax_multi_distance_float4",
            &[OID_FLOAT4, OID_FLOAT4],
            distance_float4,
        ),
        (
            "brin_minmax_multi_distance_float8",
            &[OID_FLOAT8, OID_FLOAT8],
            distance_float8,
        ),
        (
            "brin_minmax_multi_distance_numeric",
            &[OID_NUMERIC, OID_NUMERIC],
            distance_numeric,
        ),
        (
            "brin_minmax_multi_distance_tid",
            &[OID_TID, OID_TID],
            distance_tid,
        ),
        (
            "brin_minmax_multi_distance_uuid",
            &[OID_UUID, OID_UUID],
            distance_uuid,
        ),
        (
            "brin_minmax_multi_distance_date",
            &[OID_DATE, OID_DATE],
            distance_date,
        ),
        (
            "brin_minmax_multi_distance_time",
            &[OID_TIME, OID_TIME],
            distance_time,
        ),
        (
            "brin_minmax_multi_distance_interval",
            &[OID_INTERVAL, OID_INTERVAL],
            distance_interval,
        ),
        (
            "brin_minmax_multi_distance_timetz",
            &[OID_TIMETZ, OID_TIMETZ],
            distance_timetz,
        ),
        (
            "brin_minmax_multi_distance_pg_lsn",
            &[OID_PG_LSN, OID_PG_LSN],
            distance_pg_lsn,
        ),
        (
            "brin_minmax_multi_distance_macaddr",
            &[OID_MACADDR, OID_MACADDR],
            distance_macaddr,
        ),
        (
            "brin_minmax_multi_distance_macaddr8",
            &[OID_MACADDR8, OID_MACADDR8],
            distance_macaddr8,
        ),
        (
            "brin_minmax_multi_distance_inet",
            &[OID_INET, OID_INET],
            distance_inet,
        ),
        (
            "brin_minmax_multi_distance_timestamp",
            &[OID_TIMESTAMP, OID_TIMESTAMP],
            distance_timestamp,
        ),
    ];
    for (name, args, function) in entries {
        scalar(registry, name, args, OID_FLOAT8, true, function)?;
    }
    Ok(())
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

/// Extracts an `int2` argument.
fn int2_arg(args: &[Datum], index: usize) -> Result<i16, FuncError> {
    match args.get(index) {
        Some(Datum::Int2(value)) => Ok(*value),
        other => Err(wrong_type("smallint", other)),
    }
}

/// Extracts an `int4` argument.
fn int4_arg(args: &[Datum], index: usize) -> Result<i32, FuncError> {
    match args.get(index) {
        Some(Datum::Int4(value)) => Ok(*value),
        other => Err(wrong_type("integer", other)),
    }
}

/// Extracts an `int8` argument.
fn int8_arg(args: &[Datum], index: usize) -> Result<i64, FuncError> {
    match args.get(index) {
        Some(Datum::Int8(value)) => Ok(*value),
        other => Err(wrong_type("bigint", other)),
    }
}

/// Extracts a `float4` argument.
fn float4_arg(args: &[Datum], index: usize) -> Result<f32, FuncError> {
    match args.get(index) {
        Some(Datum::Float4(value)) => Ok(*value),
        other => Err(wrong_type("real", other)),
    }
}

/// Extracts a `float8` argument.
fn float8_arg(args: &[Datum], index: usize) -> Result<f64, FuncError> {
    match args.get(index) {
        Some(Datum::Float8(value)) => Ok(*value),
        other => Err(wrong_type("double precision", other)),
    }
}

/// Extracts a `numeric` argument.
fn numeric_arg<'a>(args: &'a [Datum], index: usize) -> Result<&'a Numeric, FuncError> {
    match args.get(index) {
        Some(Datum::Numeric(value)) => Ok(value),
        other => Err(wrong_type("numeric", other)),
    }
}

/// Extracts a `tid` argument.
fn tid_arg(args: &[Datum], index: usize) -> Result<Tid, FuncError> {
    match args.get(index) {
        Some(Datum::Tid(value)) => Ok(*value),
        other => Err(wrong_type("tid", other)),
    }
}

/// Extracts a `uuid` argument.
fn uuid_arg(args: &[Datum], index: usize) -> Result<Uuid, FuncError> {
    match args.get(index) {
        Some(Datum::Uuid(value)) => Ok(*value),
        other => Err(wrong_type("uuid", other)),
    }
}

/// Extracts a `date` argument.
fn date_arg(args: &[Datum], index: usize) -> Result<Date, FuncError> {
    match args.get(index) {
        Some(Datum::Date(value)) => Ok(*value),
        other => Err(wrong_type("date", other)),
    }
}

/// Extracts a `time` argument.
fn time_arg(args: &[Datum], index: usize) -> Result<Time, FuncError> {
    match args.get(index) {
        Some(Datum::Time(value)) => Ok(*value),
        other => Err(wrong_type("time without time zone", other)),
    }
}

/// Extracts a `timetz` argument.
fn timetz_arg(args: &[Datum], index: usize) -> Result<TimeTz, FuncError> {
    match args.get(index) {
        Some(Datum::TimeTz(value)) => Ok(*value),
        other => Err(wrong_type("time with time zone", other)),
    }
}

/// Extracts a `timestamp` argument.
fn timestamp_arg(args: &[Datum], index: usize) -> Result<Timestamp, FuncError> {
    match args.get(index) {
        Some(Datum::Timestamp(value)) => Ok(*value),
        other => Err(wrong_type("timestamp without time zone", other)),
    }
}

/// Extracts an `interval` argument.
fn interval_arg(args: &[Datum], index: usize) -> Result<Interval, FuncError> {
    match args.get(index) {
        Some(Datum::Interval(value)) => Ok(*value),
        other => Err(wrong_type("interval", other)),
    }
}

/// Extracts a `pg_lsn` argument.
fn pg_lsn_arg(args: &[Datum], index: usize) -> Result<PgLsn, FuncError> {
    match args.get(index) {
        Some(Datum::PgLsn(value)) => Ok(*value),
        other => Err(wrong_type("pg_lsn", other)),
    }
}

/// Extracts a `macaddr` argument.
fn macaddr_arg(args: &[Datum], index: usize) -> Result<MacAddr, FuncError> {
    match args.get(index) {
        Some(Datum::MacAddr(value)) => Ok(*value),
        other => Err(wrong_type("macaddr", other)),
    }
}

/// Extracts a `macaddr8` argument.
fn macaddr8_arg(args: &[Datum], index: usize) -> Result<MacAddr8, FuncError> {
    match args.get(index) {
        Some(Datum::MacAddr8(value)) => Ok(*value),
        other => Err(wrong_type("macaddr8", other)),
    }
}

/// Extracts an `inet` argument.
fn inet_arg(args: &[Datum], index: usize) -> Result<Inet, FuncError> {
    match args.get(index) {
        Some(Datum::Inet(value)) => Ok(*value),
        other => Err(wrong_type("inet", other)),
    }
}

/// Maps a numeric error to a function error.
fn numeric_error(error: TypeError) -> FuncError {
    match error {
        TypeError::NumericOverflow => FuncError::Overflow,
        other => FuncError::InvalidArgument(other.to_string()),
    }
}

/// Converts a numeric to `float8` like PostgreSQL's `numeric_float8`.
fn numeric_to_float8(value: &Numeric) -> Result<f64, FuncError> {
    if value.is_nan() {
        return Ok(f64::NAN);
    }
    if value.is_infinite() {
        return Ok(if value.signum() < 0 {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        });
    }
    let float: f64 = value
        .to_string()
        .parse()
        .map_err(|_| FuncError::OutOfRange("value out of range: overflow".into()))?;
    if float.is_infinite() {
        return Err(FuncError::OutOfRange("value out of range: overflow".into()));
    }
    Ok(float)
}

/// `brin_minmax_multi_distance_int2(int2, int2)`.
fn distance_int2(args: &[Datum]) -> Result<Datum, FuncError> {
    let a1 = int2_arg(args, 0)?;
    let a2 = int2_arg(args, 1)?;
    Ok(Datum::Float8(f64::from(a2) - f64::from(a1)))
}

/// `brin_minmax_multi_distance_int4(int4, int4)`.
fn distance_int4(args: &[Datum]) -> Result<Datum, FuncError> {
    let a1 = int4_arg(args, 0)?;
    let a2 = int4_arg(args, 1)?;
    Ok(Datum::Float8(f64::from(a2) - f64::from(a1)))
}

/// `brin_minmax_multi_distance_int8(int8, int8)`.
fn distance_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    let a1 = int8_arg(args, 0)?;
    let a2 = int8_arg(args, 1)?;
    Ok(Datum::Float8((a2 as f64) - (a1 as f64)))
}

/// `brin_minmax_multi_distance_float4(float4, float4)`.
fn distance_float4(args: &[Datum]) -> Result<Datum, FuncError> {
    let a1 = float4_arg(args, 0)?;
    let a2 = float4_arg(args, 1)?;
    if a1.is_nan() && a2.is_nan() {
        return Ok(Datum::Float8(0.0));
    }
    if a1.is_nan() || a2.is_nan() {
        return Ok(Datum::Float8(f64::INFINITY));
    }
    Ok(Datum::Float8(f64::from(a2) - f64::from(a1)))
}

/// `brin_minmax_multi_distance_float8(float8, float8)`.
fn distance_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let a1 = float8_arg(args, 0)?;
    let a2 = float8_arg(args, 1)?;
    if a1.is_nan() && a2.is_nan() {
        return Ok(Datum::Float8(0.0));
    }
    if a1.is_nan() || a2.is_nan() {
        return Ok(Datum::Float8(f64::INFINITY));
    }
    Ok(Datum::Float8(a2 - a1))
}

/// `brin_minmax_multi_distance_numeric(numeric, numeric)`.
fn distance_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let a1 = numeric_arg(args, 0)?;
    let a2 = numeric_arg(args, 1)?;
    let difference = a2.checked_sub(a1).map_err(numeric_error)?;
    Ok(Datum::Float8(numeric_to_float8(&difference)?))
}

/// `brin_minmax_multi_distance_tid(tid, tid)`.
fn distance_tid(args: &[Datum]) -> Result<Datum, FuncError> {
    let a1 = tid_arg(args, 0)?;
    let a2 = tid_arg(args, 1)?;
    let value1 = a1
        .block
        .wrapping_mul(MAX_HEAP_TUPLES_PER_PAGE)
        .wrapping_add(u32::from(a1.offset));
    let value2 = a2
        .block
        .wrapping_mul(MAX_HEAP_TUPLES_PER_PAGE)
        .wrapping_add(u32::from(a2.offset));
    Ok(Datum::Float8(f64::from(value2) - f64::from(value1)))
}

/// `brin_minmax_multi_distance_uuid(uuid, uuid)`.
fn distance_uuid(args: &[Datum]) -> Result<Datum, FuncError> {
    let a1 = uuid_arg(args, 0)?;
    let a2 = uuid_arg(args, 1)?;
    let bytes1 = a1.as_bytes();
    let bytes2 = a2.as_bytes();
    let mut delta = 0.0_f64;
    for index in (0..16).rev() {
        delta += f64::from(i32::from(bytes2[index]) - i32::from(bytes1[index]));
        delta /= 256.0;
    }
    Ok(Datum::Float8(delta))
}

/// `brin_minmax_multi_distance_date(date, date)`.
fn distance_date(args: &[Datum]) -> Result<Datum, FuncError> {
    let a1 = date_arg(args, 0)?;
    let a2 = date_arg(args, 1)?;
    Ok(Datum::Float8(f64::from(a2.days()) - f64::from(a1.days())))
}

/// `brin_minmax_multi_distance_time(time, time)`.
fn distance_time(args: &[Datum]) -> Result<Datum, FuncError> {
    let a1 = time_arg(args, 0)?;
    let a2 = time_arg(args, 1)?;
    Ok(Datum::Float8((a2.micros() - a1.micros()) as f64))
}

/// `brin_minmax_multi_distance_timetz(timetz, timetz)`.
///
/// Subtracts the UTC-equivalent times, matching PostgreSQL's
/// `brin_minmax_multi_distance_timetz`, where `time + zone` uses the zone as
/// seconds west of UTC.
fn distance_timetz(args: &[Datum]) -> Result<Datum, FuncError> {
    let a1 = timetz_arg(args, 0)?;
    let a2 = timetz_arg(args, 1)?;
    let utc1 = a1.micros() - i64::from(a1.offset_seconds()) * MICROS_PER_SECOND;
    let utc2 = a2.micros() - i64::from(a2.offset_seconds()) * MICROS_PER_SECOND;
    Ok(Datum::Float8((utc2 - utc1) as f64))
}

/// `brin_minmax_multi_distance_timestamp(timestamp, timestamp)`.
fn distance_timestamp(args: &[Datum]) -> Result<Datum, FuncError> {
    let a1 = timestamp_arg(args, 0)?;
    let a2 = timestamp_arg(args, 1)?;
    Ok(Datum::Float8((a2.micros() as f64) - (a1.micros() as f64)))
}

/// `brin_minmax_multi_distance_interval(interval, interval)`.
fn distance_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    let a1 = interval_arg(args, 0)?;
    let a2 = interval_arg(args, 1)?;
    let dayfraction = (a2.micros % MICROS_PER_DAY) - (a1.micros % MICROS_PER_DAY);
    let mut days = (a2.micros / MICROS_PER_DAY) - (a1.micros / MICROS_PER_DAY);
    days += i64::from(a2.days) - i64::from(a1.days);
    days += (i64::from(a2.months) - i64::from(a1.months)) * 30;
    let delta = (days as f64) + (dayfraction as f64) / (MICROS_PER_DAY as f64);
    Ok(Datum::Float8(delta))
}

/// `brin_minmax_multi_distance_pg_lsn(pg_lsn, pg_lsn)`.
fn distance_pg_lsn(args: &[Datum]) -> Result<Datum, FuncError> {
    let a1 = pg_lsn_arg(args, 0)?;
    let a2 = pg_lsn_arg(args, 1)?;
    Ok(Datum::Float8(a2.0.wrapping_sub(a1.0) as f64))
}

/// `brin_minmax_multi_distance_macaddr(macaddr, macaddr)`.
fn distance_macaddr(args: &[Datum]) -> Result<Datum, FuncError> {
    let a1 = macaddr_arg(args, 0)?;
    let a2 = macaddr_arg(args, 1)?;
    let bytes1 = a1.as_bytes();
    let bytes2 = a2.as_bytes();
    let mut delta = 0.0_f64;
    for index in (0..6).rev() {
        delta += f64::from(bytes2[index]) - f64::from(bytes1[index]);
        delta /= 256.0;
    }
    Ok(Datum::Float8(delta))
}

/// `brin_minmax_multi_distance_macaddr8(macaddr8, macaddr8)`.
fn distance_macaddr8(args: &[Datum]) -> Result<Datum, FuncError> {
    let a1 = macaddr8_arg(args, 0)?;
    let a2 = macaddr8_arg(args, 1)?;
    let bytes1 = a1.as_bytes();
    let bytes2 = a2.as_bytes();
    let mut delta = 0.0_f64;
    for index in (0..8).rev() {
        delta += f64::from(bytes2[index]) - f64::from(bytes1[index]);
        delta /= 256.0;
    }
    Ok(Datum::Float8(delta))
}

/// `brin_minmax_multi_distance_inet(inet, inet)`.
///
/// Applies each address's network mask, returns `1.0` for different address
/// families, and otherwise computes the normalized byte difference.
fn distance_inet(args: &[Datum]) -> Result<Datum, FuncError> {
    let a1 = inet_arg(args, 0)?;
    let a2 = inet_arg(args, 1)?;
    let (mut bytes1, mut bytes2) = match (a1.address(), a2.address()) {
        (IpAddr::V4(left), IpAddr::V4(right)) => (left.octets().to_vec(), right.octets().to_vec()),
        (IpAddr::V6(left), IpAddr::V6(right)) => (left.octets().to_vec(), right.octets().to_vec()),
        _ => return Ok(Datum::Float8(1.0)),
    };
    let bits1 = i32::from(a1.prefix());
    let bits2 = i32::from(a2.prefix());
    for index in 0..bytes1.len() {
        let index_i32 = index as i32;
        let remaining1 = (bits1 - index_i32 * 8).max(0);
        if remaining1 < 8 {
            let mask = ((0xFF_u16 << (8 - remaining1)) & 0xFF) as u8;
            bytes1[index] &= mask;
        }
        let remaining2 = (bits2 - index_i32 * 8).max(0);
        if remaining2 < 8 {
            let mask = ((0xFF_u16 << (8 - remaining2)) & 0xFF) as u8;
            bytes2[index] &= mask;
        }
    }
    let mut delta = 0.0_f64;
    for index in (0..bytes1.len()).rev() {
        delta += f64::from(bytes2[index]) - f64::from(bytes1[index]);
        delta /= 256.0;
    }
    Ok(Datum::Float8(delta))
}
