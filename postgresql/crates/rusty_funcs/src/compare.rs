//! Comparison and boolean functions over the core datum types.

use std::cmp::Ordering;

use rusty_types::datetime::Interval;
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::OID_BOOL;

use crate::error::FuncError;
use crate::registry::{OID_ANY, Registry, scalar};

/// Registers `eq`, `ne`, `lt`, `le`, `gt`, `ge` and the boolean operators.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    let any_pair = &[OID_ANY, OID_ANY];
    scalar(registry, "eq", any_pair, OID_BOOL, true, eq)?;
    scalar(registry, "ne", any_pair, OID_BOOL, true, ne)?;
    scalar(registry, "lt", any_pair, OID_BOOL, true, lt)?;
    scalar(registry, "le", any_pair, OID_BOOL, true, le)?;
    scalar(registry, "gt", any_pair, OID_BOOL, true, gt)?;
    scalar(registry, "ge", any_pair, OID_BOOL, true, ge)?;
    scalar(registry, "not", &[OID_BOOL], OID_BOOL, true, not)?;
    scalar(
        registry,
        "and",
        &[OID_BOOL, OID_BOOL],
        OID_BOOL,
        false,
        bool_and,
    )?;
    scalar(
        registry,
        "or",
        &[OID_BOOL, OID_BOOL],
        OID_BOOL,
        false,
        bool_or,
    )?;
    Ok(())
}

/// Microseconds in one day.
const MICROS_PER_DAY: i128 = 86_400_000_000;

/// Compares two non-null values, mixing numeric types and date/time types.
///
/// Integers compare exactly, integers and `numeric` compare as `numeric`,
/// and anything involving a float compares as `double precision` with
/// PostgreSQL's ordering where `NaN` sorts above every number. `date` and
/// `timestamp` compare as timestamps. Other types compare only with
/// themselves.
///
/// # Errors
///
/// Returns [`FuncError::InvalidArgument`] for values with no common
/// comparison, or for `NULL`.
pub(crate) fn compare_values(left: &Datum, right: &Datum) -> Result<Ordering, FuncError> {
    match (left, right) {
        (Datum::Bool(a), Datum::Bool(b)) => Ok(a.cmp(b)),
        (Datum::Text(a), Datum::Text(b)) => Ok(a.cmp(b)),
        (Datum::Json(a), Datum::Json(b)) | (Datum::Jsonb(a), Datum::Jsonb(b)) => Ok(a.cmp(b)),
        (Datum::Json(a), Datum::Jsonb(b)) | (Datum::Jsonb(a), Datum::Json(b)) => Ok(a.cmp(b)),
        (Datum::Bytea(a), Datum::Bytea(b)) => Ok(a.cmp(b)),
        (Datum::Interval(a), Datum::Interval(b)) => Ok(compare_intervals(a, b)),
        _ => {
            if let (Some(left), Some(right)) = (temporal_micros(left), temporal_micros(right)) {
                return Ok(left.cmp(&right));
            }
            if is_numeric(left) && is_numeric(right) {
                return Ok(compare_numerics(left, right));
            }
            Err(FuncError::InvalidArgument(format!(
                "cannot compare type {} with type {}",
                left.type_name(),
                right.type_name()
            )))
        }
    }
}

/// Returns whether a datum belongs to the numeric type family.
fn is_numeric(value: &Datum) -> bool {
    matches!(
        value,
        Datum::Int2(_)
            | Datum::Int4(_)
            | Datum::Int8(_)
            | Datum::Float4(_)
            | Datum::Float8(_)
            | Datum::Numeric(_)
    )
}

/// The microsecond instant of a date/timestamp value.
fn temporal_micros(value: &Datum) -> Option<i128> {
    match value {
        Datum::Date(date) => Some(i128::from(date.days()) * MICROS_PER_DAY),
        Datum::Timestamp(timestamp) => Some(i128::from(timestamp.micros())),
        Datum::TimestampTz(timestamp) => Some(i128::from(timestamp.micros())),
        _ => None,
    }
}

/// Compares two numeric-family values.
fn compare_numerics(left: &Datum, right: &Datum) -> Ordering {
    if matches!(left, Datum::Float4(_) | Datum::Float8(_))
        || matches!(right, Datum::Float4(_) | Datum::Float8(_))
    {
        return cmp_f64(as_f64(left), as_f64(right));
    }
    if matches!(left, Datum::Numeric(_)) || matches!(right, Datum::Numeric(_)) {
        return as_numeric(left).cmp(&as_numeric(right));
    }
    as_i64(left).cmp(&as_i64(right))
}

