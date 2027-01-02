//! Date, time and interval functions.

use std::time::{SystemTime, UNIX_EPOCH};

use rusty_types::datetime::{Date, Interval, Time, TimeTz, Timestamp, TimestampTz};
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BOOL, OID_DATE, OID_FLOAT8, OID_INT4, OID_INTERVAL, OID_NUMERIC, OID_TEXT, OID_TIME,
    OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_TIMETZ,
};
use rusty_types::timezone::TimeZoneDatabase;

use crate::compare::{eq, ge, gt, le, lt, ne, register_ordering, register_predicates};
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
    registry.register_builtin(
        "current_date",
        &[],
        OID_DATE,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(current_date),
    )?;
    registry.register_builtin(
        "current_time",
        &[],
        OID_TIMETZ,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(current_time),
    )?;
    registry.register_builtin(
        "current_timestamp",
        &[],
        OID_TIMESTAMPTZ,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(current_timestamp),
    )?;
    registry.register_builtin(
        "localtime",
        &[],
        OID_TIME,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(localtime),
    )?;
    registry.register_builtin(
        "localtimestamp",
        &[],
        OID_TIMESTAMP,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(localtimestamp),
    )?;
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
        &[OID_TEXT, OID_TIMETZ],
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
        &[OID_TEXT, OID_TIMETZ],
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
    scalar(
        registry,
        "age",
        &[OID_TIMESTAMPTZ, OID_TIMESTAMPTZ],
        OID_INTERVAL,
        true,
        age_timestamptz,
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
    registry.register_builtin(
        "age",
        &[OID_TIMESTAMPTZ],
        OID_INTERVAL,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(age_now_timestamptz),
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
        "+",
        &[OID_DATE, OID_INT4],
        OID_DATE,
        true,
        date_plus_days,
    )?;
    scalar(
        registry,
        "+",
        &[OID_INT4, OID_DATE],
        OID_DATE,
        true,
        integer_plus_date,
    )?;
    scalar(
        registry,
        "-",
        &[OID_DATE, OID_INT4],
        OID_DATE,
        true,
        date_minus_days,
    )?;
    scalar(
        registry,
        "-",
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
        "make_timestamptz",
        &[OID_INT4, OID_INT4, OID_INT4, OID_INT4, OID_INT4, OID_FLOAT8],
        OID_TIMESTAMPTZ,
        true,
        make_timestamptz,
    )?;
    scalar(
        registry,
        "make_timestamptz",
        &[
            OID_INT4, OID_INT4, OID_INT4, OID_INT4, OID_INT4, OID_FLOAT8, OID_TEXT,
        ],
        OID_TIMESTAMPTZ,
        true,
        make_timestamptz_zone,
    )?;
    registry.register_builtin(
        "now",
        &[],
        OID_TIMESTAMPTZ,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(now),
    )?;
    registry.register_builtin(
        "transaction_timestamp",
        &[],
        OID_TIMESTAMPTZ,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(transaction_timestamp),
    )?;
    registry.register_builtin(
        "statement_timestamp",
        &[],
        OID_TIMESTAMPTZ,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(statement_timestamp),
    )?;
    registry.register_builtin(
        "clock_timestamp",
        &[],
        OID_TIMESTAMPTZ,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(clock_timestamp),
    )?;
    registry.register_builtin(
        "timeofday",
        &[],
        OID_TEXT,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(timeofday),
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
        &[],
        OID_INTERVAL,
        true,
        make_interval,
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
    scalar(registry, "isfinite", &[OID_DATE], OID_BOOL, true, isfinite)?;
    scalar(
        registry,
        "isfinite",
        &[OID_TIMESTAMP],
        OID_BOOL,
        true,
        isfinite,
    )?;
    scalar(
        registry,
        "isfinite",
        &[OID_TIMESTAMPTZ],
        OID_BOOL,
        true,
        isfinite,
    )?;
    scalar(
        registry,
        "isfinite",
        &[OID_INTERVAL],
        OID_BOOL,
        true,
        isfinite,
    )?;
    scalar(
        registry,
        "time",
        &[OID_TIMETZ],
        OID_TIME,
        true,
        time_from_timetz,
    )?;
    scalar(
        registry,
        "timetz",
        &[OID_TIME],
        OID_TIMETZ,
        true,
        timetz_from_time,
    )?;
    scalar(
        registry,
        "timetz",
        &[OID_TIMESTAMP],
        OID_TIMETZ,
        true,
        timetz_from_timestamp,
    )?;
    scalar(
        registry,
        "timetz",
        &[OID_TIMESTAMPTZ],
        OID_TIMETZ,
        true,
        timetz_from_timestamptz,
    )?;

    scalar(
        registry,
        "time_pl_interval",
        &[OID_TIME, OID_INTERVAL],
        OID_TIME,
        true,
        time_plus_interval,
    )?;
    scalar(
        registry,
        "time_mi_interval",
        &[OID_TIME, OID_INTERVAL],
        OID_TIME,
        true,
        time_minus_interval,
    )?;
    scalar(
        registry,
        "interval_pl_time",
        &[OID_INTERVAL, OID_TIME],
        OID_TIME,
        true,
        interval_plus_time,
    )?;
    scalar(
        registry,
        "time_mi_time",
        &[OID_TIME, OID_TIME],
        OID_INTERVAL,
        true,
        time_minus_time,
    )?;
    scalar(
        registry,
        "timetz_pl_interval",
        &[OID_TIMETZ, OID_INTERVAL],
        OID_TIMETZ,
        true,
        timetz_plus_interval,
    )?;
    scalar(
        registry,
        "timetz_mi_interval",
        &[OID_TIMETZ, OID_INTERVAL],
        OID_TIMETZ,
        true,
        timetz_minus_interval,
    )?;
    scalar(
        registry,
        "interval_pl_timetz",
        &[OID_INTERVAL, OID_TIMETZ],
        OID_TIMETZ,
        true,
        interval_plus_timetz,
    )?;

    scalar(
        registry,
        "interval_pl",
        &[OID_INTERVAL, OID_INTERVAL],
        OID_INTERVAL,
        true,
        interval_add,
    )?;
    scalar(
        registry,
        "interval_mi",
        &[OID_INTERVAL, OID_INTERVAL],
        OID_INTERVAL,
        true,
        interval_sub,
    )?;
    scalar(
        registry,
        "interval_mul",
        &[OID_INTERVAL, OID_FLOAT8],
        OID_INTERVAL,
        true,
        interval_mul,
    )?;
    scalar(
        registry,
        "mul_d_interval",
        &[OID_FLOAT8, OID_INTERVAL],
        OID_INTERVAL,
        true,
        float_mul_interval,
    )?;
    scalar(
        registry,
        "interval_div",
        &[OID_INTERVAL, OID_FLOAT8],
        OID_INTERVAL,
        true,
        interval_div,
    )?;
    scalar(
        registry,
        "interval_um",
        &[OID_INTERVAL],
        OID_INTERVAL,
        true,
        interval_neg,
    )?;

    scalar(
        registry,
        "date_pl_interval",
        &[OID_DATE, OID_INTERVAL],
        OID_TIMESTAMP,
        true,
        date_plus_interval,
    )?;
    scalar(
        registry,
        "date_mi_interval",
        &[OID_DATE, OID_INTERVAL],
        OID_TIMESTAMP,
        true,
        date_minus_interval,
    )?;
    scalar(
        registry,
        "datetime_pl",
        &[OID_DATE, OID_TIME],
        OID_TIMESTAMP,
        true,
        date_plus_time,
    )?;
    scalar(
        registry,
        "timedate_pl",
        &[OID_TIME, OID_DATE],
        OID_TIMESTAMP,
        true,
        time_plus_date,
    )?;
    scalar(
        registry,
        "datetimetz_pl",
        &[OID_DATE, OID_TIMETZ],
        OID_TIMESTAMPTZ,
        true,
        date_plus_timetz,
    )?;
    scalar(
        registry,
        "timetzdate_pl",
        &[OID_TIMETZ, OID_DATE],
        OID_TIMESTAMPTZ,
        true,
        timetz_plus_date,
    )?;
    scalar(
        registry,
        "timestamptz_pl_interval",
        &[OID_TIMESTAMPTZ, OID_INTERVAL],
        OID_TIMESTAMPTZ,
        true,
        timestamptz_plus_interval,
    )?;
    scalar(
        registry,
        "timestamptz_mi_interval",
        &[OID_TIMESTAMPTZ, OID_INTERVAL],
        OID_TIMESTAMPTZ,
        true,
        timestamptz_minus_interval,
    )?;
    scalar(
        registry,
        "date_add",
        &[OID_TIMESTAMPTZ, OID_INTERVAL],
        OID_TIMESTAMPTZ,
        true,
        timestamptz_plus_interval,
    )?;
    scalar(
        registry,
        "date_subtract",
        &[OID_TIMESTAMPTZ, OID_INTERVAL],
        OID_TIMESTAMPTZ,
        true,
        timestamptz_minus_interval,
    )?;
    scalar(
        registry,
        "date_add",
        &[OID_TIMESTAMPTZ, OID_INTERVAL, OID_TEXT],
        OID_TIMESTAMPTZ,
        true,
        timestamptz_plus_interval_at_zone,
    )?;
    scalar(
        registry,
        "date_subtract",
        &[OID_TIMESTAMPTZ, OID_INTERVAL, OID_TEXT],
        OID_TIMESTAMPTZ,
        true,
        timestamptz_minus_interval_at_zone,
    )?;
    scalar(
        registry,
        "interval_pl_date",
        &[OID_INTERVAL, OID_DATE],
        OID_TIMESTAMP,
        true,
        interval_plus_date,
    )?;
    scalar(
        registry,
        "interval_pl_timestamp",
        &[OID_INTERVAL, OID_TIMESTAMP],
        OID_TIMESTAMP,
        true,
        interval_plus_timestamp,
    )?;
    scalar(
        registry,
        "interval_pl_timestamptz",
        &[OID_INTERVAL, OID_TIMESTAMPTZ],
        OID_TIMESTAMPTZ,
        true,
        interval_plus_timestamptz,
    )?;
    scalar(
        registry,
        "integer_pl_date",
        &[OID_INT4, OID_DATE],
        OID_DATE,
        true,
        integer_plus_date,
    )?;
    scalar(
        registry,
        "timestamptz_mi",
        &[OID_TIMESTAMPTZ, OID_TIMESTAMPTZ],
        OID_INTERVAL,
        true,
        timestamptz_minus_timestamptz,
    )?;

    scalar(
        registry,
        "+",
        &[OID_DATE, OID_INTERVAL],
        OID_TIMESTAMP,
        true,
        date_plus_interval,
    )?;
    scalar(
        registry,
        "-",
        &[OID_DATE, OID_INTERVAL],
        OID_TIMESTAMP,
        true,
        date_minus_interval,
    )?;
    scalar(
        registry,
        "+",
        &[OID_DATE, OID_TIME],
        OID_TIMESTAMP,
        true,
        date_plus_time,
    )?;
    scalar(
        registry,
        "+",
        &[OID_TIME, OID_DATE],
        OID_TIMESTAMP,
        true,
        time_plus_date,
    )?;
    scalar(
        registry,
        "+",
        &[OID_DATE, OID_TIMETZ],
        OID_TIMESTAMPTZ,
        true,
        date_plus_timetz,
    )?;
    scalar(
        registry,
        "+",
        &[OID_TIMETZ, OID_DATE],
        OID_TIMESTAMPTZ,
        true,
        timetz_plus_date,
    )?;
    scalar(
        registry,
        "+",
        &[OID_TIME, OID_INTERVAL],
        OID_TIME,
        true,
        time_plus_interval,
    )?;
    scalar(
        registry,
        "+",
        &[OID_INTERVAL, OID_TIME],
        OID_TIME,
        true,
        interval_plus_time,
    )?;
    scalar(
        registry,
        "-",
        &[OID_TIME, OID_INTERVAL],
        OID_TIME,
        true,
        time_minus_interval,
    )?;
    scalar(
        registry,
        "-",
        &[OID_TIME, OID_TIME],
        OID_INTERVAL,
        true,
        time_minus_time,
    )?;
    scalar(
        registry,
        "+",
        &[OID_TIMETZ, OID_INTERVAL],
        OID_TIMETZ,
        true,
        timetz_plus_interval,
    )?;
    scalar(
        registry,
        "+",
        &[OID_INTERVAL, OID_TIMETZ],
        OID_TIMETZ,
        true,
        interval_plus_timetz,
    )?;
    scalar(
        registry,
        "-",
        &[OID_TIMETZ, OID_INTERVAL],
        OID_TIMETZ,
        true,
        timetz_minus_interval,
    )?;
    scalar(
        registry,
        "+",
        &[OID_INTERVAL, OID_INTERVAL],
        OID_INTERVAL,
        true,
        interval_add,
    )?;
    scalar(
        registry,
        "-",
        &[OID_INTERVAL, OID_INTERVAL],
        OID_INTERVAL,
        true,
        interval_sub,
    )?;
    scalar(
        registry,
        "*",
        &[OID_INTERVAL, OID_FLOAT8],
        OID_INTERVAL,
        true,
        interval_mul,
    )?;
    scalar(
        registry,
        "*",
        &[OID_FLOAT8, OID_INTERVAL],
        OID_INTERVAL,
        true,
        float_mul_interval,
    )?;
    scalar(
        registry,
        "/",
        &[OID_INTERVAL, OID_FLOAT8],
        OID_INTERVAL,
        true,
        interval_div,
    )?;
    scalar(
        registry,
        "+",
        &[OID_TIMESTAMPTZ, OID_INTERVAL],
        OID_TIMESTAMPTZ,
        true,
        timestamptz_plus_interval,
    )?;
    scalar(
        registry,
        "-",
        &[OID_TIMESTAMPTZ, OID_INTERVAL],
        OID_TIMESTAMPTZ,
        true,
        timestamptz_minus_interval,
    )?;
    scalar(
        registry,
        "-",
        &[OID_TIMESTAMPTZ, OID_TIMESTAMPTZ],
        OID_INTERVAL,
        true,
        timestamptz_minus_timestamptz,
    )?;

    scalar(
        registry,
        "timezone",
        &[OID_TEXT, OID_TIMETZ],
        OID_TIMETZ,
        true,
        timezone_text_timetz,
    )?;
    scalar(
        registry,
        "timezone",
        &[OID_TIMETZ],
        OID_TIMETZ,
        true,
        timezone_timetz_utc,
    )?;
    scalar(
        registry,
        "timezone",
        &[OID_TEXT, OID_TIMESTAMPTZ],
        OID_TIMESTAMP,
        true,
        timezone_text_timestamptz,
    )?;
    scalar(
        registry,
        "timezone",
        &[OID_TEXT, OID_TIMESTAMP],
        OID_TIMESTAMPTZ,
        true,
        timezone_text_timestamp,
    )?;
    scalar(
        registry,
        "overlaps",
        &[OID_DATE, OID_DATE, OID_DATE, OID_DATE],
        OID_BOOL,
        false,
        overlaps_date,
    )?;
    scalar(
        registry,
        "overlaps",
        &[OID_TIME, OID_TIME, OID_TIME, OID_TIME],
        OID_BOOL,
        false,
        overlaps_time,
    )?;
    scalar(
        registry,
        "overlaps",
        &[OID_TIMETZ, OID_TIMETZ, OID_TIMETZ, OID_TIMETZ],
        OID_BOOL,
        false,
        overlaps_timetz,
    )?;
    scalar(
        registry,
        "overlaps",
        &[OID_TIMESTAMP, OID_TIMESTAMP, OID_TIMESTAMP, OID_TIMESTAMP],
        OID_BOOL,
        false,
        overlaps_timestamp,
    )?;
    scalar(
        registry,
        "overlaps",
        &[
            OID_TIMESTAMPTZ,
            OID_TIMESTAMPTZ,
            OID_TIMESTAMPTZ,
            OID_TIMESTAMPTZ,
        ],
        OID_BOOL,
        false,
        overlaps_timestamptz,
    )?;
    register_datetime_comparisons(registry)?;
    Ok(())
}

/// Registers the comparison, ordering and cross-type comparison functions
/// for date/time types.
fn register_datetime_comparisons(registry: &mut Registry) -> Result<(), FuncError> {
    for (args, names) in [
        (
            &[OID_DATE, OID_DATE][..],
            [
                "date_cmp",
                "date_eq",
                "date_ne",
                "date_lt",
                "date_le",
                "date_gt",
                "date_ge",
                "date_larger",
                "date_smaller",
            ],
        ),
        (
            &[OID_TIME, OID_TIME][..],
            [
                "time_cmp",
                "time_eq",
                "time_ne",
                "time_lt",
                "time_le",
                "time_gt",
                "time_ge",
                "time_larger",
                "time_smaller",
            ],
        ),
        (
            &[OID_TIMETZ, OID_TIMETZ][..],
            [
                "timetz_cmp",
                "timetz_eq",
                "timetz_ne",
                "timetz_lt",
                "timetz_le",
                "timetz_gt",
                "timetz_ge",
                "timetz_larger",
                "timetz_smaller",
            ],
        ),
        (
            &[OID_TIMESTAMP, OID_TIMESTAMP][..],
            [
                "timestamp_cmp",
                "timestamp_eq",
                "timestamp_ne",
                "timestamp_lt",
                "timestamp_le",
                "timestamp_gt",
                "timestamp_ge",
                "timestamp_larger",
                "timestamp_smaller",
            ],
        ),
        (
            &[OID_TIMESTAMPTZ, OID_TIMESTAMPTZ][..],
            [
                "timestamptz_cmp",
                "timestamptz_eq",
                "timestamptz_ne",
                "timestamptz_lt",
                "timestamptz_le",
                "timestamptz_gt",
                "timestamptz_ge",
                "timestamptz_larger",
                "timestamptz_smaller",
            ],
        ),
        (
            &[OID_INTERVAL, OID_INTERVAL][..],
            [
                "interval_cmp",
                "interval_eq",
                "interval_ne",
                "interval_lt",
                "interval_le",
                "interval_gt",
                "interval_ge",
                "interval_larger",
                "interval_smaller",
            ],
        ),
    ] {
        register_predicates(
            registry,
            args,
            &[
                (names[1], eq),
                (names[2], ne),
                (names[3], lt),
                (names[4], le),
                (names[5], gt),
                (names[6], ge),
            ],
        )?;
        register_ordering(
            registry,
            args,
            args[0],
            Some(names[0]),
            Some(names[7]),
            Some(names[8]),
        )?;
    }

    for (args, names) in [
        (
            &[OID_DATE, OID_TIMESTAMP][..],
            [
                "date_cmp_timestamp",
                "date_eq_timestamp",
                "date_ne_timestamp",
                "date_lt_timestamp",
                "date_le_timestamp",
                "date_gt_timestamp",
                "date_ge_timestamp",
            ],
        ),
        (
            &[OID_DATE, OID_TIMESTAMPTZ][..],
            [
                "date_cmp_timestamptz",
                "date_eq_timestamptz",
                "date_ne_timestamptz",
                "date_lt_timestamptz",
                "date_le_timestamptz",
                "date_gt_timestamptz",
                "date_ge_timestamptz",
            ],
        ),
        (
            &[OID_TIMESTAMP, OID_DATE][..],
            [
                "timestamp_cmp_date",
                "timestamp_eq_date",
                "timestamp_ne_date",
                "timestamp_lt_date",
                "timestamp_le_date",
                "timestamp_gt_date",
                "timestamp_ge_date",
            ],
        ),
        (
            &[OID_TIMESTAMPTZ, OID_DATE][..],
            [
                "timestamptz_cmp_date",
                "timestamptz_eq_date",
                "timestamptz_ne_date",
                "timestamptz_lt_date",
                "timestamptz_le_date",
                "timestamptz_gt_date",
                "timestamptz_ge_date",
            ],
        ),
        (
            &[OID_TIMESTAMP, OID_TIMESTAMPTZ][..],
            [
                "timestamp_cmp_timestamptz",
                "timestamp_eq_timestamptz",
                "timestamp_ne_timestamptz",
                "timestamp_lt_timestamptz",
                "timestamp_le_timestamptz",
                "timestamp_gt_timestamptz",
                "timestamp_ge_timestamptz",
            ],
        ),
        (
            &[OID_TIMESTAMPTZ, OID_TIMESTAMP][..],
            [
                "timestamptz_cmp_timestamp",
                "timestamptz_eq_timestamp",
                "timestamptz_ne_timestamp",
                "timestamptz_lt_timestamp",
                "timestamptz_le_timestamp",
                "timestamptz_gt_timestamp",
                "timestamptz_ge_timestamp",
            ],
        ),
    ] {
        register_predicates(
            registry,
            args,
            &[
                (names[1], eq),
                (names[2], ne),
                (names[3], lt),
                (names[4], le),
                (names[5], gt),
                (names[6], ge),
            ],
        )?;
        register_ordering(registry, args, args[0], Some(names[0]), None, None)?;
    }
    Ok(())
}

/// Implements PostgreSQL's SQL `OVERLAPS` algorithm, including its NULL
/// handling.
fn overlaps_values<T: Ord + Copy>(
    start1: Option<T>,
    end1: Option<T>,
    start2: Option<T>,
    end2: Option<T>,
) -> Datum {
    let mut ts1 = start1;
    let mut te1 = end1;
    if ts1.is_none() {
        if te1.is_none() {
            return Datum::Null;
        }
        ts1 = te1;
        te1 = None;
    } else if te1.is_some() && ts1 > te1 {
        std::mem::swap(&mut ts1, &mut te1);
    }

    let mut ts2 = start2;
    let mut te2 = end2;
    if ts2.is_none() {
        if te2.is_none() {
            return Datum::Null;
        }
        ts2 = te2;
        te2 = None;
    } else if te2.is_some() && ts2 > te2 {
        std::mem::swap(&mut ts2, &mut te2);
    }

    let (Some(ts1), Some(ts2)) = (ts1, ts2) else {
        return Datum::Null;
    };
    if ts1 > ts2 {
        let Some(te2) = te2 else {
            return Datum::Null;
        };
        if ts1 < te2 {
            return Datum::Bool(true);
        }
        if te1.is_none() {
            return Datum::Null;
        }
        Datum::Bool(false)
    } else if ts1 < ts2 {
        let Some(te1) = te1 else {
            return Datum::Null;
        };
        if ts2 < te1 {
            return Datum::Bool(true);
        }
        if te2.is_none() {
            return Datum::Null;
        }
        Datum::Bool(false)
    } else {
        if te1.is_none() || te2.is_none() {
            return Datum::Null;
        }
        Datum::Bool(true)
    }
}

/// Extracts an optional `date` argument.
fn optional_date(args: &[Datum], index: usize) -> Result<Option<Date>, FuncError> {
    match args.get(index) {
        Some(Datum::Null) | None => Ok(None),
        Some(Datum::Date(value)) => Ok(Some(*value)),
        other => Err(wrong_type("date", other)),
    }
}

/// Extracts an optional `time` argument.
fn optional_time(args: &[Datum], index: usize) -> Result<Option<Time>, FuncError> {
    match args.get(index) {
        Some(Datum::Null) | None => Ok(None),
        Some(Datum::Time(value)) => Ok(Some(*value)),
        other => Err(wrong_type("time", other)),
    }
}

/// Extracts an optional `timetz` argument.
fn optional_timetz(args: &[Datum], index: usize) -> Result<Option<TimeTz>, FuncError> {
    match args.get(index) {
        Some(Datum::Null) | None => Ok(None),
        Some(Datum::TimeTz(value)) => Ok(Some(*value)),
        other => Err(wrong_type("time with time zone", other)),
    }
}

/// Extracts an optional `timestamp` argument.
fn optional_timestamp(args: &[Datum], index: usize) -> Result<Option<Timestamp>, FuncError> {
    match args.get(index) {
        Some(Datum::Null) | None => Ok(None),
        Some(Datum::Timestamp(value)) => Ok(Some(*value)),
        other => Err(wrong_type("timestamp", other)),
    }
}

/// Extracts an optional `timestamptz` argument.
fn optional_timestamptz(args: &[Datum], index: usize) -> Result<Option<TimestampTz>, FuncError> {
    match args.get(index) {
        Some(Datum::Null) | None => Ok(None),
        Some(Datum::TimestampTz(value)) => Ok(Some(*value)),
        other => Err(wrong_type("timestamp with time zone", other)),
    }
}

/// `overlaps(date, date, date, date)`.
fn overlaps_date(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(overlaps_values(
        optional_date(args, 0)?,
        optional_date(args, 1)?,
        optional_date(args, 2)?,
        optional_date(args, 3)?,
    ))
}

/// `overlaps(time, time, time, time)`.
fn overlaps_time(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(overlaps_values(
        optional_time(args, 0)?,
        optional_time(args, 1)?,
        optional_time(args, 2)?,
        optional_time(args, 3)?,
    ))
}

/// `overlaps(timetz, timetz, timetz, timetz)`.
fn overlaps_timetz(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(overlaps_values(
        optional_timetz(args, 0)?,
        optional_timetz(args, 1)?,
        optional_timetz(args, 2)?,
        optional_timetz(args, 3)?,
    ))
}

/// `overlaps(timestamp, timestamp, timestamp, timestamp)`.
fn overlaps_timestamp(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(overlaps_values(
        optional_timestamp(args, 0)?,
        optional_timestamp(args, 1)?,
        optional_timestamp(args, 2)?,
        optional_timestamp(args, 3)?,
    ))
}

/// `overlaps(timestamptz, timestamptz, timestamptz, timestamptz)`.
fn overlaps_timestamptz(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(overlaps_values(
        optional_timestamptz(args, 0)?,
        optional_timestamptz(args, 1)?,
        optional_timestamptz(args, 2)?,
        optional_timestamptz(args, 3)?,
    ))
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

/// Normalizes a date/time field name to PostgreSQL's canonical unit names.
fn normalize_field(field: &str) -> String {
    let lower = field.trim().to_ascii_lowercase();
    match lower.as_str() {
        "centuries" => "century".to_owned(),
        "days" | "d" => "day".to_owned(),
        "decades" | "dec" | "decs" => "decade".to_owned(),
        "hours" | "hr" | "hrs" | "h" => "hour".to_owned(),
        "microsecond" | "microseconds" | "usec" | "usecs" | "us" | "usecond" | "useconds" => {
            "microsecond".to_owned()
        }
        "millennium" | "millenniums" | "millennia" | "mil" | "mils" => "millennium".to_owned(),
        "millisecond" | "milliseconds" | "msec" | "msecs" | "ms" | "msecond" | "mseconds" => {
            "millisecond".to_owned()
        }
        "minutes" | "min" | "mins" | "m" => "minute".to_owned(),
        "months" | "mon" | "mons" => "month".to_owned(),
        "quarter" | "qtr" => "quarter".to_owned(),
        "seconds" | "sec" | "secs" | "s" => "second".to_owned(),
        "weeks" | "w" => "week".to_owned(),
        "years" | "yr" | "yrs" | "y" => "year".to_owned(),
        "timezone_hours" => "timezone_hour".to_owned(),
        "timezone_minutes" => "timezone_minute".to_owned(),
        _ => lower,
    }
}

/// Returns whether `field` is a recognized extract/date_part unit name.
fn is_known_extract_unit(field: &str) -> bool {
    matches!(
        field,
        "century"
            | "day"
            | "decade"
            | "dow"
            | "doy"
            | "epoch"
            | "hour"
            | "isodow"
            | "isoyear"
            | "julian"
            | "microsecond"
            | "millennium"
            | "millisecond"
            | "minute"
            | "month"
            | "quarter"
            | "second"
            | "timezone"
            | "timezone_hour"
            | "timezone_minute"
            | "week"
            | "year"
    )
}

/// Builds the "unit not recognized" error PostgreSQL reports.
fn unknown_unit(field: &str, value: &Datum) -> FuncError {
    FuncError::InvalidArgument(format!(
        "unit \"{field}\" not recognized for type {}",
        type_name(value.type_oid())
    ))
}

/// Builds the "unit not supported" error PostgreSQL reports.
fn unsupported_unit(field: &str, value: &Datum) -> FuncError {
    FuncError::Unsupported(format!(
        "unit \"{field}\" not supported for type {}",
        type_name(value.type_oid())
    ))
}

/// Reports an unknown or unsupported extract/date_part unit.
fn invalid_extract_unit(field: &str, value: &Datum) -> FuncError {
    if is_known_extract_unit(field) {
        unsupported_unit(field, value)
    } else {
        unknown_unit(field, value)
    }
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
        Datum::TimestampTz(timestamp) => timestamptz_field(&field, *timestamp, value),
        Datum::Time(time) => time_field(&field, *time, value),
        Datum::TimeTz(time) => timetz_field(&field, *time, value),
        Datum::Interval(interval) => interval_field(&field, interval, value),
        other => Err(wrong_type("date/time value", Some(other))),
    }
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

fn century_for_year(year: i32) -> i64 {
    if year > 0 {
        i64::from((year - 1) / 100 + 1)
    } else {
        -i64::from(((-year) - 1) / 100 + 1)
    }
}

fn millennium_for_year(year: i32) -> i64 {
    if year > 0 {
        i64::from((year - 1) / 1000 + 1)
    } else {
        -i64::from(((-year) - 1) / 1000 + 1)
    }
}

fn infinite_numeric(positive: bool) -> Datum {
    Datum::Numeric(if positive {
        Numeric::infinity()
    } else {
        Numeric::neg_infinity()
    })
}

/// Extracts a field from a date.
fn date_field(field: &str, date: Date, value: &Datum) -> Result<Datum, FuncError> {
    if matches!(
        field,
        "hour" | "minute" | "second" | "millisecond" | "microsecond" | "timezone" | "timezone_hour" | "timezone_minute"
    ) {
        return Err(unsupported_unit(field, value));
    }
    if !date.is_finite() {
        let positive = date.days() == i32::MAX;
        return match field {
            "epoch" | "year" | "decade" | "century" | "millennium" | "isoyear" | "julian" => {
                Ok(infinite_numeric(positive))
            }
            "month" | "day" | "dow" | "isodow" | "doy" | "week" | "quarter" => Ok(Datum::Null),
            _ => Err(invalid_extract_unit(field, value)),
        };
    }
    let (year, month, day) = date.to_ymd();
    match field {
        "year" => Ok(numeric_int(i64::from(year))),
        "month" => Ok(numeric_int(i64::from(month))),
        "day" => Ok(numeric_int(i64::from(day))),
        "dow" => Ok(numeric_int(day_of_week(date))),
        "isodow" => Ok(numeric_int(iso_day_of_week(date))),
        "doy" => Ok(numeric_int(day_of_year(date))),
        "isoyear" => Ok(numeric_int(i64::from(iso_year_week(date).0))),
        "week" => Ok(numeric_int(iso_year_week(date).1)),
        "quarter" => Ok(numeric_int(i64::from((month - 1) / 3 + 1))),
        "century" => Ok(numeric_int(century_for_year(year))),
        "decade" => Ok(numeric_int(i64::from(year / 10))),
        "millennium" => Ok(numeric_int(millennium_for_year(year))),
        "epoch" => Ok(numeric_int(date.days_since_unix_epoch() * 86_400)),
        "julian" => Ok(numeric_int(i64::from(date.days()) + 2_451_545)),
        _ => Err(invalid_extract_unit(field, value)),
    }
}

/// Extracts a field from a timestamp.
fn timestamp_field(field: &str, timestamp: Timestamp, value: &Datum) -> Result<Datum, FuncError> {
    if matches!(field, "timezone_hour" | "timezone_minute") {
        return Err(unsupported_unit(field, value));
    }
    if field == "timezone" {
        return Ok(numeric_int(0));
    }
    if !timestamp.is_finite() {
        let positive = timestamp.micros() == i64::MAX;
        return match field {
            "epoch" | "year" | "decade" | "century" | "millennium" | "isoyear" | "julian" => {
                Ok(infinite_numeric(positive))
            }
            "month"
            | "day"
            | "hour"
            | "minute"
            | "second"
            | "millisecond"
            | "microsecond"
            | "dow"
            | "isodow"
            | "doy"
            | "week"
            | "quarter" => Ok(Datum::Null),
            _ => Err(invalid_extract_unit(field, value)),
        };
    }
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
            numeric_scaled(i128::from(second) * 1_000_000 + i128::from(micro), 3)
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

/// Extracts a field from a timestamp with time zone.
fn timestamptz_field(field: &str, timestamp: TimestampTz, value: &Datum) -> Result<Datum, FuncError> {
    if !timestamp.is_finite() {
        return match field {
            "epoch" | "year" | "decade" | "century" | "millennium" | "isoyear" | "julian" => {
                Ok(infinite_numeric(timestamp.micros() == i64::MAX))
            }
            "timezone" | "timezone_hour" | "timezone_minute" => Ok(Datum::Null),
            "month"
            | "day"
            | "hour"
            | "minute"
            | "second"
            | "millisecond"
            | "microsecond"
            | "dow"
            | "isodow"
            | "doy"
            | "week"
            | "quarter" => Ok(Datum::Null),
            _ => Err(invalid_extract_unit(field, value)),
        };
    }
    match field {
        "timezone" => Ok(numeric_int(0)),
        "timezone_hour" => Ok(numeric_int(0)),
        "timezone_minute" => Ok(numeric_int(0)),
        _ => timestamp_field(&field, timestamp.as_timestamp(), value),
    }
}

/// Extracts a field from a time.
fn time_field(field: &str, time: Time, value: &Datum) -> Result<Datum, FuncError> {
    let (hour, minute, second, micro) = time.hms_micro();
    match field {
        "hour" => Ok(numeric_int(i64::from(hour))),
        "minute" => Ok(numeric_int(i64::from(minute))),
        "second" => numeric_scaled(i128::from(second) * 1_000_000 + i128::from(micro), 6),
        "millisecond" => numeric_scaled(i128::from(second) * 1_000_000 + i128::from(micro), 3),
        "microsecond" => numeric_scaled(i128::from(second) * 1_000_000 + i128::from(micro), 0),
        "epoch" => numeric_scaled(i128::from(time.micros()), 6),
        _ => Err(invalid_extract_unit(field, value)),
    }
}

/// Extracts a field from a time with time zone.
fn timetz_field(field: &str, time: TimeTz, value: &Datum) -> Result<Datum, FuncError> {
    let (hour, minute, second, micro) = time.time().hms_micro();
    match field {
        "hour" => Ok(numeric_int(i64::from(hour))),
        "minute" => Ok(numeric_int(i64::from(minute))),
        "second" => numeric_scaled(i128::from(second) * 1_000_000 + i128::from(micro), 6),
        "millisecond" => numeric_scaled(i128::from(second) * 1_000_000 + i128::from(micro), 3),
        "microsecond" => numeric_scaled(i128::from(second) * 1_000_000 + i128::from(micro), 0),
        "epoch" => numeric_scaled(i128::from(time.utc_micros()), 6),
        "timezone" => Ok(numeric_int(i64::from(time.offset_seconds()))),
        "timezone_hour" => Ok(numeric_int(i64::from(time.offset_seconds() / 3600))),
        "timezone_minute" => Ok(numeric_int(i64::from((time.offset_seconds() / 60) % 60))),
        _ => Err(invalid_extract_unit(field, value)),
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
        "millisecond" => numeric_scaled(i128::from(micros % MICROS_PER_MINUTE), 3),
        "microsecond" => numeric_scaled(i128::from(micros % MICROS_PER_MINUTE), 0),
        "epoch" => {
            let years = i128::from(interval.months / 12);
            let months = i128::from(interval.months % 12);
            let seconds =
                years * 31_557_600 + months * 2_592_000 + i128::from(interval.days) * 86_400;
            numeric_scaled(seconds * 1_000_000 + i128::from(micros), 6)
        }
        "quarter" => Ok(numeric_int(i64::from((interval.months % 12) / 3 + 1))),
        "decade" => Ok(numeric_int(i64::from(interval.months / 120))),
        "century" => Ok(numeric_int(i64::from(interval.months / 1200))),
        "millennium" => Ok(numeric_int(i64::from(interval.months / 12_000))),
        _ => Err(invalid_extract_unit(field, value)),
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

/// `age(timestamptz, timestamptz)`, comparing the UTC instants.
fn age_timestamptz(args: &[Datum]) -> Result<Datum, FuncError> {
    let later = timestamptz_arg(args, 0)?.as_timestamp();
    let earlier = timestamptz_arg(args, 1)?.as_timestamp();
    Ok(Datum::Interval(age_between(later, earlier)?))
}

/// `age(timestamp)`, measured from the current UTC date.
/// Returns the current system time as microseconds since the PostgreSQL epoch
/// (2000-01-01 00:00:00 UTC).
fn current_timestamp_micros() -> Result<i64, FuncError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| FuncError::InvalidArgument("system time is before 1970".into()))?;
    let unix_micros = i64::try_from(now.as_micros()).map_err(|_| FuncError::Overflow)?;
    unix_micros
        .checked_sub(UNIX_TO_POSTGRES_SECONDS * MICROS_PER_SECOND)
        .ok_or(FuncError::Overflow)
}

/// `current_date`: today's date (UTC, matching the default session zone).
fn current_date(_: &[Datum]) -> Result<Datum, FuncError> {
    let timestamp = Timestamp::from_micros(current_timestamp_micros()?);
    Ok(Datum::Date(timestamp.date()))
}

/// `current_time`: the current time with a UTC offset.
fn current_time(_: &[Datum]) -> Result<Datum, FuncError> {
    let timestamp = Timestamp::from_micros(current_timestamp_micros()?);
    TimeTz::from_time(timestamp.time(), 0)
        .map(Datum::TimeTz)
        .map_err(timetz_error)
}

/// `current_timestamp`: the current instant with a UTC offset.
fn current_timestamp(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::TimestampTz(TimestampTz::from_micros(
        current_timestamp_micros()?,
    )))
}

/// `localtime`: the current time without a time zone.
fn localtime(_: &[Datum]) -> Result<Datum, FuncError> {
    let timestamp = Timestamp::from_micros(current_timestamp_micros()?);
    Ok(Datum::Time(timestamp.time()))
}

/// `localtimestamp`: the current instant without a time zone.
fn localtimestamp(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Timestamp(Timestamp::from_micros(
        current_timestamp_micros()?,
    )))
}

fn age_now(args: &[Datum]) -> Result<Datum, FuncError> {
    let timestamp = timestamp_arg(args, 0)?;
    Ok(Datum::Interval(age_between(
        current_utc_date()?,
        timestamp,
    )?))
}

fn age_now_timestamptz(args: &[Datum]) -> Result<Datum, FuncError> {
    let timestamp = timestamptz_arg(args, 0)?.as_timestamp();
    Ok(Datum::Interval(age_between(
        current_utc_date()?,
        timestamp,
    )?))
}

/// Today's midnight as a timestamp in UTC.
fn current_utc_date() -> Result<Timestamp, FuncError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| FuncError::InvalidArgument("system time is before 1970".into()))?;
    let days = i64::try_from(now.as_secs() / 86_400).map_err(|_| FuncError::Overflow)?;
    let days = i32::try_from(days).map_err(|_| FuncError::Overflow)?;
    let date = Date::UNIX_EPOCH
        .add_days(days)
        .map_err(|_| FuncError::Overflow)?;
    Timestamp::from_date_time(date, Time::MIDNIGHT).map_err(|_| FuncError::Overflow)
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
        .map_err(|_| FuncError::DateTimeFieldOutOfRange("date out of range".into()))?;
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
    let interval = scale_interval(interval, sign)?;
    Ok(Datum::Timestamp(timestamp.add_interval(interval).map_err(
        |error| match error {
            rusty_types::TypeError::OutOfRange(_) => {
                FuncError::DateTimeFieldOutOfRange("timestamp out of range".into())
            }
            _ => FuncError::DateTimeFieldOutOfRange("timestamp out of range".into()),
        },
    )?))
}

