//! Date, time and interval functions.

use std::time::{SystemTime, UNIX_EPOCH};

use rusty_types::datetime::{Date, Interval, Time, Timestamp, TimestampTz};
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_DATE, OID_FLOAT8, OID_INT4, OID_INTERVAL, OID_NUMERIC, OID_TEXT, OID_TIME, OID_TIMESTAMP,
    OID_TIMESTAMPTZ,
};

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, Volatility};
use crate::registry::{Registry, scalar};
use crate::type_name;

/// Microseconds in one second.
const MICROS_PER_SECOND: i64 = 1_000_000;

/// Microseconds in one day.
const MICROS_PER_DAY: i64 = 86_400_000_000;

/// Microseconds in one hour.
const MICROS_PER_HOUR: i64 = 3_600 * MICROS_PER_SECOND;

/// Microseconds in one minute.
const MICROS_PER_MINUTE: i64 = 60 * MICROS_PER_SECOND;

/// Seconds between the Unix epoch and the PostgreSQL epoch.
const UNIX_TO_POSTGRES_SECONDS: i64 = 946_684_800;

/// Registers date/time functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    scalar(
        registry,
        "date_part",
        &[OID_TEXT, OID_DATE],
        OID_FLOAT8,
        true,
        date_part_float8,
    )?;
    scalar(
        registry,
        "date_part",
        &[OID_TEXT, OID_TIMESTAMP],
        OID_FLOAT8,
        true,
        date_part_float8,
    )?;
    scalar(
        registry,
        "date_part",
        &[OID_TEXT, OID_TIMESTAMPTZ],
        OID_FLOAT8,
        true,
        date_part_float8,
    )?;
    scalar(
        registry,
        "date_part",
        &[OID_TEXT, OID_TIME],
        OID_FLOAT8,
        true,
        date_part_float8,
    )?;
    scalar(
        registry,
        "date_part",
        &[OID_TEXT, OID_INTERVAL],
        OID_FLOAT8,
        true,
        date_part_float8,
    )?;
    scalar(
        registry,
        "extract",
        &[OID_TEXT, OID_DATE],
        OID_NUMERIC,
        true,
        date_part,
    )?;
    scalar(
        registry,
        "extract",
        &[OID_TEXT, OID_TIMESTAMP],
        OID_NUMERIC,
        true,
        date_part,
    )?;
    scalar(
        registry,
        "extract",
        &[OID_TEXT, OID_TIMESTAMPTZ],
        OID_NUMERIC,
        true,
        date_part,
    )?;
    scalar(
        registry,
        "extract",
        &[OID_TEXT, OID_TIME],
        OID_NUMERIC,
        true,
        date_part,
    )?;
    scalar(
        registry,
        "extract",
        &[OID_TEXT, OID_INTERVAL],
        OID_NUMERIC,
        true,
        date_part,
    )?;

    scalar(
        registry,
        "age",
        &[OID_TIMESTAMP, OID_TIMESTAMP],
        OID_INTERVAL,
        true,
        age,
    )?;
    // Depends on the current date, so it is stable rather than immutable.
    registry.register_builtin(
        "age",
        &[OID_TIMESTAMP],
        OID_INTERVAL,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(age_now),
    )?;

    scalar(
        registry,
        "date_pli",
        &[OID_DATE, OID_INT4],
        OID_DATE,
        true,
        date_plus_days,
    )?;
    scalar(
        registry,
        "date_mii",
        &[OID_DATE, OID_INT4],
        OID_DATE,
        true,
        date_minus_days,
    )?;
    scalar(
        registry,
        "date_mi",
        &[OID_DATE, OID_DATE],
        OID_INT4,
        true,
        date_minus_date,
    )?;
    scalar(
        registry,
        "timestamp_pl_interval",
        &[OID_TIMESTAMP, OID_INTERVAL],
        OID_TIMESTAMP,
        true,
        timestamp_plus_interval,
    )?;
    scalar(
        registry,
        "timestamp_mi_interval",
        &[OID_TIMESTAMP, OID_INTERVAL],
        OID_TIMESTAMP,
        true,
        timestamp_minus_interval,
    )?;
    scalar(
        registry,
        "timestamp_mi",
        &[OID_TIMESTAMP, OID_TIMESTAMP],
        OID_INTERVAL,
        true,
        timestamp_minus_timestamp,
    )?;
    scalar(
        registry,
        "date_trunc",
        &[OID_TEXT, OID_TIMESTAMP],
        OID_TIMESTAMP,
        true,
        date_trunc_timestamp,
    )?;
    scalar(
        registry,
        "date_trunc",
        &[OID_TEXT, OID_TIMESTAMPTZ],
        OID_TIMESTAMPTZ,
        true,
        date_trunc_timestamptz,
    )?;
    scalar(
        registry,
        "date_trunc",
        &[OID_TEXT, OID_INTERVAL],
        OID_INTERVAL,
        true,
        date_trunc_interval,
    )?;
    scalar(
        registry,
        "make_date",
        &[OID_INT4, OID_INT4, OID_INT4],
        OID_DATE,
        true,
        make_date,
    )?;
    scalar(
        registry,
        "make_time",
        &[OID_INT4, OID_INT4, OID_FLOAT8],
        OID_TIME,
        true,
        make_time,
    )?;
    scalar(
        registry,
        "make_timestamp",
        &[OID_INT4, OID_INT4, OID_INT4, OID_INT4, OID_INT4, OID_FLOAT8],
        OID_TIMESTAMP,
        true,
        make_timestamp,
    )?;
    scalar(
        registry,
        "date_bin",
        &[OID_INTERVAL, OID_TIMESTAMP, OID_TIMESTAMP],
        OID_TIMESTAMP,
        true,
        date_bin,
    )?;
    scalar(
        registry,
        "make_interval",
        &[OID_INT4],
        OID_INTERVAL,
        true,
        make_interval,
    )?;
    scalar(
        registry,
        "make_interval",
        &[OID_INT4, OID_INT4],
        OID_INTERVAL,
        true,
        make_interval,
    )?;
    scalar(
        registry,
        "make_interval",
        &[OID_INT4, OID_INT4, OID_INT4],
        OID_INTERVAL,
        true,
        make_interval,
    )?;
    scalar(
        registry,
        "make_interval",
        &[OID_INT4, OID_INT4, OID_INT4, OID_INT4],
        OID_INTERVAL,
        true,
        make_interval,
    )?;
    scalar(
        registry,
        "make_interval",
        &[OID_INT4, OID_INT4, OID_INT4, OID_INT4, OID_INT4],
        OID_INTERVAL,
        true,
        make_interval,
    )?;
    scalar(
        registry,
        "make_interval",
        &[OID_INT4, OID_INT4, OID_INT4, OID_INT4, OID_INT4, OID_INT4],
        OID_INTERVAL,
        true,
        make_interval,
    )?;
    scalar(
        registry,
        "make_interval",
        &[
            OID_INT4, OID_INT4, OID_INT4, OID_INT4, OID_INT4, OID_INT4, OID_FLOAT8,
        ],
        OID_INTERVAL,
        true,
        make_interval,
    )?;
    scalar(
        registry,
        "justify_days",
        &[OID_INTERVAL],
        OID_INTERVAL,
        true,
        justify_days,
    )?;
    scalar(
        registry,
        "justify_hours",
        &[OID_INTERVAL],
        OID_INTERVAL,
        true,
        justify_hours,
    )?;
    scalar(
        registry,
        "justify_interval",
        &[OID_INTERVAL],
        OID_INTERVAL,
        true,
        justify_interval,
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

/// Creates a scale-zero numeric.
fn numeric_int(value: i64) -> Datum {
    Datum::Numeric(Numeric::from_i64(value))
}

/// Creates a numeric with a fixed scale from a scaled coefficient.
fn numeric_scaled(coefficient: i128, scale: i16) -> Result<Datum, FuncError> {
    Numeric::new(coefficient, scale)
        .map(Datum::Numeric)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))
}

