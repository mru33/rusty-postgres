//! `in_range` support functions for window `RANGE` frames.
//!
//! These are ordinary scalar SQL-callable functions matching PostgreSQL's
//! `in_range(val, base, offset, sub, less)` family.

use rusty_types::datetime::{Date, Interval, Time, TimeTz, Timestamp, TimestampTz};
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BOOL, OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8, OID_INTERVAL,
    OID_NUMERIC, OID_TIME, OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_TIMETZ,
};

use crate::error::FuncError;
use crate::registry::{scalar, Registry};

/// Registers the `in_range` overloads used by window `RANGE` frames.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    // Integer families.
    scalar(
        registry,
        "in_range",
        &[OID_INT8, OID_INT8, OID_INT8, OID_BOOL, OID_BOOL],
        OID_BOOL,
        true,
        in_range_int8_int8,
    )?;
    scalar(
        registry,
        "in_range",
        &[OID_INT4, OID_INT4, OID_INT8, OID_BOOL, OID_BOOL],
        OID_BOOL,
        true,
        in_range_int4_int8,
    )?;
    scalar(
        registry,
        "in_range",
        &[OID_INT4, OID_INT4, OID_INT4, OID_BOOL, OID_BOOL],
        OID_BOOL,
        true,
        in_range_int4_int4,
    )?;
    scalar(
        registry,
        "in_range",
        &[OID_INT4, OID_INT4, OID_INT2, OID_BOOL, OID_BOOL],
        OID_BOOL,
        true,
        in_range_int4_int2,
    )?;
    scalar(
        registry,
        "in_range",
        &[OID_INT2, OID_INT2, OID_INT8, OID_BOOL, OID_BOOL],
        OID_BOOL,
        true,
        in_range_int2_int8,
    )?;
    scalar(
        registry,
        "in_range",
        &[OID_INT2, OID_INT2, OID_INT4, OID_BOOL, OID_BOOL],
        OID_BOOL,
        true,
        in_range_int2_int4,
    )?;
    scalar(
        registry,
        "in_range",
        &[OID_INT2, OID_INT2, OID_INT2, OID_BOOL, OID_BOOL],
        OID_BOOL,
        true,
        in_range_int2_int2,
    )?;
    // Float/numeric.
    scalar(
        registry,
        "in_range",
        &[OID_FLOAT8, OID_FLOAT8, OID_FLOAT8, OID_BOOL, OID_BOOL],
        OID_BOOL,
        true,
        in_range_float8_float8,
    )?;
    scalar(
        registry,
        "in_range",
        &[OID_FLOAT4, OID_FLOAT4, OID_FLOAT8, OID_BOOL, OID_BOOL],
        OID_BOOL,
        true,
        in_range_float4_float8,
    )?;
    scalar(
        registry,
        "in_range",
        &[OID_NUMERIC, OID_NUMERIC, OID_NUMERIC, OID_BOOL, OID_BOOL],
        OID_BOOL,
        true,
        in_range_numeric_numeric,
    )?;
    // Datetime families.
    scalar(
        registry,
        "in_range",
        &[OID_DATE, OID_DATE, OID_INTERVAL, OID_BOOL, OID_BOOL],
        OID_BOOL,
        true,
        in_range_date_interval,
    )?;
    scalar(
        registry,
        "in_range",
        &[OID_TIMESTAMP, OID_TIMESTAMP, OID_INTERVAL, OID_BOOL, OID_BOOL],
        OID_BOOL,
        true,
        in_range_timestamp_interval,
    )?;
    scalar(
        registry,
        "in_range",
        &[OID_TIMESTAMPTZ, OID_TIMESTAMPTZ, OID_INTERVAL, OID_BOOL, OID_BOOL],
        OID_BOOL,
        true,
        in_range_timestamptz_interval,
    )?;
    scalar(
        registry,
        "in_range",
        &[OID_INTERVAL, OID_INTERVAL, OID_INTERVAL, OID_BOOL, OID_BOOL],
        OID_BOOL,
        true,
        in_range_interval_interval,
    )?;
    scalar(
        registry,
        "in_range",
        &[OID_TIME, OID_TIME, OID_INTERVAL, OID_BOOL, OID_BOOL],
        OID_BOOL,
        true,
        in_range_time_interval,
    )?;
    scalar(
        registry,
        "in_range",
        &[OID_TIMETZ, OID_TIMETZ, OID_INTERVAL, OID_BOOL, OID_BOOL],
        OID_BOOL,
        true,
        in_range_timetz_interval,
    )?;
    Ok(())
}