/// Multiplies an interval's fields by an integer sign.
fn scale_interval(interval: Interval, sign: i64) -> Result<Interval, FuncError> {
    Ok(Interval::new(
        i32::try_from(
            i64::from(interval.months)
                .checked_mul(sign)
                .ok_or_else(|| FuncError::DateTimeFieldOutOfRange("interval out of range".into()))?,
        )
        .map_err(|_| FuncError::DateTimeFieldOutOfRange("interval out of range".into()))?,
        i32::try_from(
            i64::from(interval.days)
                .checked_mul(sign)
                .ok_or_else(|| FuncError::DateTimeFieldOutOfRange("interval out of range".into()))?,
        )
        .map_err(|_| FuncError::DateTimeFieldOutOfRange("interval out of range".into()))?,
        interval
            .micros
            .checked_mul(sign)
            .ok_or_else(|| FuncError::DateTimeFieldOutOfRange("interval out of range".into()))?,
    ))
}

/// `timestamp - timestamp`, as an interval with days and time.
fn timestamp_minus_timestamp(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = timestamp_arg(args, 0)?;
    let right = timestamp_arg(args, 1)?;
    let difference = left
        .micros()
        .checked_sub(right.micros())
        .ok_or_else(|| FuncError::DateTimeFieldOutOfRange("interval out of range".into()))?;
    let days = difference.div_euclid(MICROS_PER_DAY);
    let micros = difference.rem_euclid(MICROS_PER_DAY);
    let days = i32::try_from(days)
        .map_err(|_| FuncError::DateTimeFieldOutOfRange("interval out of range".into()))?;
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
    let display_year = if year < 0 { year + 1 } else { year };
    let valid = (1..=12).contains(&month) && (1..=31).contains(&day);
    if !valid {
        return Err(FuncError::DateTimeFieldOutOfRange(format!(
            "date field value out of range: {display_year}-{month:02}-{day:02}"
        )));
    }
    Date::from_ymd(year, month as u32, day as u32).map_err(|_| {
        FuncError::DateTimeFieldOutOfRange(format!(
            "date field value out of range: {display_year}-{month:02}-{day:02}"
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
        .map_err(|_| FuncError::DateTimeFieldOutOfRange("timestamp out of range".into()))?;
    Timestamp::from_date_time(date, time)
        .map_err(|_| FuncError::DateTimeFieldOutOfRange("timestamp out of range".into()))
}

/// Truncates a timestamp to a field.
fn truncate_timestamp(
    field: &str,
    timestamp: Timestamp,
    type_name: &str,
) -> Result<Timestamp, FuncError> {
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
        "decade" => rebuild_timestamp(checked_date(trunc_year(year, 10), 1, 1)?, 0, 0, 0, 0),
        "century" => rebuild_timestamp(checked_date(trunc_year(year, 100), 1, 1)?, 0, 0, 0, 0),
        "millennium" => rebuild_timestamp(
            checked_date(trunc_year(year, 1000), 1, 1)?,
            0,
            0,
            0,
            0,
        ),
        _ => Err(FuncError::InvalidArgument(format!(
            "unit \"{field}\" not recognized for type {type_name}"
        ))),
    }
}

fn trunc_year(year: i32, magnitude: i32) -> i32 {
    if year > 0 {
        if magnitude == 10 {
            (year / 10) * 10
        } else {
            ((year - 1) / magnitude) * magnitude + 1
        }
    } else {
        let b = -year;
        let start_b = if magnitude == 10 {
            if b == 1 { 1 } else { ((b - 2) / 10) * 10 + 11 }
        } else {
            ((b - 1) / magnitude) * magnitude + magnitude
        };
        -start_b
    }
}

/// `date_trunc(field, timestamp)`.
fn date_trunc_timestamp(args: &[Datum]) -> Result<Datum, FuncError> {
    let field = normalize_field(text_arg(args, 0)?);
    let timestamp = timestamp_arg(args, 1)?;
    Ok(Datum::Timestamp(truncate_timestamp(
        &field,
        timestamp,
        "timestamp without time zone",
    )?))
}

/// `date_trunc(field, timestamptz)`.
fn date_trunc_timestamptz(args: &[Datum]) -> Result<Datum, FuncError> {
    let field = normalize_field(text_arg(args, 0)?);
    let timestamp = match args.get(1) {
        Some(Datum::TimestampTz(value)) => value.as_timestamp(),
        other => return Err(wrong_type("timestamp with time zone", other)),
    };
    let truncated = truncate_timestamp(&field, timestamp, "timestamp with time zone")?;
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
        "day" => interval.micros = 0,
        "week" => {
            interval.days = interval.days / 7 * 7;
            interval.micros = 0;
        }
        "month" => {
            interval.days = 0;
            interval.micros = 0;
        }
        "quarter" => {
            interval.months = interval.months / 3 * 3;
            interval.days = 0;
            interval.micros = 0;
        }
        "year" => {
            interval.months = interval.months / 12 * 12;
            interval.days = 0;
            interval.micros = 0;
        }
        "decade" => {
            interval.months = interval.months / 120 * 120;
            interval.days = 0;
            interval.micros = 0;
        }
        "century" => {
            interval.months = interval.months / 1200 * 1200;
            interval.days = 0;
            interval.micros = 0;
        }
        "millennium" => {
            interval.months = interval.months / 12_000 * 12_000;
            interval.days = 0;
            interval.micros = 0;
        }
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

/// Formats a seconds value for time-out-of-range messages.
fn format_time_seconds(second: f64) -> String {
    if second.is_finite() && second.fract() == 0.0 {
        return format!("{second:02.0}");
    }
    if second.is_infinite() {
        return if second.is_sign_negative() {
            "-Infinity".to_owned()
        } else {
            "Infinity".to_owned()
        };
    }
    // Keep a compact representation for fractional seconds.
    let mut s = format!("{second}");
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.push('0');
        }
    }
    s
}

/// Builds a time from fields, rounding the seconds to microseconds.
fn checked_time(hour: i32, minute: i32, second: f64) -> Result<Time, FuncError> {
    let sec = format_time_seconds(second);
    let out_of_range = || {
        FuncError::DateTimeFieldOutOfRange(format!(
            "time field value out of range: {hour}:{minute:02}:{sec}"
        ))
    };
    let valid = (0..=24).contains(&hour)
        && (0..=59).contains(&minute)
        && second.is_finite()
        && (0.0..=60.0).contains(&second);
    if !valid {
        return Err(out_of_range());
    }
    let total_micros =
        i64::from(hour) * 3_600_000_000 + i64::from(minute) * 60_000_000 + (second * 1_000_000.0).round() as i64;
    Time::from_micros(total_micros).map_err(|_| out_of_range())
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
        .map_err(|_| FuncError::DateTimeFieldOutOfRange("timestamp out of range".into()))
}

/// `make_timestamptz(year, month, day, hour, minute, second)`.
///
/// The session time zone is UTC, so the fields are interpreted as UTC.
fn make_timestamptz(args: &[Datum]) -> Result<Datum, FuncError> {
    let date = checked_date(int4_arg(args, 0)?, int4_arg(args, 1)?, int4_arg(args, 2)?)?;
    let time = checked_time(int4_arg(args, 3)?, int4_arg(args, 4)?, float8_arg(args, 5)?)?;
    let timestamp = Timestamp::from_date_time(date, time)
        .map_err(|_| FuncError::DateTimeFieldOutOfRange("timestamp out of range".into()))?;
    Ok(Datum::TimestampTz(TimestampTz::from_micros(
        timestamp.micros(),
    )))
}

/// `make_timestamptz(year, month, day, hour, minute, second, timezone)`.
fn make_timestamptz_zone(args: &[Datum]) -> Result<Datum, FuncError> {
    let date = checked_date(int4_arg(args, 0)?, int4_arg(args, 1)?, int4_arg(args, 2)?)?;
    let time = checked_time(int4_arg(args, 3)?, int4_arg(args, 4)?, float8_arg(args, 5)?)?;
    let timestamp = Timestamp::from_date_time(date, time)
        .map_err(|_| FuncError::DateTimeFieldOutOfRange("timestamp out of range".into()))?;
    let zone = resolve_timezone(text_arg(args, 6)?)?;
    timestamp
        .at_time_zone(&zone)
        .map(Datum::TimestampTz)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))
}