/// Normalizes a field name: lowercases and drops a plural `s`.
fn normalize_field(field: &str) -> String {
    let lower = field.trim().to_ascii_lowercase();
    let lower = lower
        .strip_suffix('s')
        .filter(|s| !s.is_empty())
        .unwrap_or(&lower);
    lower.to_owned()
}

/// `date_part(field, value)` and `extract(field, value)`.
fn date_part(args: &[Datum]) -> Result<Datum, FuncError> {
    let field = normalize_field(text_arg(args, 0)?);
    let value = args
        .get(1)
        .ok_or_else(|| wrong_type("date/time value", None))?;
    match value {
        Datum::Date(date) => date_field(&field, *date, value),
        Datum::Timestamp(timestamp) => timestamp_field(&field, *timestamp, value),
        Datum::TimestampTz(timestamp) => timestamp_field(&field, timestamp.as_timestamp(), value),
        Datum::Time(time) => time_field(&field, *time, value),
        Datum::Interval(interval) => interval_field(&field, interval, value),
        other => Err(wrong_type("date/time value", Some(other))),
    }
}

/// Builds the "unit not recognized" error PostgreSQL reports.
fn unknown_unit(field: &str, value: &Datum) -> FuncError {
    FuncError::InvalidArgument(format!(
        "unit \"{field}\" not recognized for type {}",
        type_name(value.type_oid())
    ))
}