fn invalid_offset() -> FuncError {
    FuncError::InvalidArgument(
        "invalid preceding or following size in window function".to_string(),
    )
}

fn bool_arg(args: &[Datum], index: usize, name: &str) -> Result<bool, FuncError> {
    match args.get(index) {
        Some(Datum::Bool(value)) => Ok(*value),
        other => Err(FuncError::InvalidArgument(format!(
            "expected bool for {name}, got {}",
            other.map(Datum::type_name).unwrap_or("missing")
        ))),
    }
}

fn compare_result(val_cmp_base: std::cmp::Ordering, sub: bool, less: bool) -> bool {
    // PG semantics:
    // sub=false (following): less => val <= base+offset, !less => val < base+offset
    // sub=true  (preceding): less => val >= base-offset, !less => val > base-offset
    // The caller passes ordering of val vs bound.
    match (sub, less) {
        (false, true) => val_cmp_base != std::cmp::Ordering::Greater,
        (false, false) => val_cmp_base == std::cmp::Ordering::Less,
        (true, true) => val_cmp_base != std::cmp::Ordering::Less,
        (true, false) => val_cmp_base == std::cmp::Ordering::Greater,
    }
}

fn int2_arg(args: &[Datum], index: usize, name: &str) -> Result<i16, FuncError> {
    match args.get(index) {
        Some(Datum::Int2(v)) => Ok(*v),
        other => Err(FuncError::InvalidArgument(format!(
            "expected int2 for {name}, got {}",
            other.map(Datum::type_name).unwrap_or("missing")
        ))),
    }
}
fn int4_arg(args: &[Datum], index: usize, name: &str) -> Result<i32, FuncError> {
    match args.get(index) {
        Some(Datum::Int4(v)) => Ok(*v),
        other => Err(FuncError::InvalidArgument(format!(
            "expected int4 for {name}, got {}",
            other.map(Datum::type_name).unwrap_or("missing")
        ))),
    }
}
fn int8_arg(args: &[Datum], index: usize, name: &str) -> Result<i64, FuncError> {
    match args.get(index) {
        Some(Datum::Int8(v)) => Ok(*v),
        other => Err(FuncError::InvalidArgument(format!(
            "expected int8 for {name}, got {}",
            other.map(Datum::type_name).unwrap_or("missing")
        ))),
    }
}
fn float4_arg(args: &[Datum], index: usize, name: &str) -> Result<f32, FuncError> {
    match args.get(index) {
        Some(Datum::Float4(v)) => Ok(*v),
        other => Err(FuncError::InvalidArgument(format!(
            "expected float4 for {name}, got {}",
            other.map(Datum::type_name).unwrap_or("missing")
        ))),
    }
}
fn float8_arg(args: &[Datum], index: usize, name: &str) -> Result<f64, FuncError> {
    match args.get(index) {
        Some(Datum::Float8(v)) => Ok(*v),
        other => Err(FuncError::InvalidArgument(format!(
            "expected float8 for {name}, got {}",
            other.map(Datum::type_name).unwrap_or("missing")
        ))),
    }
}
fn numeric_arg(args: &[Datum], index: usize, name: &str) -> Result<Numeric, FuncError> {
    match args.get(index) {
        Some(Datum::Numeric(v)) => Ok(v.clone()),
        other => Err(FuncError::InvalidArgument(format!(
            "expected numeric for {name}, got {}",
            other.map(Datum::type_name).unwrap_or("missing")
        ))),
    }
}
fn date_arg(args: &[Datum], index: usize, name: &str) -> Result<Date, FuncError> {
    match args.get(index) {
        Some(Datum::Date(v)) => Ok(*v),
        other => Err(FuncError::InvalidArgument(format!(
            "expected date for {name}, got {}",
            other.map(Datum::type_name).unwrap_or("missing")
        ))),
    }
}
fn time_arg(args: &[Datum], index: usize, name: &str) -> Result<Time, FuncError> {
    match args.get(index) {
        Some(Datum::Time(v)) => Ok(*v),
        other => Err(FuncError::InvalidArgument(format!(
            "expected time for {name}, got {}",
            other.map(Datum::type_name).unwrap_or("missing")
        ))),
    }
}
fn timetz_arg(args: &[Datum], index: usize, name: &str) -> Result<TimeTz, FuncError> {
    match args.get(index) {
        Some(Datum::TimeTz(v)) => Ok(*v),
        other => Err(FuncError::InvalidArgument(format!(
            "expected timetz for {name}, got {}",
            other.map(Datum::type_name).unwrap_or("missing")
        ))),
    }
}
fn timestamp_arg(args: &[Datum], index: usize, name: &str) -> Result<Timestamp, FuncError> {
    match args.get(index) {
        Some(Datum::Timestamp(v)) => Ok(*v),
        other => Err(FuncError::InvalidArgument(format!(
            "expected timestamp for {name}, got {}",
            other.map(Datum::type_name).unwrap_or("missing")
        ))),
    }
}
fn timestamptz_arg(args: &[Datum], index: usize, name: &str) -> Result<TimestampTz, FuncError> {
    match args.get(index) {
        Some(Datum::TimestampTz(v)) => Ok(*v),
        other => Err(FuncError::InvalidArgument(format!(
            "expected timestamptz for {name}, got {}",
            other.map(Datum::type_name).unwrap_or("missing")
        ))),
    }
}
fn interval_arg(args: &[Datum], index: usize, name: &str) -> Result<Interval, FuncError> {
    match args.get(index) {
        Some(Datum::Interval(v)) => Ok(*v),
        other => Err(FuncError::InvalidArgument(format!(
            "expected interval for {name}, got {}",
            other.map(Datum::type_name).unwrap_or("missing")
        ))),
    }
}