/// Returns the current instant as microseconds since the PostgreSQL epoch.
/// Builds the current timestamp with time zone.
fn current_timestamptz() -> Result<Datum, FuncError> {
    Ok(Datum::TimestampTz(TimestampTz::from_micros(
        current_timestamp_micros()?,
    )))
}

/// `now()`: transaction start time.
fn now(_: &[Datum]) -> Result<Datum, FuncError> {
    current_timestamptz()
}

/// `transaction_timestamp()`: transaction start time.
fn transaction_timestamp(_: &[Datum]) -> Result<Datum, FuncError> {
    current_timestamptz()
}

/// `statement_timestamp()`: statement start time.
fn statement_timestamp(_: &[Datum]) -> Result<Datum, FuncError> {
    current_timestamptz()
}

/// `clock_timestamp()`: the actual current time.
fn clock_timestamp(_: &[Datum]) -> Result<Datum, FuncError> {
    current_timestamptz()
}

/// `timeofday()`: the actual current time as PostgreSQL's historical text form.
fn timeofday(_: &[Datum]) -> Result<Datum, FuncError> {
    const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let timestamp = Timestamp::from_micros(current_timestamp_micros()?);
    let date = timestamp.date();
    let (year, month, day) = date.to_ymd();
    let (hour, minute, second, micro) = timestamp.time().hms_micro();
    let weekday = WEEKDAYS[(day_of_week(date) as usize).min(6)];
    let month_name = MONTHS[(month as usize).saturating_sub(1).min(11)];
    Ok(Datum::Text(format!(
        "{weekday} {month_name} {day:02} {hour:02}:{minute:02}:{second:02}.{micro:06} {year:04} UTC"
    )))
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
        return Err(FuncError::Unsupported(
            "timestamps cannot be binned into intervals containing months or years".into(),
        ));
    }
    let stride_micros =
        i128::from(stride.days) * i128::from(MICROS_PER_DAY) + i128::from(stride.micros);
    if stride_micros <= 0 {
        return Err(FuncError::DateTimeFieldOutOfRange(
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
        return Err(FuncError::DateTimeFieldOutOfRange(
            "interval out of range".into(),
        ));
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
    let days = i32::try_from(days)
        .map_err(|_| FuncError::DateTimeFieldOutOfRange("interval out of range".into()))?;
    let days = interval
        .days
        .checked_add(days)
        .ok_or_else(|| FuncError::DateTimeFieldOutOfRange("interval out of range".into()))?;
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
        .ok_or_else(|| FuncError::DateTimeFieldOutOfRange("interval out of range".into()))?;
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

/// Extracts a `timetz` argument.
fn timetz_arg(args: &[Datum], index: usize) -> Result<TimeTz, FuncError> {
    match args.get(index) {
        Some(Datum::TimeTz(value)) => Ok(*value),
        other => Err(wrong_type("time with time zone", other)),
    }
}

/// Extracts a `time` argument.
fn time_arg(args: &[Datum], index: usize) -> Result<Time, FuncError> {
    match args.get(index) {
        Some(Datum::Time(value)) => Ok(*value),
        other => Err(wrong_type("time", other)),
    }
}

/// Extracts a `date` argument.
fn date_arg(args: &[Datum], index: usize) -> Result<Date, FuncError> {
    match args.get(index) {
        Some(Datum::Date(value)) => Ok(*value),
        other => Err(wrong_type("date", other)),
    }
}

/// `time(timetz)`.
fn time_from_timetz(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Time(timetz_arg(args, 0)?.time()))
}

/// `timetz(time)`.
fn timetz_from_time(args: &[Datum]) -> Result<Datum, FuncError> {
    TimeTz::from_time(time_arg(args, 0)?, 0)
        .map(Datum::TimeTz)
        .map_err(timetz_error)
}

/// `timetz(timestamp)`.
fn timetz_from_timestamp(args: &[Datum]) -> Result<Datum, FuncError> {
    let timestamp = timestamp_arg(args, 0)?;
    TimeTz::from_time(timestamp.time(), 0)
        .map(Datum::TimeTz)
        .map_err(timetz_error)
}

/// `timetz(timestamptz)`.
fn timetz_from_timestamptz(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.get(0) {
        Some(Datum::TimestampTz(value)) => TimeTz::from_time(value.as_timestamp().time(), 0)
            .map(Datum::TimeTz)
            .map_err(timetz_error),
        other => Err(wrong_type("timestamp with time zone", other)),
    }
}

/// Maps a `TimeTz` construction error.
fn timetz_error(error: rusty_types::TypeError) -> FuncError {
    match error {
        rusty_types::TypeError::TimeZoneOutOfRange(message) => FuncError::TimeZoneOutOfRange(
            format!("time zone displacement out of range: \"{message}\""),
        ),
        _ => FuncError::InvalidArgument(error.to_string()),
    }
}

/// `time + interval`.
fn time_plus_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Time(
        time_arg(args, 0)?.add_interval(interval_arg(args, 1)?),
    ))
}