/// Returns days in `month` of `year`.
fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
            if leap { 29 } else { 28 }
        }
        _ => 0,
    }
}

/// Day of the week with Sunday as 0.
fn day_of_week(date: Date) -> i64 {
    (date.days_since_unix_epoch() + 4).rem_euclid(7)
}

/// ISO day of the week with Monday as 1 and Sunday as 7.
fn iso_day_of_week(date: Date) -> i64 {
    (date.days_since_unix_epoch() + 3).rem_euclid(7) + 1
}

/// Day of the year, 1-based.
fn day_of_year(date: Date) -> i64 {
    let (year, _, _) = date.to_ymd();
    let january_first = Date::from_ymd(year, 1, 1).unwrap_or(Date::POSTGRES_EPOCH);
    i64::from(date.days() - january_first.days()) + 1
}

/// Number of ISO weeks in a calendar year.
fn iso_weeks_in_year(year: i32) -> i64 {
    let p = |year: i32| {
        (year + year.div_euclid(4) - year.div_euclid(100) + year.div_euclid(400)).rem_euclid(7)
    };
    if p(year) == 4 || p(year - 1) == 3 {
        53
    } else {
        52
    }
}

/// The ISO year and week number of a date.
fn iso_year_week(date: Date) -> (i32, i64) {
    let (year, _, _) = date.to_ymd();
    let week = (day_of_year(date) - iso_day_of_week(date) + 10) / 7;
    if week < 1 {
        (year - 1, iso_weeks_in_year(year - 1))
    } else if week > iso_weeks_in_year(year) {
        (year + 1, 1)
    } else {
        (year, week)
    }
}

/// Extracts a field from a date.
fn date_field(field: &str, date: Date, value: &Datum) -> Result<Datum, FuncError> {
    let (year, month, day) = date.to_ymd();
    match field {
        "year" => Ok(numeric_int(i64::from(year))),
        "month" => Ok(numeric_int(i64::from(month))),
        "day" => Ok(numeric_int(i64::from(day))),
        "hour" | "minute" | "second" | "millisecond" | "microsecond" => Ok(numeric_int(0)),
        "dow" => Ok(numeric_int(day_of_week(date))),
        "isodow" => Ok(numeric_int(iso_day_of_week(date))),
        "doy" => Ok(numeric_int(day_of_year(date))),
        "isoyear" => Ok(numeric_int(i64::from(iso_year_week(date).0))),
        "week" => Ok(numeric_int(iso_year_week(date).1)),
        "quarter" => Ok(numeric_int(i64::from((month - 1) / 3 + 1))),
        "century" => Ok(numeric_int(i64::from((year - 1).div_euclid(100) + 1))),
        "decade" => Ok(numeric_int(i64::from(year.div_euclid(10)))),
        "millennium" => Ok(numeric_int(i64::from((year - 1).div_euclid(1000) + 1))),
        "epoch" => Ok(numeric_int(date.days_since_unix_epoch() * 86_400)),
        "julian" => Ok(numeric_int(i64::from(date.days()) + 2_451_545)),
        _ => Err(unknown_unit(field, value)),
    }
}

/// Extracts a field from a timestamp.
fn timestamp_field(field: &str, timestamp: Timestamp, value: &Datum) -> Result<Datum, FuncError> {
    let date = timestamp.date();
    let time = timestamp.time();
    match field {
        "hour" => Ok(numeric_int(i64::from(time.hms_micro().0))),
        "minute" => Ok(numeric_int(i64::from(time.hms_micro().1))),
        "second" => {
            let (_, _, second, micro) = time.hms_micro();
            numeric_scaled(i128::from(second) * 1_000_000 + i128::from(micro), 6)
        }
        "millisecond" => {
            let (_, _, second, micro) = time.hms_micro();
            numeric_scaled(i128::from(second) * 1_000 + i128::from(micro) / 1_000, 3)
        }
        "microsecond" => {
            let (_, _, second, micro) = time.hms_micro();
            numeric_scaled(i128::from(second) * 1_000_000 + i128::from(micro), 0)
        }
        "epoch" => numeric_scaled(
            i128::from(timestamp.micros()) + i128::from(UNIX_TO_POSTGRES_SECONDS) * 1_000_000,
            6,
        ),
        "julian" => {
            let days = i128::from(date.days()) + 2_451_545;
            let fraction = (i128::from(time.micros()) + 43_200) / 86_400;
            numeric_scaled(days * 1_000_000 + fraction - 500_000, 6)
        }
        _ => date_field(field, date, value),
    }
}