fn in_range_int8_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = int8_arg(args, 0, "val")?;
    let base = int8_arg(args, 1, "base")?;
    let offset = int8_arg(args, 2, "offset")?;
    let sub = bool_arg(args, 3, "sub")?;
    let less = bool_arg(args, 4, "less")?;
    if offset < 0 {
        return Err(invalid_offset());
    }
    let bound = if sub {
        (base as i128) - (offset as i128)
    } else {
        (base as i128) + (offset as i128)
    };
    let cmp = (val as i128).cmp(&bound);
    Ok(Datum::Bool(compare_result(cmp, sub, less)))
}

fn in_range_int4_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = int4_arg(args, 0, "val")? as i64;
    let base = int4_arg(args, 1, "base")? as i64;
    let offset = int8_arg(args, 2, "offset")?;
    let sub = bool_arg(args, 3, "sub")?;
    let less = bool_arg(args, 4, "less")?;
    if offset < 0 {
        return Err(invalid_offset());
    }
    let bound = if sub {
        (base as i128) - (offset as i128)
    } else {
        (base as i128) + (offset as i128)
    };
    Ok(Datum::Bool(compare_result((val as i128).cmp(&bound), sub, less)))
}

fn in_range_int4_int4(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = int4_arg(args, 0, "val")? as i64;
    let base = int4_arg(args, 1, "base")? as i64;
    let offset = int4_arg(args, 2, "offset")? as i64;
    let sub = bool_arg(args, 3, "sub")?;
    let less = bool_arg(args, 4, "less")?;
    if offset < 0 {
        return Err(invalid_offset());
    }
    let bound = if sub { base - offset } else { base + offset };
    Ok(Datum::Bool(compare_result(val.cmp(&bound), sub, less)))
}

fn in_range_int4_int2(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = int4_arg(args, 0, "val")? as i64;
    let base = int4_arg(args, 1, "base")? as i64;
    let offset = int2_arg(args, 2, "offset")? as i64;
    let sub = bool_arg(args, 3, "sub")?;
    let less = bool_arg(args, 4, "less")?;
    if offset < 0 {
        return Err(invalid_offset());
    }
    let bound = if sub { base - offset } else { base + offset };
    Ok(Datum::Bool(compare_result(val.cmp(&bound), sub, less)))
}