/// `time - interval`.
fn time_minus_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Time(
        time_arg(args, 0)?.sub_interval(interval_arg(args, 1)?),
    ))
}

/// `interval + time`.
fn interval_plus_time(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Time(
        time_arg(args, 1)?.add_interval(interval_arg(args, 0)?),
    ))
}

/// `time - time`.
fn time_minus_time(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Interval(
        time_arg(args, 0)?.difference(time_arg(args, 1)?),
    ))
}

/// `timetz + interval`.
fn timetz_plus_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::TimeTz(
        timetz_arg(args, 0)?.add_interval(interval_arg(args, 1)?),
    ))
}

/// `timetz - interval`.
fn timetz_minus_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::TimeTz(
        timetz_arg(args, 0)?.sub_interval(interval_arg(args, 1)?),
    ))
}

/// `interval + timetz`.
fn interval_plus_timetz(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::TimeTz(
        timetz_arg(args, 1)?.add_interval(interval_arg(args, 0)?),
    ))
}

/// `interval + interval`.
fn interval_add(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = interval_arg(args, 0)?;
    let right = interval_arg(args, 1)?;
    if !left.is_finite() || !right.is_finite() {
        if !left.is_finite() && !right.is_finite() {
            if left.is_positive_infinity() == right.is_positive_infinity() {
                return Ok(Datum::Interval(left));
            }
            return Err(FuncError::DateTimeFieldOutOfRange("interval out of range".into()));
        }
        let infinite = if left.is_finite() { right } else { left };
        let finite = if left.is_finite() { left } else { right };
        let positive = if infinite.is_positive_infinity() {
            finite.days >= 0 && finite.months >= 0 && finite.micros >= 0
        } else {
            finite.days <= 0 && finite.months <= 0 && finite.micros <= 0
        };
        return Ok(Datum::Interval(if positive {
            if infinite.is_positive_infinity() {
                Interval::INFINITY
            } else {
                Interval::NEG_INFINITY
            }
        } else if infinite.is_positive_infinity() {
            Interval::NEG_INFINITY
        } else {
            Interval::INFINITY
        }));
    }
    let months = left
        .months
        .checked_add(right.months)
        .ok_or_else(|| FuncError::DateTimeFieldOutOfRange("interval out of range".into()))?;
    let days = left
        .days
        .checked_add(right.days)
        .ok_or_else(|| FuncError::DateTimeFieldOutOfRange("interval out of range".into()))?;
    let micros = left
        .micros
        .checked_add(right.micros)
        .ok_or_else(|| FuncError::DateTimeFieldOutOfRange("interval out of range".into()))?;
    Ok(Datum::Interval(Interval::new(months, days, micros)))
}