/// Extracts a field from a time.
fn time_field(field: &str, time: Time, value: &Datum) -> Result<Datum, FuncError> {
    let (hour, minute, second, micro) = time.hms_micro();
    match field {
        "hour" => Ok(numeric_int(i64::from(hour))),
        "minute" => Ok(numeric_int(i64::from(minute))),
        "second" => numeric_scaled(i128::from(second) * 1_000_000 + i128::from(micro), 6),
        "millisecond" => numeric_scaled(i128::from(second) * 1_000 + i128::from(micro) / 1_000, 3),
        "microsecond" => numeric_scaled(i128::from(second) * 1_000_000 + i128::from(micro), 0),
        "epoch" => numeric_scaled(i128::from(time.micros()), 6),
        _ => Err(unknown_unit(field, value)),
    }
}

/// Extracts a field from an interval.
fn interval_field(field: &str, interval: &Interval, value: &Datum) -> Result<Datum, FuncError> {
    let micros = interval.micros;
    match field {
        "year" => Ok(numeric_int(i64::from(interval.months / 12))),
        "month" => Ok(numeric_int(i64::from(interval.months % 12))),
        "day" => Ok(numeric_int(i64::from(interval.days))),
        "hour" => Ok(numeric_int(micros / MICROS_PER_HOUR)),
        "minute" => Ok(numeric_int(micros / MICROS_PER_MINUTE % 60)),
        "second" => numeric_scaled(i128::from(micros % MICROS_PER_MINUTE), 6),
        "millisecond" => numeric_scaled(i128::from(micros % MICROS_PER_MINUTE) / 1_000, 3),
        "microsecond" => numeric_scaled(i128::from(micros % MICROS_PER_MINUTE), 0),
        "epoch" => {
            let seconds =
                (i128::from(interval.months) * 30 + i128::from(interval.days)) * 86_400 * 1_000_000
                    + i128::from(micros);
            numeric_scaled(seconds, 6)
        }
        "quarter" => Ok(numeric_int(i64::from((interval.months % 12) / 3 + 1))),
        _ => Err(unknown_unit(field, value)),
    }
}

/// `age(later, earlier)`, the calendar difference between two timestamps.
///
/// Months and days are borrowed from the earlier date's month, as
/// PostgreSQL does.
fn age(args: &[Datum]) -> Result<Datum, FuncError> {
    let later = timestamp_arg(args, 0)?;
    let earlier = timestamp_arg(args, 1)?;
    Ok(Datum::Interval(age_between(later, earlier)?))
}

/// `age(timestamp)`, measured from the current UTC date.
fn age_now(args: &[Datum]) -> Result<Datum, FuncError> {
    let timestamp = timestamp_arg(args, 0)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| FuncError::InvalidArgument("system time is before 1970".into()))?;
    let days = i64::try_from(now.as_secs() / 86_400).map_err(|_| FuncError::Overflow)?;
    let days = i32::try_from(days).map_err(|_| FuncError::Overflow)?;
    let date = Date::UNIX_EPOCH
        .add_days(days)
        .map_err(|_| FuncError::Overflow)?;
    let today = Timestamp::from_date_time(date, Time::MIDNIGHT).map_err(|_| FuncError::Overflow)?;
    Ok(Datum::Interval(age_between(today, timestamp)?))
}

/// Extracts a timestamp argument.
fn timestamp_arg(args: &[Datum], index: usize) -> Result<Timestamp, FuncError> {
    match args.get(index) {
        Some(Datum::Timestamp(value)) => Ok(*value),
        other => Err(wrong_type("timestamp", other)),
    }
}

/// Computes `later - earlier` as months, days and microseconds.
fn age_between(later: Timestamp, earlier: Timestamp) -> Result<Interval, FuncError> {
    let (later_year, later_month, later_day) = later.date().to_ymd();
    let (earlier_year, earlier_month, earlier_day) = earlier.date().to_ymd();
    let mut months = (later_year - earlier_year)
        .checked_mul(12)
        .and_then(|value| value.checked_add(later_month as i32 - earlier_month as i32))
        .ok_or(FuncError::Overflow)?;
    let mut days = later_day as i32 - earlier_day as i32;
    let mut micros = later
        .time()
        .micros()
        .checked_sub(earlier.time().micros())
        .ok_or(FuncError::Overflow)?;
    if micros < 0 {
        micros += MICROS_PER_DAY;
        days -= 1;
    }
    if days < 0 {
        months -= 1;
        days += days_in_month(earlier_year, earlier_month) as i32;
    }
    Ok(Interval::new(months, days, micros))
}