fn in_range_int2_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = int2_arg(args, 0, "val")? as i64;
    let base = int2_arg(args, 1, "base")? as i64;
    let offset = int8_arg(args, 2, "offset")?;
    let sub = bool_arg(args, 3, "sub")?;
    let less = bool_arg(args, 4, "less")?;
    if offset < 0 {
        return Err(invalid_offset());
    }
    let bound = if sub {
        (base as i128) - (offset as i128)
    } else {
        (base as i128) + (offset as i128)
    };
    Ok(Datum::Bool(compare_result((val as i128).cmp(&bound), sub, less)))
}

fn in_range_int2_int4(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = int2_arg(args, 0, "val")? as i64;
    let base = int2_arg(args, 1, "base")? as i64;
    let offset = int4_arg(args, 2, "offset")? as i64;
    let sub = bool_arg(args, 3, "sub")?;
    let less = bool_arg(args, 4, "less")?;
    if offset < 0 {
        return Err(invalid_offset());
    }
    let bound = if sub { base - offset } else { base + offset };
    Ok(Datum::Bool(compare_result(val.cmp(&bound), sub, less)))
}

fn in_range_int2_int2(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = int2_arg(args, 0, "val")? as i64;
    let base = int2_arg(args, 1, "base")? as i64;
    let offset = int2_arg(args, 2, "offset")? as i64;
    let sub = bool_arg(args, 3, "sub")?;
    let less = bool_arg(args, 4, "less")?;
    if offset < 0 {
        return Err(invalid_offset());
    }
    let bound = if sub { base - offset } else { base + offset };
    Ok(Datum::Bool(compare_result(val.cmp(&bound), sub, less)))
}

fn in_range_float8_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = float8_arg(args, 0, "val")?;
    let base = float8_arg(args, 1, "base")?;
    let offset = float8_arg(args, 2, "offset")?;
    let sub = bool_arg(args, 3, "sub")?;
    let less = bool_arg(args, 4, "less")?;
    if offset < 0.0 || offset.is_nan() {
        return Err(invalid_offset());
    }
    let bound = if sub { base - offset } else { base + offset };
    let cmp = val.partial_cmp(&bound).unwrap_or(std::cmp::Ordering::Greater);
    // NaN val: in PG NaN comparisons have special rules; but keep simple.
    Ok(Datum::Bool(compare_result(cmp, sub, less)))
}

fn in_range_float4_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = float4_arg(args, 0, "val")? as f64;
    let base = float4_arg(args, 1, "base")? as f64;
    let offset = float8_arg(args, 2, "offset")?;
    let sub = bool_arg(args, 3, "sub")?;
    let less = bool_arg(args, 4, "less")?;
    if offset < 0.0 || offset.is_nan() {
        return Err(invalid_offset());
    }
    let bound = if sub { base - offset } else { base + offset };
    let cmp = val.partial_cmp(&bound).unwrap_or(std::cmp::Ordering::Greater);
    Ok(Datum::Bool(compare_result(cmp, sub, less)))
}

fn in_range_numeric_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = numeric_arg(args, 0, "val")?;
    let base = numeric_arg(args, 1, "base")?;
    let offset = numeric_arg(args, 2, "offset")?;
    let sub = bool_arg(args, 3, "sub")?;
    let less = bool_arg(args, 4, "less")?;
    if offset.is_nan() {
        return Err(invalid_offset());
    }
    // Avoid Numeric Ord here; use textual sign to detect negative offsets.
    if offset.to_string().starts_with('-') {
        return Err(invalid_offset());
    }
    let bound = if sub {
        base.checked_sub(&offset)
    } else {
        base.checked_add(&offset)
    };
    let bound = bound.map_err(|e| match e {
        rusty_types::TypeError::NumericOverflow => FuncError::Overflow,
        rusty_types::TypeError::OutOfRange(msg) => FuncError::InvalidArgument(msg),
        other => FuncError::InvalidArgument(other.to_string()),
    })?;
    let cmp = val.partial_cmp(&bound).ok_or_else(|| {
        FuncError::InvalidArgument("cannot compare NaN numeric values in in_range".to_string())
    })?;
    Ok(Datum::Bool(compare_result(cmp, sub, less)))
}