/// `interval - interval`.
fn interval_sub(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = interval_arg(args, 0)?;
    let right = interval_arg(args, 1)?;
    let negated = interval_neg_value(right)?;
    interval_add(&[Datum::Interval(left), Datum::Interval(negated)])
}

/// Negates an interval.
fn interval_neg_value(interval: Interval) -> Result<Interval, FuncError> {
    if !interval.is_finite() {
        return Ok(if interval.is_positive_infinity() {
            Interval::NEG_INFINITY
        } else {
            Interval::INFINITY
        });
    }
    Ok(Interval::new(
        interval
            .months
            .checked_neg()
            .ok_or_else(|| FuncError::DateTimeFieldOutOfRange("interval out of range".into()))?,
        interval
            .days
            .checked_neg()
            .ok_or_else(|| FuncError::DateTimeFieldOutOfRange("interval out of range".into()))?,
        interval
            .micros
            .checked_neg()
            .ok_or_else(|| FuncError::DateTimeFieldOutOfRange("interval out of range".into()))?,
    ))
}

/// `- interval`.
fn interval_neg(args: &[Datum]) -> Result<Datum, FuncError> {
    interval_neg_value(interval_arg(args, 0)?).map(Datum::Interval)
}

/// Scales an interval by a `float8` factor following PostgreSQL's field
/// normalization (a fractional month becomes 30 days, a fractional day becomes
/// hours).
fn scale_interval_float(interval: Interval, factor: f64) -> Result<Interval, FuncError> {
    if !interval.is_finite() {
        if factor == 0.0 || factor.is_nan() {
            return Err(FuncError::DateTimeFieldOutOfRange("interval out of range".into()));
        }
        if (factor > 0.0) == interval.is_positive_infinity() {
            return Ok(Interval::INFINITY);
        }
        return Ok(Interval::NEG_INFINITY);
    }
    if !factor.is_finite() {
        if interval.is_zero() {
            return Err(FuncError::DateTimeFieldOutOfRange("interval out of range".into()));
        }
        return Ok(if factor.is_sign_negative() {
            Interval::NEG_INFINITY
        } else {
            Interval::INFINITY
        });
    }
    let months = f64::from(interval.months) * factor;
    let whole_months = months.trunc();
    let fractional_months = months - whole_months;
    let days = f64::from(interval.days) * factor + fractional_months * 30.0;
    let whole_days = days.trunc();
    let fractional_days = days - whole_days;
    let micros = interval.micros as f64 * factor + fractional_days * MICROS_PER_DAY as f64;
    if !months.is_finite() || !days.is_finite() || !micros.is_finite() {
        return Err(FuncError::DateTimeFieldOutOfRange("interval out of range".into()));
    }
    let months = i32::try_from(whole_months as i64)
        .map_err(|_| FuncError::DateTimeFieldOutOfRange("interval out of range".into()))?;
    let days = i32::try_from(whole_days as i64)
        .map_err(|_| FuncError::DateTimeFieldOutOfRange("interval out of range".into()))?;
    let micros = i64::try_from(micros.round() as i128)
        .map_err(|_| FuncError::DateTimeFieldOutOfRange("interval out of range".into()))?;
    Ok(Interval::new(months, days, micros))
}