/// `date + integer`.
fn date_plus_days(args: &[Datum]) -> Result<Datum, FuncError> {
    date_shift(args, 1)
}

/// `date - integer`.
fn date_minus_days(args: &[Datum]) -> Result<Datum, FuncError> {
    date_shift(args, -1)
}

/// Shifts a date by a signed number of days.
fn date_shift(args: &[Datum], sign: i32) -> Result<Datum, FuncError> {
    let date = match args.first() {
        Some(Datum::Date(value)) => *value,
        other => return Err(wrong_type("date", other)),
    };
    let days = match args.get(1) {
        Some(Datum::Int4(value)) => *value,
        other => return Err(wrong_type("integer", other)),
    };
    let days = days.checked_mul(sign).ok_or(FuncError::Overflow)?;
    let shifted = date
        .add_days(days)
        .map_err(|_| FuncError::InvalidArgument("date out of range".into()))?;
    Ok(Datum::Date(shifted))
}

/// `date - date`, in days.
fn date_minus_date(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = match args.first() {
        Some(Datum::Date(value)) => *value,
        other => return Err(wrong_type("date", other)),
    };
    let right = match args.get(1) {
        Some(Datum::Date(value)) => *value,
        other => return Err(wrong_type("date", other)),
    };
    let difference = i64::from(left.days()) - i64::from(right.days());
    let difference = i32::try_from(difference).map_err(|_| FuncError::Overflow)?;
    Ok(Datum::Int4(difference))
}

/// `timestamp + interval`.
fn timestamp_plus_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    timestamp_shift(args, 1)
}

/// `timestamp - interval`.
fn timestamp_minus_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    timestamp_shift(args, -1)
}

/// Adds a signed interval to a timestamp.
fn timestamp_shift(args: &[Datum], sign: i64) -> Result<Datum, FuncError> {
    let timestamp = timestamp_arg(args, 0)?;
    let interval = match args.get(1) {
        Some(Datum::Interval(value)) => *value,
        other => return Err(wrong_type("interval", other)),
    };
    Ok(Datum::Timestamp(add_interval(timestamp, interval, sign)?))
}

/// Adds `interval * sign` to a timestamp: months first (with day clamping),
/// then days and microseconds.
fn add_interval(
    timestamp: Timestamp,
    interval: Interval,
    sign: i64,
) -> Result<Timestamp, FuncError> {
    let months = i64::from(interval.months)
        .checked_mul(sign)
        .ok_or(FuncError::Overflow)?;
    let days = i64::from(interval.days)
        .checked_mul(sign)
        .ok_or(FuncError::Overflow)?;
    let micros = interval
        .micros
        .checked_mul(sign)
        .ok_or(FuncError::Overflow)?;

    let (year, month, day) = timestamp.date().to_ymd();
    let total_months = i64::from(year)
        .checked_mul(12)
        .and_then(|value| value.checked_add(i64::from(month) - 1))
        .and_then(|value| value.checked_add(months))
        .ok_or(FuncError::Overflow)?;
    let new_year = i32::try_from(total_months.div_euclid(12)).map_err(|_| FuncError::Overflow)?;
    let new_month =
        u32::try_from(total_months.rem_euclid(12) + 1).map_err(|_| FuncError::Overflow)?;
    let new_day = day.min(days_in_month(new_year, new_month));
    let date = Date::from_ymd(new_year, new_month, new_day)
        .map_err(|_| FuncError::InvalidArgument("timestamp out of range".into()))?;

    let base =
        Timestamp::from_date_time(date, timestamp.time()).map_err(|_| FuncError::Overflow)?;
    let shifted = base
        .micros()
        .checked_add(
            days.checked_mul(MICROS_PER_DAY)
                .ok_or(FuncError::Overflow)?,
        )
        .and_then(|value| value.checked_add(micros))
        .ok_or(FuncError::Overflow)?;
    Ok(Timestamp::from_micros(shifted))
}