/// Converts a numeric-family value to `i64`.
fn as_i64(value: &Datum) -> i64 {
    match value {
        Datum::Int2(value) => i64::from(*value),
        Datum::Int4(value) => i64::from(*value),
        Datum::Int8(value) => *value,
        _ => 0,
    }
}

/// Converts a numeric-family value to `f64`.
fn as_f64(value: &Datum) -> f64 {
    match value {
        Datum::Int2(value) => f64::from(*value),
        Datum::Int4(value) => f64::from(*value),
        Datum::Int8(value) => *value as f64,
        Datum::Float4(value) => f64::from(*value),
        Datum::Float8(value) => *value,
        Datum::Numeric(value) => value.to_string().parse().unwrap_or(f64::NAN),
        _ => f64::NAN,
    }
}

/// Converts a numeric-family value to `numeric`.
fn as_numeric(value: &Datum) -> Numeric {
    match value {
        Datum::Int2(value) => Numeric::from_i64(i64::from(*value)),
        Datum::Int4(value) => Numeric::from_i64(i64::from(*value)),
        Datum::Int8(value) => Numeric::from_i64(*value),
        Datum::Numeric(value) => value.clone(),
        _ => Numeric::zero(),
    }
}

/// Compares floats with PostgreSQL's ordering, where `NaN` is the largest value.
fn cmp_f64(left: f64, right: f64) -> Ordering {
    match (left.is_nan(), right.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => left.partial_cmp(&right).unwrap_or(Ordering::Equal),
    }
}

/// Compares intervals as PostgreSQL does, treating a month as 30 days.
fn compare_intervals(left: &Interval, right: &Interval) -> Ordering {
    interval_micros(left).cmp(&interval_micros(right))
}

/// The approximate microsecond length of an interval.
fn interval_micros(value: &Interval) -> i128 {
    i128::from(value.months) * 30 * MICROS_PER_DAY
        + i128::from(value.days) * MICROS_PER_DAY
        + i128::from(value.micros)
}

/// Turns a comparison into a boolean datum.
fn compare(args: &[Datum], predicate: fn(Ordering) -> bool) -> Result<Datum, FuncError> {
    let ordering = compare_values(arg(args, 0), arg(args, 1))?;
    Ok(Datum::Bool(predicate(ordering)))
}

/// Returns argument `index`, or an error when the call is malformed.
fn arg(args: &[Datum], index: usize) -> &Datum {
    args.get(index).unwrap_or(&Datum::Null)
}

/// `eq(a, b)`.
fn eq(args: &[Datum]) -> Result<Datum, FuncError> {
    compare(args, Ordering::is_eq)
}

/// `ne(a, b)`.
fn ne(args: &[Datum]) -> Result<Datum, FuncError> {
    compare(args, Ordering::is_ne)
}

/// `lt(a, b)`.
fn lt(args: &[Datum]) -> Result<Datum, FuncError> {
    compare(args, Ordering::is_lt)
}

/// `le(a, b)`.
fn le(args: &[Datum]) -> Result<Datum, FuncError> {
    compare(args, Ordering::is_le)
}

/// `gt(a, b)`.
fn gt(args: &[Datum]) -> Result<Datum, FuncError> {
    compare(args, Ordering::is_gt)
}

/// `ge(a, b)`.
fn ge(args: &[Datum]) -> Result<Datum, FuncError> {
    compare(args, Ordering::is_ge)
}

/// `not(boolean)`.
fn not(args: &[Datum]) -> Result<Datum, FuncError> {
    match arg(args, 0) {
        Datum::Bool(value) => Ok(Datum::Bool(!value)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected boolean, got {}",
            other.type_name()
        ))),
    }
}

/// Extracts an optional boolean argument for three-valued logic.
fn bool_or_null(args: &[Datum], index: usize) -> Result<Option<bool>, FuncError> {
    match arg(args, index) {
        Datum::Null => Ok(None),
        Datum::Bool(value) => Ok(Some(*value)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected boolean, got {}",
            other.type_name()
        ))),
    }
}

/// SQL `AND` with three-valued logic.
fn bool_and(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = bool_or_null(args, 0)?;
    let right = bool_or_null(args, 1)?;
    Ok(if left == Some(false) || right == Some(false) {
        Datum::Bool(false)
    } else if left == Some(true) && right == Some(true) {
        Datum::Bool(true)
    } else {
        Datum::Null
    })
}

/// SQL `OR` with three-valued logic.
fn bool_or(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = bool_or_null(args, 0)?;
    let right = bool_or_null(args, 1)?;
    Ok(if left == Some(true) || right == Some(true) {
        Datum::Bool(true)
    } else if left == Some(false) && right == Some(false) {
        Datum::Bool(false)
    } else {
        Datum::Null
    })
}