/// `interval * float8`.
fn interval_mul(args: &[Datum]) -> Result<Datum, FuncError> {
    let interval = interval_arg(args, 0)?;
    let factor = float8_arg(args, 1)?;
    scale_interval_float(interval, factor).map(Datum::Interval)
}

/// `float8 * interval`.
fn float_mul_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    let factor = float8_arg(args, 0)?;
    let interval = interval_arg(args, 1)?;
    scale_interval_float(interval, factor).map(Datum::Interval)
}

/// `interval / float8`.
fn interval_div(args: &[Datum]) -> Result<Datum, FuncError> {
    let interval = interval_arg(args, 0)?;
    let divisor = float8_arg(args, 1)?;
    if divisor == 0.0 {
        return Err(FuncError::DivisionByZero);
    }
    scale_interval_float(interval, 1.0 / divisor).map(Datum::Interval)
}

/// `date + interval`.
fn date_plus_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    date_interval(args, 1)
}

/// `date - interval`.
fn date_minus_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    date_interval(args, -1)
}

/// Adds a signed interval to a date.
fn date_interval(args: &[Datum], sign: i64) -> Result<Datum, FuncError> {
    let date = date_arg(args, 0)?;
    let interval = scale_interval(interval_arg(args, 1)?, sign)?;
    let base = Timestamp::from_date_time(date, Time::MIDNIGHT)
        .map_err(|_| FuncError::DateTimeFieldOutOfRange("timestamp out of range".into()))?;
    base.add_interval(interval)
        .map(Datum::Timestamp)
        .map_err(|error| match error {
            rusty_types::TypeError::OutOfRange(_) => {
                FuncError::DateTimeFieldOutOfRange("timestamp out of range".into())
            }
            _ => FuncError::DateTimeFieldOutOfRange("timestamp out of range".into()),
        })
}