/// `timestamp - timestamp`, as an interval with days and time.
fn timestamp_minus_timestamp(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = timestamp_arg(args, 0)?;
    let right = timestamp_arg(args, 1)?;
    let difference = left
        .micros()
        .checked_sub(right.micros())
        .ok_or(FuncError::Overflow)?;
    let days = difference.div_euclid(MICROS_PER_DAY);
    let micros = difference.rem_euclid(MICROS_PER_DAY);
    let days = i32::try_from(days).map_err(|_| FuncError::Overflow)?;
    Ok(Datum::Interval(Interval::new(0, days, micros)))
}

/// `date_part(field, value)`, returning `double precision` like PostgreSQL.
fn date_part_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    match date_part(args)? {
        Datum::Numeric(value) => Ok(Datum::Float8(value.to_string().parse().unwrap_or(f64::NAN))),
        other => Ok(other),
    }
}

/// Extracts an `int4` argument.
fn int4_arg(args: &[Datum], index: usize) -> Result<i32, FuncError> {
    match args.get(index) {
        Some(Datum::Int4(value)) => Ok(*value),
        other => Err(wrong_type("integer", other)),
    }
}

/// Extracts a `float8` argument.
fn float8_arg(args: &[Datum], index: usize) -> Result<f64, FuncError> {
    match args.get(index) {
        Some(Datum::Float8(value)) => Ok(*value),
        Some(Datum::Int4(value)) => Ok(f64::from(*value)),
        other => Err(wrong_type("double precision", other)),
    }
}

/// Builds a date, reporting PostgreSQL's out-of-range error.
fn checked_date(year: i32, month: i32, day: i32) -> Result<Date, FuncError> {
    let valid = (1..=12).contains(&month) && (1..=31).contains(&day);
    if !valid {
        return Err(FuncError::InvalidArgument(format!(
            "date field value out of range: {year}-{month:02}-{day:02}"
        )));
    }
    Date::from_ymd(year, month as u32, day as u32).map_err(|_| {
        FuncError::InvalidArgument(format!(
            "date field value out of range: {year}-{month:02}-{day:02}"
        ))
    })
}

/// Rebuilds a timestamp from a date and time-of-day fields.
fn rebuild_timestamp(
    date: Date,
    hour: u32,
    minute: u32,
    second: u32,
    micro: u32,
) -> Result<Timestamp, FuncError> {
    let time = Time::from_hms_micro(hour, minute, second, micro)
        .map_err(|_| FuncError::InvalidArgument("timestamp out of range".into()))?;
    Timestamp::from_date_time(date, time).map_err(|_| FuncError::Overflow)
}

/// Truncates a timestamp to a field.
fn truncate_timestamp(field: &str, timestamp: Timestamp) -> Result<Timestamp, FuncError> {
    let date = timestamp.date();
    let (year, month, _) = date.to_ymd();
    let (hour, minute, second, micro) = timestamp.time().hms_micro();
    match field {
        "microsecond" => Ok(timestamp),
        "millisecond" => rebuild_timestamp(date, hour, minute, second, micro / 1000 * 1000),
        "second" => rebuild_timestamp(date, hour, minute, second, 0),
        "minute" => rebuild_timestamp(date, hour, minute, 0, 0),
        "hour" => rebuild_timestamp(date, hour, 0, 0, 0),
        "day" => rebuild_timestamp(date, 0, 0, 0, 0),
        "week" => {
            let days = iso_day_of_week(date) as i32 - 1;
            let monday = date.add_days(-days).map_err(|_| FuncError::Overflow)?;
            rebuild_timestamp(monday, 0, 0, 0, 0)
        }
        "month" => rebuild_timestamp(checked_date(year, month as i32, 1)?, 0, 0, 0, 0),
        "quarter" => {
            let quarter_month = (month - 1) / 3 * 3 + 1;
            rebuild_timestamp(checked_date(year, quarter_month as i32, 1)?, 0, 0, 0, 0)
        }
        "year" => rebuild_timestamp(checked_date(year, 1, 1)?, 0, 0, 0, 0),
        "decade" => rebuild_timestamp(checked_date(year.div_euclid(10) * 10, 1, 1)?, 0, 0, 0, 0),
        "century" => rebuild_timestamp(
            checked_date((year - 1).div_euclid(100) * 100 + 1, 1, 1)?,
            0,
            0,
            0,
            0,
        ),
        "millennium" => rebuild_timestamp(
            checked_date((year - 1).div_euclid(1000) * 1000 + 1, 1, 1)?,
            0,
            0,
            0,
            0,
        ),
        _ => Err(FuncError::InvalidArgument(format!(
            "unit \"{field}\" not recognized for type timestamp without time zone"
        ))),
    }
}