fn interval_is_negative(interval: &Interval) -> bool {
    // Use PostgreSQL-like comparison: month=30days.
    let micros = (interval.months as i128) * 30 * 86_400_000_000i128
        + (interval.days as i128) * 86_400_000_000i128
        + (interval.micros as i128);
    // Also handle infinities.
    if interval.is_positive_infinity() {
        return false;
    }
    if interval.months == i32::MIN && interval.days == i32::MIN && interval.micros == i64::MIN {
        return true;
    }
    micros < 0
}

fn negate_interval(interval: Interval) -> Result<Interval, FuncError> {
    if interval.is_positive_infinity() {
        return Ok(Interval::NEG_INFINITY);
    }
    if interval.months == i32::MIN && interval.days == i32::MIN && interval.micros == i64::MIN {
        return Ok(Interval::INFINITY);
    }
    Ok(Interval::new(
        interval.months.checked_neg().ok_or(FuncError::Overflow)?,
        interval.days.checked_neg().ok_or(FuncError::Overflow)?,
        interval.micros.checked_neg().ok_or(FuncError::Overflow)?,
    ))
}

fn interval_cmp(left: &Interval, right: &Interval) -> std::cmp::Ordering {
    // Mirror compare.rs logic
    let left_inf = left.months == i32::MAX && left.days == i32::MAX && left.micros == i64::MAX;
    let right_inf = right.months == i32::MAX && right.days == i32::MAX && right.micros == i64::MAX;
    let left_ninf = left.months == i32::MIN && left.days == i32::MIN && left.micros == i64::MIN;
    let right_ninf = right.months == i32::MIN && right.days == i32::MIN && right.micros == i64::MIN;
    match (left_inf, left_ninf, right_inf, right_ninf) {
        (true, _, true, _) => std::cmp::Ordering::Equal,
        (true, _, _, _) => std::cmp::Ordering::Greater,
        (_, _, true, _) => std::cmp::Ordering::Less,
        (_, true, _, true) => std::cmp::Ordering::Equal,
        (_, true, _, _) => std::cmp::Ordering::Less,
        (_, _, _, true) => std::cmp::Ordering::Greater,
        _ => {
            let l = (left.months as i128) * 30 * 86_400_000_000i128
                + (left.days as i128) * 86_400_000_000i128
                + (left.micros as i128);
            let r = (right.months as i128) * 30 * 86_400_000_000i128
                + (right.days as i128) * 86_400_000_000i128
                + (right.micros as i128);
            l.cmp(&r)
        }
    }
}

fn add_interval_to_timestamp(base: Timestamp, offset: Interval, sub: bool) -> Result<Timestamp, FuncError> {
    let effective = if sub { negate_interval(offset)? } else { offset };
    base.add_interval(effective).map_err(|e| match e {
        rusty_types::TypeError::OutOfRange(msg) => FuncError::InvalidArgument(msg),
        _ => FuncError::Overflow,
    })
}

fn add_interval_to_timestamptz(base: TimestampTz, offset: Interval, sub: bool) -> Result<TimestampTz, FuncError> {
    let effective = if sub { negate_interval(offset)? } else { offset };
    let ts = base.as_timestamp().add_interval(effective).map_err(|e| match e {
        rusty_types::TypeError::OutOfRange(msg) => FuncError::InvalidArgument(msg),
        _ => FuncError::Overflow,
    })?;
    Ok(TimestampTz::from_micros(ts.micros()))
}