/// `date + time`.
fn date_plus_time(args: &[Datum]) -> Result<Datum, FuncError> {
    let date = date_arg(args, 0)?;
    let time = time_arg(args, 1)?;
    Timestamp::from_date_time(date, time)
        .map(Datum::Timestamp)
        .map_err(|_| FuncError::Overflow)
}

/// `time + date`.
fn time_plus_date(args: &[Datum]) -> Result<Datum, FuncError> {
    let time = time_arg(args, 0)?;
    let date = date_arg(args, 1)?;
    Timestamp::from_date_time(date, time)
        .map(Datum::Timestamp)
        .map_err(|_| FuncError::Overflow)
}

/// Adds a `timetz` to a date, producing a `timestamptz`.
fn date_timetz_impl(date: Date, time: TimeTz) -> Result<Datum, FuncError> {
    let base = Timestamp::from_date_time(date, Time::MIDNIGHT).map_err(|_| FuncError::Overflow)?;
    let delta = time.micros() - i64::from(time.offset_seconds()) * MICROS_PER_SECOND;
    let micros = base
        .micros()
        .checked_add(delta)
        .ok_or(FuncError::Overflow)?;
    Ok(Datum::TimestampTz(TimestampTz::from_micros(micros)))
}

/// `date + timetz`.
fn date_plus_timetz(args: &[Datum]) -> Result<Datum, FuncError> {
    date_timetz_impl(date_arg(args, 0)?, timetz_arg(args, 1)?)
}

/// `timetz + date`.
fn timetz_plus_date(args: &[Datum]) -> Result<Datum, FuncError> {
    date_timetz_impl(date_arg(args, 1)?, timetz_arg(args, 0)?)
}