/// `date_trunc(field, timestamp)`.
fn date_trunc_timestamp(args: &[Datum]) -> Result<Datum, FuncError> {
    let field = normalize_field(text_arg(args, 0)?);
    let timestamp = timestamp_arg(args, 1)?;
    Ok(Datum::Timestamp(truncate_timestamp(&field, timestamp)?))
}

/// `date_trunc(field, timestamptz)`.
fn date_trunc_timestamptz(args: &[Datum]) -> Result<Datum, FuncError> {
    let field = normalize_field(text_arg(args, 0)?);
    let timestamp = match args.get(1) {
        Some(Datum::TimestampTz(value)) => value.as_timestamp(),
        other => return Err(wrong_type("timestamp with time zone", other)),
    };
    let truncated = truncate_timestamp(&field, timestamp)?;
    Ok(Datum::TimestampTz(TimestampTz::from_micros(
        truncated.micros(),
    )))
}

/// `date_trunc(field, interval)`.
fn date_trunc_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    let field = normalize_field(text_arg(args, 0)?);
    let mut interval = match args.get(1) {
        Some(Datum::Interval(value)) => *value,
        other => return Err(wrong_type("interval", other)),
    };
    match field.as_str() {
        "microsecond" => {}
        "millisecond" => interval.micros = interval.micros / 1_000 * 1_000,
        "second" => interval.micros = interval.micros / MICROS_PER_SECOND * MICROS_PER_SECOND,
        "minute" => interval.micros = interval.micros / MICROS_PER_MINUTE * MICROS_PER_MINUTE,
        "hour" => interval.micros = interval.micros / MICROS_PER_HOUR * MICROS_PER_HOUR,
        "day" | "week" => interval.micros = 0,
        "month" => {}
        "quarter" => interval.months = interval.months / 3 * 3,
        "year" => interval.months = interval.months / 12 * 12,
        "decade" => interval.months = interval.months / 120 * 120,
        "century" => interval.months = interval.months / 1200 * 1200,
        "millennium" => interval.months = interval.months / 12_000 * 12_000,
        _ => {
            return Err(FuncError::InvalidArgument(format!(
                "unit \"{field}\" not recognized for type interval"
            )));
        }
    }
    Ok(Datum::Interval(interval))
}

/// `make_date(year, month, day)`.
fn make_date(args: &[Datum]) -> Result<Datum, FuncError> {
    let year = int4_arg(args, 0)?;
    let month = int4_arg(args, 1)?;
    let day = int4_arg(args, 2)?;
    checked_date(year, month, day).map(Datum::Date)
}

/// Builds a time from fields, rounding the seconds to microseconds.
fn checked_time(hour: i32, minute: i32, second: f64) -> Result<Time, FuncError> {
    let valid = (0..=23).contains(&hour)
        && (0..=59).contains(&minute)
        && second.is_finite()
        && (0.0..60.0).contains(&second);
    if !valid {
        return Err(FuncError::InvalidArgument(
            "time field value out of range".into(),
        ));
    }
    let micros = (second * 1_000_000.0).round() as i64;
    let whole = (micros / 1_000_000) as u32;
    let fraction = (micros % 1_000_000) as u32;
    Time::from_hms_micro(hour as u32, minute as u32, whole, fraction)
        .map_err(|_| FuncError::InvalidArgument("time field value out of range".into()))
}

/// `make_time(hour, minute, second)`.
fn make_time(args: &[Datum]) -> Result<Datum, FuncError> {
    let hour = int4_arg(args, 0)?;
    let minute = int4_arg(args, 1)?;
    let second = float8_arg(args, 2)?;
    checked_time(hour, minute, second).map(Datum::Time)
}

/// `make_timestamp(year, month, day, hour, minute, second)`.
fn make_timestamp(args: &[Datum]) -> Result<Datum, FuncError> {
    let year = int4_arg(args, 0)?;
    let month = int4_arg(args, 1)?;
    let day = int4_arg(args, 2)?;
    let hour = int4_arg(args, 3)?;
    let minute = int4_arg(args, 4)?;
    let second = float8_arg(args, 5)?;
    let date = checked_date(year, month, day)?;
    let time = checked_time(hour, minute, second)?;
    Timestamp::from_date_time(date, time)
        .map(Datum::Timestamp)
        .map_err(|_| FuncError::InvalidArgument("timestamp field value out of range".into()))
}