fn in_range_date_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = date_arg(args, 0, "val")?;
    let base = date_arg(args, 1, "base")?;
    let offset = interval_arg(args, 2, "offset")?;
    let sub = bool_arg(args, 3, "sub")?;
    let less = bool_arg(args, 4, "less")?;
    if interval_is_negative(&offset) {
        return Err(invalid_offset());
    }
    let base_ts = Timestamp::from_date_time(base, Time::MIDNIGHT).map_err(|e| FuncError::InvalidArgument(e.to_string()))?;
    let bound = add_interval_to_timestamp(base_ts, offset, sub)?;
    let val_ts = Timestamp::from_date_time(val, Time::MIDNIGHT).map_err(|e| FuncError::InvalidArgument(e.to_string()))?;
    Ok(Datum::Bool(compare_result(val_ts.cmp(&bound), sub, less)))
}

fn in_range_timestamp_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = timestamp_arg(args, 0, "val")?;
    let base = timestamp_arg(args, 1, "base")?;
    let offset = interval_arg(args, 2, "offset")?;
    let sub = bool_arg(args, 3, "sub")?;
    let less = bool_arg(args, 4, "less")?;
    if interval_is_negative(&offset) {
        return Err(invalid_offset());
    }
    let bound = add_interval_to_timestamp(base, offset, sub)?;
    Ok(Datum::Bool(compare_result(val.cmp(&bound), sub, less)))
}

fn in_range_timestamptz_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = timestamptz_arg(args, 0, "val")?;
    let base = timestamptz_arg(args, 1, "base")?;
    let offset = interval_arg(args, 2, "offset")?;
    let sub = bool_arg(args, 3, "sub")?;
    let less = bool_arg(args, 4, "less")?;
    if interval_is_negative(&offset) {
        return Err(invalid_offset());
    }
    let bound = add_interval_to_timestamptz(base, offset, sub)?;
    Ok(Datum::Bool(compare_result(val.cmp(&bound), sub, less)))
}

fn in_range_interval_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = interval_arg(args, 0, "val")?;
    let base = interval_arg(args, 1, "base")?;
    let offset = interval_arg(args, 2, "offset")?;
    let sub = bool_arg(args, 3, "sub")?;
    let less = bool_arg(args, 4, "less")?;
    if interval_is_negative(&offset) {
        return Err(invalid_offset());
    }
    // bound = base +/- offset
    let bound = if sub {
        // base - offset = base + (-offset)
        let neg = negate_interval(offset)?;
        // add intervals componentwise
        Interval::new(
            base.months.checked_add(neg.months).ok_or(FuncError::Overflow)?,
            base.days.checked_add(neg.days).ok_or(FuncError::Overflow)?,
            base.micros.checked_add(neg.micros).ok_or(FuncError::Overflow)?,
        )
    } else {
        Interval::new(
            base.months.checked_add(offset.months).ok_or(FuncError::Overflow)?,
            base.days.checked_add(offset.days).ok_or(FuncError::Overflow)?,
            base.micros.checked_add(offset.micros).ok_or(FuncError::Overflow)?,
        )
    };
    Ok(Datum::Bool(compare_result(interval_cmp(&val, &bound), sub, less)))
}

fn in_range_time_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = time_arg(args, 0, "val")?;
    let base = time_arg(args, 1, "base")?;
    let offset = interval_arg(args, 2, "offset")?;
    let sub = bool_arg(args, 3, "sub")?;
    let less = bool_arg(args, 4, "less")?;
    if interval_is_negative(&offset) {
        return Err(invalid_offset());
    }
    // PG uses time + interval (time-of-day only uses interval time component) and compares as time.
    let bound = if sub {
        base.sub_interval(offset)
    } else {
        base.add_interval(offset)
    };
    Ok(Datum::Bool(compare_result(val.cmp(&bound), sub, less)))
}

fn in_range_timetz_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = timetz_arg(args, 0, "val")?;
    let base = timetz_arg(args, 1, "base")?;
    let offset = interval_arg(args, 2, "offset")?;
    let sub = bool_arg(args, 3, "sub")?;
    let less = bool_arg(args, 4, "less")?;
    if interval_is_negative(&offset) {
        return Err(invalid_offset());
    }
    let bound = if sub {
        base.sub_interval(offset)
    } else {
        base.add_interval(offset)
    };
    Ok(Datum::Bool(compare_result(val.cmp(&bound), sub, less)))
}