/// `timestamptz + interval`.
fn timestamptz_plus_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    let timestamp = timestamptz_arg(args, 0)?;
    let interval = interval_arg(args, 1)?;
    timestamp
        .as_timestamp()
        .add_interval(interval)
        .map(|value| Datum::TimestampTz(TimestampTz::from_micros(value.micros())))
        .map_err(|error| match error {
            rusty_types::TypeError::OutOfRange(_) => {
                FuncError::DateTimeFieldOutOfRange("timestamp out of range".into())
            }
            _ => FuncError::DateTimeFieldOutOfRange("timestamp out of range".into()),
        })
}

/// `timestamptz - interval`.
fn timestamptz_minus_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    let timestamp = timestamptz_arg(args, 0)?;
    let interval = scale_interval(interval_arg(args, 1)?, -1)?;
    timestamp
        .as_timestamp()
        .add_interval(interval)
        .map(|value| Datum::TimestampTz(TimestampTz::from_micros(value.micros())))
        .map_err(|error| match error {
            rusty_types::TypeError::OutOfRange(_) => {
                FuncError::DateTimeFieldOutOfRange("timestamp out of range".into())
            }
            _ => FuncError::DateTimeFieldOutOfRange("timestamp out of range".into()),
        })
}

/// `date_add(timestamptz, interval, text)`: adds an interval in the named
/// time zone.
fn timestamptz_plus_interval_at_zone(args: &[Datum]) -> Result<Datum, FuncError> {
    timestamptz_shift_at_zone(args, 1)
}

/// `date_subtract(timestamptz, interval, text)`: subtracts an interval in the
/// named time zone.
fn timestamptz_minus_interval_at_zone(args: &[Datum]) -> Result<Datum, FuncError> {
    timestamptz_shift_at_zone(args, -1)
}

/// Adds a signed interval to a timestamptz in the named time zone.
fn timestamptz_shift_at_zone(args: &[Datum], sign: i64) -> Result<Datum, FuncError> {
    let timestamp = timestamptz_arg(args, 0)?;
    let interval = scale_interval(interval_arg(args, 1)?, sign)?;
    let zone_name = text_arg(args, 2)?;
    if !timestamp.is_finite() {
        return Ok(Datum::TimestampTz(timestamp));
    }
    let zone = resolve_timezone(zone_name)?;
    let local = timestamp.at_time_zone(&zone);
    let shifted = local.add_interval(interval).map_err(|error| match error {
        rusty_types::TypeError::OutOfRange(_) => {
            FuncError::DateTimeFieldOutOfRange("timestamp out of range".into())
        }
        _ => FuncError::Overflow,
    })?;
    shifted
        .at_time_zone(&zone)
        .map(Datum::TimestampTz)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))
}

/// `interval_pl_date(interval, date) -> timestamp`.
fn interval_plus_date(args: &[Datum]) -> Result<Datum, FuncError> {
    let interval = interval_arg(args, 0)?;
    let date = date_arg(args, 1)?;
    let base = Timestamp::from_date_time(date, Time::MIDNIGHT).map_err(|_| FuncError::Overflow)?;
    base.add_interval(interval)
        .map(Datum::Timestamp)
        .map_err(|error| match error {
            rusty_types::TypeError::OutOfRange(_) => {
                FuncError::DateTimeFieldOutOfRange("timestamp out of range".into())
            }
            _ => FuncError::Overflow,
        })
}

/// `interval_pl_timestamp(interval, timestamp) -> timestamp`.
fn interval_plus_timestamp(args: &[Datum]) -> Result<Datum, FuncError> {
    let timestamp = timestamp_arg(args, 1)?;
    let interval = interval_arg(args, 0)?;
    timestamp
        .add_interval(interval)
        .map(Datum::Timestamp)
        .map_err(|error| match error {
            rusty_types::TypeError::OutOfRange(_) => {
                FuncError::DateTimeFieldOutOfRange("timestamp out of range".into())
            }
            _ => FuncError::Overflow,
        })
}

/// `interval_pl_timestamptz(interval, timestamptz) -> timestamptz`.
fn interval_plus_timestamptz(args: &[Datum]) -> Result<Datum, FuncError> {
    let timestamp = timestamptz_arg(args, 1)?;
    let interval = interval_arg(args, 0)?;
    timestamp
        .as_timestamp()
        .add_interval(interval)
        .map(|value| Datum::TimestampTz(TimestampTz::from_micros(value.micros())))
        .map_err(|error| match error {
            rusty_types::TypeError::OutOfRange(_) => {
                FuncError::DateTimeFieldOutOfRange("timestamp out of range".into())
            }
            _ => FuncError::Overflow,
        })
}

/// `integer_pl_date(integer, date) -> date`.
fn integer_plus_date(args: &[Datum]) -> Result<Datum, FuncError> {
    let days = int4_arg(args, 0)?;
    let date = date_arg(args, 1)?;
    date.add_days(days)
        .map(Datum::Date)
        .map_err(|_| FuncError::DateTimeFieldOutOfRange("date out of range".into()))
}

/// `timestamptz - timestamptz`.
fn timestamptz_minus_timestamptz(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = timestamptz_arg(args, 0)?;
    let right = timestamptz_arg(args, 1)?;
    let difference = left
        .micros()
        .checked_sub(right.micros())
        .ok_or(FuncError::Overflow)?;
    let days = difference.div_euclid(MICROS_PER_DAY);
    let micros = difference.rem_euclid(MICROS_PER_DAY);
    let days = i32::try_from(days).map_err(|_| FuncError::Overflow)?;
    Ok(Datum::Interval(Interval::new(0, days, micros)))
}

/// Extracts a `timestamptz` argument.
fn timestamptz_arg(args: &[Datum], index: usize) -> Result<TimestampTz, FuncError> {
    match args.get(index) {
        Some(Datum::TimestampTz(value)) => Ok(*value),
        other => Err(wrong_type("timestamp with time zone", other)),
    }
}

/// `isfinite(date|timestamp|timestamptz|interval)`.
fn isfinite(args: &[Datum]) -> Result<Datum, FuncError> {
    let finite = match args.first() {
        Some(Datum::Date(value)) => value.is_finite(),
        Some(Datum::Timestamp(value)) => value.is_finite(),
        Some(Datum::TimestampTz(value)) => value.is_finite(),
        Some(Datum::Interval(value)) => value.is_finite(),
        other => return Err(wrong_type("date/time value", other)),
    };
    Ok(Datum::Bool(finite))
}

/// Returns the current Unix epoch seconds.
fn current_epoch_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// Resolves a time zone name from the embedded database.
fn resolve_timezone(name: &str) -> Result<rusty_types::timezone::TimeZone, FuncError> {
    let mut database = TimeZoneDatabase::embedded();
    database.resolve(name).map_err(|_| {
        FuncError::InvalidArgument(format!("time zone \"{name}\" not recognized"))
    })
}

/// `timezone(text, timetz)`: converts the timetz to the named zone.
fn timezone_text_timetz(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    let value = timetz_arg(args, 1)?;
    let zone = resolve_timezone(name)?;
    let offset = zone.utc_offset_at(current_epoch_seconds());
    let utc_micros = value.time().micros() - i64::from(value.offset_seconds()) * MICROS_PER_SECOND;
    let local_micros =
        (utc_micros + i64::from(offset) * MICROS_PER_SECOND).rem_euclid(MICROS_PER_DAY);
    let time = Time::from_micros(local_micros).map_err(timetz_error)?;
    TimeTz::from_time(time, offset)
        .map(Datum::TimeTz)
        .map_err(timetz_error)
}

/// `timezone(timetz)`: converts the timetz to the session zone (UTC).
fn timezone_timetz_utc(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = timetz_arg(args, 0)?;
    let utc_micros = (value.time().micros()
        - i64::from(value.offset_seconds()) * MICROS_PER_SECOND)
        .rem_euclid(MICROS_PER_DAY);
    let time = Time::from_micros(utc_micros).map_err(timetz_error)?;
    TimeTz::from_time(time, 0)
        .map(Datum::TimeTz)
        .map_err(timetz_error)
}

/// `timezone(text, timestamptz)`: renders the instant as local time in the
/// named zone.
fn timezone_text_timestamptz(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    let value = timestamptz_arg(args, 1)?;
    if !value.is_finite() {
        return Ok(Datum::Timestamp(value.as_timestamp()));
    }
    let zone = resolve_timezone(name)?;
    let local = value.at_time_zone(&zone);
    Ok(Datum::Timestamp(local))
}

/// `timezone(text, timestamp)`: interprets the local time in the named zone.
fn timezone_text_timestamp(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    let timestamp = timestamp_arg(args, 1)?;
    if !timestamp.is_finite() {
        return Ok(Datum::TimestampTz(TimestampTz::from_micros(
            timestamp.micros(),
        )));
    }
    let zone = resolve_timezone(name)?;
    timestamp
        .at_time_zone(&zone)
        .map(Datum::TimestampTz)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))
}