/// Extracts an interval argument.
fn interval_arg(args: &[Datum], index: usize) -> Result<Interval, FuncError> {
    match args.get(index) {
        Some(Datum::Interval(value)) => Ok(*value),
        other => Err(wrong_type("interval", other)),
    }
}

/// Reads an optional `int4` argument, defaulting to zero.
fn optional_int4(args: &[Datum], index: usize) -> Result<i32, FuncError> {
    match args.get(index) {
        None => Ok(0),
        Some(Datum::Int4(value)) => Ok(*value),
        other => Err(wrong_type("integer", other)),
    }
}

/// Reads an optional `float8` argument, defaulting to zero.
fn optional_float8(args: &[Datum], index: usize) -> Result<f64, FuncError> {
    match args.get(index) {
        None => Ok(0.0),
        Some(Datum::Float8(value)) => Ok(*value),
        Some(Datum::Int4(value)) => Ok(f64::from(*value)),
        other => Err(wrong_type("double precision", other)),
    }
}

/// `date_bin(stride, source, origin)`.
fn date_bin(args: &[Datum]) -> Result<Datum, FuncError> {
    let stride = interval_arg(args, 0)?;
    let source = timestamp_arg(args, 1)?;
    let origin = timestamp_arg(args, 2)?;
    if stride.months != 0 {
        return Err(FuncError::InvalidArgument(
            "timestamps cannot be binned into intervals containing months or years".into(),
        ));
    }
    let stride_micros =
        i128::from(stride.days) * i128::from(MICROS_PER_DAY) + i128::from(stride.micros);
    if stride_micros <= 0 {
        return Err(FuncError::InvalidArgument(
            "stride must be greater than zero".into(),
        ));
    }
    let difference = i128::from(source.micros()) - i128::from(origin.micros());
    let bins = difference.div_euclid(stride_micros);
    let result = i128::from(origin.micros()) + bins * stride_micros;
    let result = i64::try_from(result).map_err(|_| FuncError::Overflow)?;
    Ok(Datum::Timestamp(Timestamp::from_micros(result)))
}

/// `make_interval(years, months, weeks, days, hours, mins, secs)` with every
/// argument optional from the right.
fn make_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    let years = optional_int4(args, 0)?;
    let months = optional_int4(args, 1)?;
    let weeks = optional_int4(args, 2)?;
    let days = optional_int4(args, 3)?;
    let hours = optional_int4(args, 4)?;
    let minutes = optional_int4(args, 5)?;
    let seconds = optional_float8(args, 6)?;

    let months = i64::from(years)
        .checked_mul(12)
        .and_then(|value| value.checked_add(i64::from(months)))
        .ok_or(FuncError::Overflow)?;
    let days = i64::from(weeks)
        .checked_mul(7)
        .and_then(|value| value.checked_add(i64::from(days)))
        .ok_or(FuncError::Overflow)?;
    let micros = f64::from(hours) * 3_600_000_000.0
        + f64::from(minutes) * 60_000_000.0
        + seconds * 1_000_000.0;
    if !micros.is_finite() {
        return Err(FuncError::Overflow);
    }
    let months = i32::try_from(months).map_err(|_| FuncError::Overflow)?;
    let days = i32::try_from(days).map_err(|_| FuncError::Overflow)?;
    let micros = micros.round();
    if micros < i64::MIN as f64 || micros > i64::MAX as f64 {
        return Err(FuncError::Overflow);
    }
    Ok(Datum::Interval(Interval::new(months, days, micros as i64)))
}

/// `justify_hours(interval)`.
fn justify_hours(args: &[Datum]) -> Result<Datum, FuncError> {
    let interval = interval_arg(args, 0)?;
    let days = interval.micros / MICROS_PER_DAY;
    let micros = interval.micros % MICROS_PER_DAY;
    let days = i32::try_from(days).map_err(|_| FuncError::Overflow)?;
    let days = interval.days.checked_add(days).ok_or(FuncError::Overflow)?;
    Ok(Datum::Interval(Interval::new(
        interval.months,
        days,
        micros,
    )))
}

/// `justify_days(interval)`.
fn justify_days(args: &[Datum]) -> Result<Datum, FuncError> {
    let interval = interval_arg(args, 0)?;
    let months = interval.days / 30;
    let days = interval.days % 30;
    let months = interval
        .months
        .checked_add(months)
        .ok_or(FuncError::Overflow)?;
    Ok(Datum::Interval(Interval::new(
        months,
        days,
        interval.micros,
    )))
}

/// `justify_interval(interval)`.
fn justify_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    let justified = justify_hours(args)?;
    justify_days(&[justified])
}
