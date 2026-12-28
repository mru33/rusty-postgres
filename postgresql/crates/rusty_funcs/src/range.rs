//! Range and multirange constructors, accessors and operators.
//!
//! Operators are registered once per range type with exact OIDs. The
//! implementations dispatch on the concrete [`RangeDatum`] or
//! [`MultirangeDatum`] variant, so a mismatched pair such as `int4range` and
//! `daterange` is rejected at run time.

use rusty_types::datetime::{Date, Timestamp};
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BOOL, OID_DATE, OID_DATEMULTIRANGE, OID_DATERANGE, OID_INT4, OID_INT4MULTIRANGE,
    OID_INT4RANGE, OID_INT8, OID_INT8MULTIRANGE, OID_INT8RANGE, OID_NUMERIC, OID_NUMMULTIRANGE,
    OID_NUMRANGE, OID_TEXT, OID_TIMESTAMP, OID_TSMULTIRANGE, OID_TSRANGE,
};
use rusty_types::range::{
    Bound, DateMultirange, DateRange, Int4Multirange, Int4Range, Int8Multirange, Int8Range,
    Multirange, MultirangeDatum, NumericMultirange, Range, RangeDatum, TimestampMultirange,
};

use crate::aggregate::AggregateKind;
use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, Volatility};
use crate::registry::{Registry, scalar};

/// Registers the operators for one range type and its multirange.
macro_rules! register_family {
    ($registry:expr, $oid:expr, $moid:expr, $elem:expr) => {{
        scalar(
            $registry,
            "&&",
            &[$oid, $oid],
            OID_BOOL,
            true,
            range_overlaps,
        )?;
        scalar(
            $registry,
            "@>",
            &[$oid, $oid],
            OID_BOOL,
            true,
            range_contains,
        )?;
        scalar(
            $registry,
            "<@",
            &[$oid, $oid],
            OID_BOOL,
            true,
            range_contained,
        )?;
        scalar($registry, "<<", &[$oid, $oid], OID_BOOL, true, range_left)?;
        scalar($registry, ">>", &[$oid, $oid], OID_BOOL, true, range_right)?;
        scalar(
            $registry,
            "-|-",
            &[$oid, $oid],
            OID_BOOL,
            true,
            range_adjacent,
        )?;
        scalar($registry, "+", &[$oid, $oid], $oid, true, range_union)?;
        scalar(
            $registry,
            "*",
            &[$oid, $oid],
            $oid,
            true,
            range_intersection,
        )?;
        scalar($registry, "-", &[$oid, $oid], $oid, true, range_difference)?;

        scalar(
            $registry,
            "&&",
            &[$moid, $moid],
            OID_BOOL,
            true,
            multi_overlaps,
        )?;
        scalar(
            $registry,
            "@>",
            &[$moid, $moid],
            OID_BOOL,
            true,
            multi_contains,
        )?;
        scalar(
            $registry,
            "<@",
            &[$moid, $moid],
            OID_BOOL,
            true,
            multi_contained,
        )?;
        scalar($registry, "<<", &[$moid, $moid], OID_BOOL, true, multi_left)?;
        scalar(
            $registry,
            ">>",
            &[$moid, $moid],
            OID_BOOL,
            true,
            multi_right,
        )?;
        scalar(
            $registry,
            "-|-",
            &[$moid, $moid],
            OID_BOOL,
            true,
            multi_adjacent,
        )?;
        scalar($registry, "+", &[$moid, $moid], $moid, true, multi_union)?;
        scalar(
            $registry,
            "*",
            &[$moid, $moid],
            $moid,
            true,
            multi_intersection,
        )?;
        scalar(
            $registry,
            "-",
            &[$moid, $moid],
            $moid,
            true,
            multi_difference,
        )?;

        scalar(
            $registry,
            "@>",
            &[$oid, $elem],
            OID_BOOL,
            true,
            range_contains_element,
        )?;
        scalar(
            $registry,
            "<@",
            &[$elem, $oid],
            OID_BOOL,
            true,
            element_contained_range,
        )?;
        scalar(
            $registry,
            "@>",
            &[$moid, $oid],
            OID_BOOL,
            true,
            multi_contains_range,
        )?;
        scalar(
            $registry,
            "<@",
            &[$oid, $moid],
            OID_BOOL,
            true,
            range_contained_multi,
        )?;
        scalar(
            $registry,
            "@>",
            &[$moid, $elem],
            OID_BOOL,
            true,
            multi_contains_element,
        )?;
        scalar(
            $registry,
            "<@",
            &[$elem, $moid],
            OID_BOOL,
            true,
            element_contained_multi,
        )?;
    }};
}

/// Registers range constructors, accessors, operators and `range_agg`.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    scalar(
        registry,
        "int4range",
        &[OID_INT4, OID_INT4],
        OID_INT4RANGE,
        false,
        int4range,
    )?;
    scalar(
        registry,
        "int4range",
        &[OID_INT4, OID_INT4, OID_TEXT],
        OID_INT4RANGE,
        false,
        int4range,
    )?;
    scalar(
        registry,
        "int8range",
        &[OID_INT8, OID_INT8],
        OID_INT8RANGE,
        false,
        int8range,
    )?;
    scalar(
        registry,
        "int8range",
        &[OID_INT8, OID_INT8, OID_TEXT],
        OID_INT8RANGE,
        false,
        int8range,
    )?;
    scalar(
        registry,
        "numrange",
        &[OID_NUMERIC, OID_NUMERIC],
        OID_NUMRANGE,
        false,
        numrange,
    )?;
    scalar(
        registry,
        "numrange",
        &[OID_NUMERIC, OID_NUMERIC, OID_TEXT],
        OID_NUMRANGE,
        false,
        numrange,
    )?;
    scalar(
        registry,
        "daterange",
        &[OID_DATE, OID_DATE],
        OID_DATERANGE,
        false,
        daterange,
    )?;
    scalar(
        registry,
        "daterange",
        &[OID_DATE, OID_DATE, OID_TEXT],
        OID_DATERANGE,
        false,
        daterange,
    )?;
    scalar(
        registry,
        "tsrange",
        &[OID_TIMESTAMP, OID_TIMESTAMP],
        OID_TSRANGE,
        false,
        tsrange,
    )?;
    scalar(
        registry,
        "tsrange",
        &[OID_TIMESTAMP, OID_TIMESTAMP, OID_TEXT],
        OID_TSRANGE,
        false,
        tsrange,
    )?;

    scalar(
        registry,
        "lower",
        &[crate::registry::OID_ANY],
        crate::registry::OID_ANY,
        true,
        range_lower,
    )?;
    scalar(
        registry,
        "upper",
        &[crate::registry::OID_ANY],
        crate::registry::OID_ANY,
        true,
        range_upper,
    )?;
    scalar(
        registry,
        "lower_inc",
        &[crate::registry::OID_ANY],
        OID_BOOL,
        true,
        lower_inc,
    )?;
    scalar(
        registry,
        "upper_inc",
        &[crate::registry::OID_ANY],
        OID_BOOL,
        true,
        upper_inc,
    )?;
    scalar(
        registry,
        "lower_inf",
        &[crate::registry::OID_ANY],
        OID_BOOL,
        true,
        lower_inf,
    )?;
    scalar(
        registry,
        "upper_inf",
        &[crate::registry::OID_ANY],
        OID_BOOL,
        true,
        upper_inf,
    )?;
    scalar(
        registry,
        "isempty",
        &[crate::registry::OID_ANY],
        OID_BOOL,
        true,
        isempty,
    )?;
    scalar(
        registry,
        "range_merge",
        &[crate::registry::OID_ANY],
        crate::registry::OID_ANY,
        true,
        range_merge,
    )?;

    register_family!(registry, OID_INT4RANGE, OID_INT4MULTIRANGE, OID_INT4);
    register_family!(registry, OID_INT8RANGE, OID_INT8MULTIRANGE, OID_INT8);
    register_family!(registry, OID_NUMRANGE, OID_NUMMULTIRANGE, OID_NUMERIC);
    register_family!(registry, OID_DATERANGE, OID_DATEMULTIRANGE, OID_DATE);
    register_family!(registry, OID_TSRANGE, OID_TSMULTIRANGE, OID_TIMESTAMP);

    scalar(
        registry,
        "int4multirange",
        &[crate::registry::OID_ANY],
        OID_INT4MULTIRANGE,
        true,
        int4multirange_ctor,
    )?;
    scalar(
        registry,
        "int8multirange",
        &[crate::registry::OID_ANY],
        OID_INT8MULTIRANGE,
        true,
        int8multirange_ctor,
    )?;
    scalar(
        registry,
        "nummultirange",
        &[crate::registry::OID_ANY],
        OID_NUMMULTIRANGE,
        true,
        nummultirange_ctor,
    )?;
    scalar(
        registry,
        "datemultirange",
        &[crate::registry::OID_ANY],
        OID_DATEMULTIRANGE,
        true,
        datemultirange_ctor,
    )?;
    scalar(
        registry,
        "tsmultirange",
        &[crate::registry::OID_ANY],
        OID_TSMULTIRANGE,
        true,
        tsmultirange_ctor,
    )?;

    registry.register_builtin(
        "range_agg",
        &[crate::registry::OID_ANY],
        crate::registry::OID_ANY,
        FunctionKind::Aggregate,
        Volatility::Immutable,
        false,
        Implementation::Aggregate(AggregateKind::RangeAgg),
    )?;
    Ok(())
}

/// Parses a range constructor's bound flags, defaulting to `[)`.
fn bound_flags(args: &[Datum]) -> Result<(bool, bool), FuncError> {
    match args.get(2) {
        None | Some(Datum::Null) => Ok((true, false)),
        Some(Datum::Text(flags)) => {
            let bytes = flags.as_bytes();
            if bytes.len() != 2 {
                return Err(FuncError::InvalidArgument(
                    "invalid range bound flags".into(),
                ));
            }
            let lower = match bytes[0] {
                b'[' => true,
                b'(' => false,
                _ => {
                    return Err(FuncError::InvalidArgument(
                        "invalid range bound flags".into(),
                    ));
                }
            };
            let upper = match bytes[1] {
                b']' => true,
                b')' => false,
                _ => {
                    return Err(FuncError::InvalidArgument(
                        "invalid range bound flags".into(),
                    ));
                }
            };
            Ok((lower, upper))
        }
        other => Err(wrong_type("text", other)),
    }
}

/// Builds a range from two optional endpoint datums and optional flags.
fn build_range<T, F>(args: &[Datum], parse: F) -> Result<Range<T>, FuncError>
where
    T: Ord + Clone,
    F: Fn(&Datum) -> Result<Option<T>, FuncError>,
{
    let lower = parse(args.first().unwrap_or(&Datum::Null))?;
    let upper = parse(args.get(1).unwrap_or(&Datum::Null))?;
    let (lower_inclusive, upper_inclusive) = bound_flags(args)?;
    Ok(Range::new(bound(lower, lower_inclusive), bound(upper, upper_inclusive)).canonical())
}

/// Builds one endpoint.
fn bound<T>(value: Option<T>, inclusive: bool) -> Bound<T> {
    match value {
        None => Bound::Unbounded,
        Some(value) if inclusive => Bound::Included(value),
        Some(value) => Bound::Excluded(value),
    }
}

/// Canonicalizes a discrete integer range: `(1,5]` becomes `[2,6)`.
fn canonicalize_int4(range: Int4Range) -> Result<Int4Range, FuncError> {
    let mut range = range.canonical();
    if range.is_empty() {
        return Ok(range);
    }
    let lower = std::mem::replace(&mut range.lower, Bound::Unbounded);
    range.lower = match lower {
        Bound::Excluded(value) => Bound::Included(value.checked_add(1).ok_or(FuncError::Overflow)?),
        other => other,
    };
    let upper = std::mem::replace(&mut range.upper, Bound::Unbounded);
    range.upper = match upper {
        Bound::Included(value) => Bound::Excluded(value.checked_add(1).ok_or(FuncError::Overflow)?),
        other => other,
    };
    Ok(range.canonical())
}

/// Canonicalizes a discrete `int8` range.
fn canonicalize_int8(range: Int8Range) -> Result<Int8Range, FuncError> {
    let mut range = range.canonical();
    if range.is_empty() {
        return Ok(range);
    }
    let lower = std::mem::replace(&mut range.lower, Bound::Unbounded);
    range.lower = match lower {
        Bound::Excluded(value) => Bound::Included(value.checked_add(1).ok_or(FuncError::Overflow)?),
        other => other,
    };
    let upper = std::mem::replace(&mut range.upper, Bound::Unbounded);
    range.upper = match upper {
        Bound::Included(value) => Bound::Excluded(value.checked_add(1).ok_or(FuncError::Overflow)?),
        other => other,
    };
    Ok(range.canonical())
}

/// Canonicalizes a discrete date range.
fn canonicalize_date(range: DateRange) -> Result<DateRange, FuncError> {
    let mut range = range.canonical();
    if range.is_empty() {
        return Ok(range);
    }
    let lower = std::mem::replace(&mut range.lower, Bound::Unbounded);
    range.lower = match lower {
        Bound::Excluded(value) => Bound::Included(
            value
                .add_days(1)
                .map_err(|_| FuncError::InvalidArgument("date out of range".into()))?,
        ),
        other => other,
    };
    let upper = std::mem::replace(&mut range.upper, Bound::Unbounded);
    range.upper = match upper {
        Bound::Included(value) => Bound::Excluded(
            value
                .add_days(1)
                .map_err(|_| FuncError::InvalidArgument("date out of range".into()))?,
        ),
        other => other,
    };
    Ok(range.canonical())
}

/// Extracts an optional `int4` endpoint.
fn int4_value(value: &Datum) -> Result<Option<i32>, FuncError> {
    match value {
        Datum::Null => Ok(None),
        Datum::Int4(value) => Ok(Some(*value)),
        other => Err(wrong_type("integer", Some(other))),
    }
}

/// Extracts an optional `int8` endpoint.
fn int8_value(value: &Datum) -> Result<Option<i64>, FuncError> {
    match value {
        Datum::Null => Ok(None),
        Datum::Int8(value) => Ok(Some(*value)),
        other => Err(wrong_type("bigint", Some(other))),
    }
}

/// Extracts an optional `numeric` endpoint.
fn numeric_value(value: &Datum) -> Result<Option<Numeric>, FuncError> {
    match value {
        Datum::Null => Ok(None),
        Datum::Numeric(value) => Ok(Some(value.clone())),
        other => Err(wrong_type("numeric", Some(other))),
    }
}

/// Extracts an optional `date` endpoint.
fn date_value(value: &Datum) -> Result<Option<Date>, FuncError> {
    match value {
        Datum::Null => Ok(None),
        Datum::Date(value) => Ok(Some(*value)),
        other => Err(wrong_type("date", Some(other))),
    }
}

/// Extracts an optional `timestamp` endpoint.
fn timestamp_value(value: &Datum) -> Result<Option<Timestamp>, FuncError> {
    match value {
        Datum::Null => Ok(None),
        Datum::Timestamp(value) => Ok(Some(*value)),
        other => Err(wrong_type("timestamp", Some(other))),
    }
}

/// `int4range(lower, upper [, bounds])`.
fn int4range(args: &[Datum]) -> Result<Datum, FuncError> {
    let range = canonicalize_int4(build_range(args, int4_value)?)?;
    Ok(Datum::Range(Box::new(RangeDatum::Int4(range))))
}

/// `int8range(lower, upper [, bounds])`.
fn int8range(args: &[Datum]) -> Result<Datum, FuncError> {
    let range = canonicalize_int8(build_range(args, int8_value)?)?;
    Ok(Datum::Range(Box::new(RangeDatum::Int8(range))))
}

/// `numrange(lower, upper [, bounds])`.
fn numrange(args: &[Datum]) -> Result<Datum, FuncError> {
    let range = build_range(args, numeric_value)?;
    Ok(Datum::Range(Box::new(RangeDatum::Numeric(range))))
}

/// `daterange(lower, upper [, bounds])`.
fn daterange(args: &[Datum]) -> Result<Datum, FuncError> {
    let range = canonicalize_date(build_range(args, date_value)?)?;
    Ok(Datum::Range(Box::new(RangeDatum::Date(range))))
}

/// `tsrange(lower, upper [, bounds])`.
fn tsrange(args: &[Datum]) -> Result<Datum, FuncError> {
    let range = build_range(args, timestamp_value)?;
    Ok(Datum::Range(Box::new(RangeDatum::Timestamp(range))))
}

/// Extracts a range argument.
fn range_arg(args: &[Datum], index: usize) -> Result<&RangeDatum, FuncError> {
    match args.get(index) {
        Some(Datum::Range(value)) => Ok(value),
        other => Err(wrong_type("range", other)),
    }
}

/// Extracts a multirange argument.
fn multirange_arg(args: &[Datum], index: usize) -> Result<&MultirangeDatum, FuncError> {
    match args.get(index) {
        Some(Datum::Multirange(value)) => Ok(value),
        other => Err(wrong_type("multirange", other)),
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

/// Builds an error for mismatched range families.
fn range_mismatch(left: &RangeDatum, right: &RangeDatum) -> FuncError {
    FuncError::InvalidArgument(format!(
        "range types {} and {} do not match",
        left.type_name(),
        right.type_name()
    ))
}

/// Builds an error for mismatched multirange families.
fn multirange_mismatch(left: &MultirangeDatum, right: &MultirangeDatum) -> FuncError {
    FuncError::InvalidArgument(format!(
        "multirange types {} and {} do not match",
        left.type_name(),
        right.type_name()
    ))
}

/// Applies a boolean range method to two matching range values.
macro_rules! range_compare {
    ($left:expr, $right:expr, $method:ident) => {
        match ($left, $right) {
            (RangeDatum::Int4(a), RangeDatum::Int4(b)) => a.$method(b),
            (RangeDatum::Int8(a), RangeDatum::Int8(b)) => a.$method(b),
            (RangeDatum::Numeric(a), RangeDatum::Numeric(b)) => a.$method(b),
            (RangeDatum::Date(a), RangeDatum::Date(b)) => a.$method(b),
            (RangeDatum::Timestamp(a), RangeDatum::Timestamp(b)) => a.$method(b),
            (a, b) => return Err(range_mismatch(a, b)),
        }
    };
}

/// Applies a boolean multirange helper to two matching multirange values.
macro_rules! multirange_compare {
    ($left:expr, $right:expr, $function:ident) => {
        match ($left, $right) {
            (MultirangeDatum::Int4(a), MultirangeDatum::Int4(b)) => $function(a, b),
            (MultirangeDatum::Int8(a), MultirangeDatum::Int8(b)) => $function(a, b),
            (MultirangeDatum::Numeric(a), MultirangeDatum::Numeric(b)) => $function(a, b),
            (MultirangeDatum::Date(a), MultirangeDatum::Date(b)) => $function(a, b),
            (MultirangeDatum::Timestamp(a), MultirangeDatum::Timestamp(b)) => $function(a, b),
            (a, b) => return Err(multirange_mismatch(a, b)),
        }
    };
}

/// `range && range`: overlap.
fn range_overlaps(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = range_arg(args, 0)?;
    let right = range_arg(args, 1)?;
    Ok(Datum::Bool(range_compare!(left, right, overlaps)))
}

/// `range @> range`: contains.
fn range_contains(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = range_arg(args, 0)?;
    let right = range_arg(args, 1)?;
    Ok(Datum::Bool(range_compare!(left, right, contains_range)))
}

/// `range <@ range`: contained by.
fn range_contained(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = range_arg(args, 0)?;
    let right = range_arg(args, 1)?;
    Ok(Datum::Bool(range_compare!(right, left, contains_range)))
}

/// `range << range`: strictly left of.
fn range_left(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = range_arg(args, 0)?;
    let right = range_arg(args, 1)?;
    Ok(Datum::Bool(range_compare!(left, right, strictly_left_of)))
}

/// `range >> range`: strictly right of.
fn range_right(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = range_arg(args, 0)?;
    let right = range_arg(args, 1)?;
    Ok(Datum::Bool(range_compare!(left, right, strictly_right_of)))
}

/// `range -|- range`: adjacent.
fn range_adjacent(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = range_arg(args, 0)?;
    let right = range_arg(args, 1)?;
    Ok(Datum::Bool(range_compare!(left, right, adjacent_to)))
}

/// The set operation applied by `+`, `*` and `-` on ranges.
#[derive(Clone, Copy)]
enum RangeSetOp {
    /// Union.
    Union,
    /// Intersection.
    Intersection,
    /// Difference.
    Difference,
}

/// Applies a set operation to two ranges.
fn range_set<T: Ord + Clone>(
    left: &Range<T>,
    right: &Range<T>,
    operation: RangeSetOp,
) -> Result<Range<T>, FuncError> {
    match operation {
        RangeSetOp::Union => left.union(right).ok_or_else(|| {
            FuncError::InvalidArgument("result of range union would not be contiguous".into())
        }),
        RangeSetOp::Intersection => Ok(left
            .intersection(right)
            .unwrap_or_else(|| empty_like(left, right))),
        RangeSetOp::Difference => match left.difference(right) {
            (None, None) => Ok(empty_like(left, right)),
            (Some(before), None) => Ok(before),
            (None, Some(after)) => Ok(after),
            (Some(_), Some(_)) => Err(FuncError::InvalidArgument(
                "result of range difference would not be contiguous".into(),
            )),
        },
    }
}

/// Returns an empty range of the same family as the inputs.
fn empty_like<T: Ord + Clone>(left: &Range<T>, right: &Range<T>) -> Range<T> {
    let value = first_bound(left).or_else(|| first_bound(right));
    match value {
        Some(value) => Range::new(
            Bound::Included(value.clone()),
            Bound::Excluded(value.clone()),
        ),
        None => Range::unbounded(),
    }
}

/// Returns any endpoint value of a range.
fn first_bound<T: Clone>(range: &Range<T>) -> Option<&T> {
    range
        .lower_bound()
        .as_value()
        .or_else(|| range.upper_bound().as_value())
}

/// Applies a range set operation, wrapping the result in its family.
macro_rules! range_set_apply {
    ($left:expr, $right:expr, $operation:expr) => {
        match ($left, $right) {
            (RangeDatum::Int4(a), RangeDatum::Int4(b)) => {
                RangeDatum::Int4(range_set(a, b, $operation)?)
            }
            (RangeDatum::Int8(a), RangeDatum::Int8(b)) => {
                RangeDatum::Int8(range_set(a, b, $operation)?)
            }
            (RangeDatum::Numeric(a), RangeDatum::Numeric(b)) => {
                RangeDatum::Numeric(range_set(a, b, $operation)?)
            }
            (RangeDatum::Date(a), RangeDatum::Date(b)) => {
                RangeDatum::Date(range_set(a, b, $operation)?)
            }
            (RangeDatum::Timestamp(a), RangeDatum::Timestamp(b)) => {
                RangeDatum::Timestamp(range_set(a, b, $operation)?)
            }
            (a, b) => return Err(range_mismatch(a, b)),
        }
    };
}

/// `range + range`: union.
fn range_union(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = range_arg(args, 0)?;
    let right = range_arg(args, 1)?;
    Ok(Datum::Range(Box::new(range_set_apply!(
        left,
        right,
        RangeSetOp::Union
    ))))
}

/// `range * range`: intersection.
fn range_intersection(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = range_arg(args, 0)?;
    let right = range_arg(args, 1)?;
    Ok(Datum::Range(Box::new(range_set_apply!(
        left,
        right,
        RangeSetOp::Intersection
    ))))
}

/// `range - range`: difference.
fn range_difference(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = range_arg(args, 0)?;
    let right = range_arg(args, 1)?;
    Ok(Datum::Range(Box::new(range_set_apply!(
        left,
        right,
        RangeSetOp::Difference
    ))))
}

/// Returns whether every range of `right` is contained in `left`.
fn multirange_contains<T: Ord + Clone>(left: &Multirange<T>, right: &Multirange<T>) -> bool {
    right
        .ranges()
        .iter()
        .all(|range| left.contains_range(range))
}

/// Returns whether every range of `left` is strictly left of `right`.
fn multirange_left<T: Ord + Clone>(left: &Multirange<T>, right: &Multirange<T>) -> bool {
    match (left.ranges().last(), right.ranges().first()) {
        (Some(left), Some(right)) => left.strictly_left_of(right),
        (None, _) => true,
        (_, None) => false,
    }
}

/// Returns whether two multiranges touch without overlapping.
fn multirange_adjacent<T: Ord + Clone>(left: &Multirange<T>, right: &Multirange<T>) -> bool {
    match (left.ranges().last(), right.ranges().first()) {
        (Some(left), Some(right)) if left.adjacent_to(right) => true,
        _ => match (right.ranges().last(), left.ranges().first()) {
            (Some(right), Some(left)) => right.adjacent_to(left),
            _ => false,
        },
    }
}

/// Wraps a boolean multirange helper as a function.
macro_rules! multirange_bool_fn {
    ($name:ident, $function:ident) => {
        fn $name(args: &[Datum]) -> Result<Datum, FuncError> {
            let left = multirange_arg(args, 0)?;
            let right = multirange_arg(args, 1)?;
            Ok(Datum::Bool(multirange_compare!(left, right, $function)))
        }
    };
}

/// Overlap helper used by the multirange dispatch macro.
fn mr_overlaps<T: Ord + Clone>(left: &Multirange<T>, right: &Multirange<T>) -> bool {
    left.overlaps(right)
}

multirange_bool_fn!(multi_overlaps, mr_overlaps);
multirange_bool_fn!(multi_contains, multirange_contains);
multirange_bool_fn!(multi_left, multirange_left);
multirange_bool_fn!(multi_adjacent, multirange_adjacent);

/// `multirange <@ multirange`: contained by.
fn multi_contained(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = multirange_arg(args, 0)?;
    let right = multirange_arg(args, 1)?;
    Ok(Datum::Bool(multirange_compare!(
        right,
        left,
        multirange_contains
    )))
}

/// `multirange >> multirange`: strictly right of.
fn multi_right(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = multirange_arg(args, 0)?;
    let right = multirange_arg(args, 1)?;
    Ok(Datum::Bool(multirange_compare!(
        right,
        left,
        multirange_left
    )))
}

/// Applies a multirange set operation, wrapping the result in its family.
macro_rules! multirange_set_apply {
    ($left:expr, $right:expr, $method:ident) => {
        match ($left, $right) {
            (MultirangeDatum::Int4(a), MultirangeDatum::Int4(b)) => {
                MultirangeDatum::Int4(a.$method(b))
            }
            (MultirangeDatum::Int8(a), MultirangeDatum::Int8(b)) => {
                MultirangeDatum::Int8(a.$method(b))
            }
            (MultirangeDatum::Numeric(a), MultirangeDatum::Numeric(b)) => {
                MultirangeDatum::Numeric(a.$method(b))
            }
            (MultirangeDatum::Date(a), MultirangeDatum::Date(b)) => {
                MultirangeDatum::Date(a.$method(b))
            }
            (MultirangeDatum::Timestamp(a), MultirangeDatum::Timestamp(b)) => {
                MultirangeDatum::Timestamp(a.$method(b))
            }
            (a, b) => return Err(multirange_mismatch(a, b)),
        }
    };
}

/// `multirange + multirange`: union.
fn multi_union(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = multirange_arg(args, 0)?;
    let right = multirange_arg(args, 1)?;
    Ok(Datum::Multirange(Box::new(multirange_set_apply!(
        left, right, union
    ))))
}

/// `multirange * multirange`: intersection.
fn multi_intersection(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = multirange_arg(args, 0)?;
    let right = multirange_arg(args, 1)?;
    Ok(Datum::Multirange(Box::new(multirange_set_apply!(
        left,
        right,
        intersection
    ))))
}

/// `multirange - multirange`: difference.
fn multi_difference(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = multirange_arg(args, 0)?;
    let right = multirange_arg(args, 1)?;
    Ok(Datum::Multirange(Box::new(multirange_set_apply!(
        left, right, difference
    ))))
}

/// Returns a range's lower endpoint when it is non-empty.
fn lower_endpoint<T: Ord>(range: &Range<T>) -> Option<&T> {
    if range.is_empty() {
        None
    } else {
        range.lower_bound().as_value()
    }
}

/// Returns a range's upper endpoint when it is non-empty.
fn upper_endpoint<T: Ord>(range: &Range<T>) -> Option<&T> {
    if range.is_empty() {
        None
    } else {
        range.upper_bound().as_value()
    }
}

/// Whether a non-empty range includes its lower bound.
fn lower_included<T: Ord>(range: &Range<T>) -> bool {
    !range.is_empty() && matches!(range.lower, Bound::Included(_))
}

/// Whether a non-empty range includes its upper bound.
fn upper_included<T: Ord>(range: &Range<T>) -> bool {
    !range.is_empty() && matches!(range.upper, Bound::Included(_))
}

/// `lower(range)`: the lower endpoint, or `NULL` when unbounded or empty.
fn range_lower(args: &[Datum]) -> Result<Datum, FuncError> {
    if let Some(Datum::Multirange(multirange)) = args.first() {
        return Ok(match &**multirange {
            MultirangeDatum::Int4(r) => r
                .ranges()
                .first()
                .and_then(lower_endpoint)
                .map_or(Datum::Null, |value| Datum::Int4(*value)),
            MultirangeDatum::Int8(r) => r
                .ranges()
                .first()
                .and_then(lower_endpoint)
                .map_or(Datum::Null, |value| Datum::Int8(*value)),
            MultirangeDatum::Numeric(r) => r
                .ranges()
                .first()
                .and_then(lower_endpoint)
                .map_or(Datum::Null, |value| Datum::Numeric(value.clone())),
            MultirangeDatum::Date(r) => r
                .ranges()
                .first()
                .and_then(lower_endpoint)
                .map_or(Datum::Null, |value| Datum::Date(*value)),
            MultirangeDatum::Timestamp(r) => r
                .ranges()
                .first()
                .and_then(lower_endpoint)
                .map_or(Datum::Null, |value| Datum::Timestamp(*value)),
        });
    }
    Ok(match range_arg(args, 0)? {
        RangeDatum::Int4(range) => {
            lower_endpoint(range).map_or(Datum::Null, |value| Datum::Int4(*value))
        }
        RangeDatum::Int8(range) => {
            lower_endpoint(range).map_or(Datum::Null, |value| Datum::Int8(*value))
        }
        RangeDatum::Numeric(range) => {
            lower_endpoint(range).map_or(Datum::Null, |value| Datum::Numeric(value.clone()))
        }
        RangeDatum::Date(range) => {
            lower_endpoint(range).map_or(Datum::Null, |value| Datum::Date(*value))
        }
        RangeDatum::Timestamp(range) => {
            lower_endpoint(range).map_or(Datum::Null, |value| Datum::Timestamp(*value))
        }
    })
}

/// `upper(range)`: the upper endpoint, or `NULL` when unbounded or empty.
fn range_upper(args: &[Datum]) -> Result<Datum, FuncError> {
    if let Some(Datum::Multirange(multirange)) = args.first() {
        return Ok(match &**multirange {
            MultirangeDatum::Int4(r) => r
                .ranges()
                .last()
                .and_then(upper_endpoint)
                .map_or(Datum::Null, |value| Datum::Int4(*value)),
            MultirangeDatum::Int8(r) => r
                .ranges()
                .last()
                .and_then(upper_endpoint)
                .map_or(Datum::Null, |value| Datum::Int8(*value)),
            MultirangeDatum::Numeric(r) => r
                .ranges()
                .last()
                .and_then(upper_endpoint)
                .map_or(Datum::Null, |value| Datum::Numeric(value.clone())),
            MultirangeDatum::Date(r) => r
                .ranges()
                .last()
                .and_then(upper_endpoint)
                .map_or(Datum::Null, |value| Datum::Date(*value)),
            MultirangeDatum::Timestamp(r) => r
                .ranges()
                .last()
                .and_then(upper_endpoint)
                .map_or(Datum::Null, |value| Datum::Timestamp(*value)),
        });
    }
    Ok(match range_arg(args, 0)? {
        RangeDatum::Int4(range) => {
            upper_endpoint(range).map_or(Datum::Null, |value| Datum::Int4(*value))
        }
        RangeDatum::Int8(range) => {
            upper_endpoint(range).map_or(Datum::Null, |value| Datum::Int8(*value))
        }
        RangeDatum::Numeric(range) => {
            upper_endpoint(range).map_or(Datum::Null, |value| Datum::Numeric(value.clone()))
        }
        RangeDatum::Date(range) => {
            upper_endpoint(range).map_or(Datum::Null, |value| Datum::Date(*value))
        }
        RangeDatum::Timestamp(range) => {
            upper_endpoint(range).map_or(Datum::Null, |value| Datum::Timestamp(*value))
        }
    })
}

/// `lower_inc(range)`: whether the lower bound is included.
fn lower_inc(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(match args.first() {
        Some(Datum::Range(range)) => match &**range {
            RangeDatum::Int4(r) => lower_included(r),
            RangeDatum::Int8(r) => lower_included(r),
            RangeDatum::Numeric(r) => lower_included(r),
            RangeDatum::Date(r) => lower_included(r),
            RangeDatum::Timestamp(r) => lower_included(r),
        },
        Some(Datum::Multirange(range)) => match &**range {
            MultirangeDatum::Int4(r) => first_lower_included(r),
            MultirangeDatum::Int8(r) => first_lower_included(r),
            MultirangeDatum::Numeric(r) => first_lower_included(r),
            MultirangeDatum::Date(r) => first_lower_included(r),
            MultirangeDatum::Timestamp(r) => first_lower_included(r),
        },
        other => return Err(wrong_type("range", other)),
    }))
}

/// Whether a multirange's first range includes its lower bound.
fn first_lower_included<T>(range: &Multirange<T>) -> bool
where
    T: Ord + Clone,
{
    range
        .ranges()
        .first()
        .is_some_and(|first| matches!(first.lower, Bound::Included(_)))
}

/// `upper_inc(range)`: whether the upper bound is included.
fn upper_inc(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(match args.first() {
        Some(Datum::Range(range)) => match &**range {
            RangeDatum::Int4(r) => upper_included(r),
            RangeDatum::Int8(r) => upper_included(r),
            RangeDatum::Numeric(r) => upper_included(r),
            RangeDatum::Date(r) => upper_included(r),
            RangeDatum::Timestamp(r) => upper_included(r),
        },
        Some(Datum::Multirange(range)) => match &**range {
            MultirangeDatum::Int4(r) => last_upper_included(r),
            MultirangeDatum::Int8(r) => last_upper_included(r),
            MultirangeDatum::Numeric(r) => last_upper_included(r),
            MultirangeDatum::Date(r) => last_upper_included(r),
            MultirangeDatum::Timestamp(r) => last_upper_included(r),
        },
        other => return Err(wrong_type("range", other)),
    }))
}

/// Whether a multirange's last range includes its upper bound.
fn last_upper_included<T>(range: &Multirange<T>) -> bool
where
    T: Ord + Clone,
{
    range
        .ranges()
        .last()
        .is_some_and(|last| matches!(last.upper, Bound::Included(_)))
}

/// `isempty(range)`.
fn isempty(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(match args.first() {
        Some(Datum::Range(range)) => match &**range {
            RangeDatum::Int4(r) => r.is_empty(),
            RangeDatum::Int8(r) => r.is_empty(),
            RangeDatum::Numeric(r) => r.is_empty(),
            RangeDatum::Date(r) => r.is_empty(),
            RangeDatum::Timestamp(r) => r.is_empty(),
        },
        Some(Datum::Multirange(range)) => match &**range {
            MultirangeDatum::Int4(r) => r.is_empty(),
            MultirangeDatum::Int8(r) => r.is_empty(),
            MultirangeDatum::Numeric(r) => r.is_empty(),
            MultirangeDatum::Date(r) => r.is_empty(),
            MultirangeDatum::Timestamp(r) => r.is_empty(),
        },
        other => return Err(wrong_type("range", other)),
    }))
}

/// Whether a range's lower bound is unbounded.
fn lower_unbounded<T: Ord>(range: &Range<T>) -> bool {
    !range.is_empty() && matches!(range.lower, Bound::Unbounded)
}

/// Whether a range's upper bound is unbounded.
fn upper_unbounded<T: Ord>(range: &Range<T>) -> bool {
    !range.is_empty() && matches!(range.upper, Bound::Unbounded)
}

/// Whether a multirange's first range has an unbounded lower bound.
fn first_lower_unbounded<T>(range: &Multirange<T>) -> bool
where
    T: Ord + Clone,
{
    range.ranges().first().is_some_and(lower_unbounded)
}

/// Whether a multirange's last range has an unbounded upper bound.
fn last_upper_unbounded<T>(range: &Multirange<T>) -> bool
where
    T: Ord + Clone,
{
    range.ranges().last().is_some_and(upper_unbounded)
}

/// `lower_inf(range)`: whether the lower bound is unbounded.
fn lower_inf(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(match args.first() {
        Some(Datum::Range(range)) => match &**range {
            RangeDatum::Int4(r) => lower_unbounded(r),
            RangeDatum::Int8(r) => lower_unbounded(r),
            RangeDatum::Numeric(r) => lower_unbounded(r),
            RangeDatum::Date(r) => lower_unbounded(r),
            RangeDatum::Timestamp(r) => lower_unbounded(r),
        },
        Some(Datum::Multirange(range)) => match &**range {
            MultirangeDatum::Int4(r) => first_lower_unbounded(r),
            MultirangeDatum::Int8(r) => first_lower_unbounded(r),
            MultirangeDatum::Numeric(r) => first_lower_unbounded(r),
            MultirangeDatum::Date(r) => first_lower_unbounded(r),
            MultirangeDatum::Timestamp(r) => first_lower_unbounded(r),
        },
        other => return Err(wrong_type("range", other)),
    }))
}

/// `upper_inf(range)`: whether the upper bound is unbounded.
fn upper_inf(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(match args.first() {
        Some(Datum::Range(range)) => match &**range {
            RangeDatum::Int4(r) => upper_unbounded(r),
            RangeDatum::Int8(r) => upper_unbounded(r),
            RangeDatum::Numeric(r) => upper_unbounded(r),
            RangeDatum::Date(r) => upper_unbounded(r),
            RangeDatum::Timestamp(r) => upper_unbounded(r),
        },
        Some(Datum::Multirange(range)) => match &**range {
            MultirangeDatum::Int4(r) => last_upper_unbounded(r),
            MultirangeDatum::Int8(r) => last_upper_unbounded(r),
            MultirangeDatum::Numeric(r) => last_upper_unbounded(r),
            MultirangeDatum::Date(r) => last_upper_unbounded(r),
            MultirangeDatum::Timestamp(r) => last_upper_unbounded(r),
        },
        other => return Err(wrong_type("range", other)),
    }))
}

/// The span of a multirange.
fn span<T: Ord + Clone>(range: &Multirange<T>, empty: T) -> Range<T> {
    match (range.ranges().first(), range.ranges().last()) {
        (Some(first), Some(last)) => Range::new(first.lower.clone(), last.upper.clone()),
        _ => Range::new(Bound::Included(empty.clone()), Bound::Excluded(empty)),
    }
}

/// `range_merge(range_or_multirange)`: the smallest range covering the input.
fn range_merge(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.first() {
        Some(Datum::Range(range)) => Ok(Datum::Range(range.clone())),
        Some(Datum::Multirange(range)) => Ok(Datum::Range(Box::new(match &**range {
            MultirangeDatum::Int4(r) => RangeDatum::Int4(span(r, 0)),
            MultirangeDatum::Int8(r) => RangeDatum::Int8(span(r, 0)),
            MultirangeDatum::Numeric(r) => RangeDatum::Numeric(span(r, Numeric::zero())),
            MultirangeDatum::Date(r) => RangeDatum::Date(span(r, Date::POSTGRES_EPOCH)),
            MultirangeDatum::Timestamp(r) => {
                RangeDatum::Timestamp(span(r, Timestamp::POSTGRES_EPOCH))
            }
        }))),
        other => Err(wrong_type("range or multirange", other)),
    }
}

/// Extracts a typed element from a datum for range containment.
fn range_contains_element(args: &[Datum]) -> Result<Datum, FuncError> {
    let range = range_arg(args, 0)?;
    let element = args.get(1).unwrap_or(&Datum::Null);
    let contains = match (range, element) {
        (RangeDatum::Int4(r), Datum::Int4(v)) => r.contains(v),
        (RangeDatum::Int8(r), Datum::Int8(v)) => r.contains(v),
        (RangeDatum::Numeric(r), Datum::Numeric(v)) => r.contains(v),
        (RangeDatum::Date(r), Datum::Date(v)) => r.contains(v),
        (RangeDatum::Timestamp(r), Datum::Timestamp(v)) => r.contains(v),
        _ => return Err(range_element_mismatch(range, element)),
    };
    Ok(Datum::Bool(contains))
}

/// Builds the error for a mismatched range element.
fn range_element_mismatch(range: &RangeDatum, element: &Datum) -> FuncError {
    FuncError::InvalidArgument(format!(
        "cannot compare type {} with type {}",
        range.type_name(),
        element.type_name()
    ))
}

/// `element <@ range`.
fn element_contained_range(args: &[Datum]) -> Result<Datum, FuncError> {
    range_contains_element(&[
        args.get(1).cloned().unwrap_or(Datum::Null),
        args.first().cloned().unwrap_or(Datum::Null),
    ])
}

/// Checks whether a multirange contains a value datum.
fn multi_contains_element(args: &[Datum]) -> Result<Datum, FuncError> {
    let multirange = multirange_arg(args, 0)?;
    let value = args.get(1).unwrap_or(&Datum::Null);
    let contains = match (multirange, value) {
        (MultirangeDatum::Int4(r), Datum::Int4(v)) => r.contains(v),
        (MultirangeDatum::Int8(r), Datum::Int8(v)) => r.contains(v),
        (MultirangeDatum::Numeric(r), Datum::Numeric(v)) => r.contains(v),
        (MultirangeDatum::Date(r), Datum::Date(v)) => r.contains(v),
        (MultirangeDatum::Timestamp(r), Datum::Timestamp(v)) => r.contains(v),
        _ => {
            return Err(FuncError::InvalidArgument(format!(
                "cannot compare type {} with type {}",
                multirange.type_name(),
                value.type_name()
            )));
        }
    };
    Ok(Datum::Bool(contains))
}

/// `element <@ multirange`.
fn element_contained_multi(args: &[Datum]) -> Result<Datum, FuncError> {
    multi_contains_element(&[
        args.get(1).cloned().unwrap_or(Datum::Null),
        args.first().cloned().unwrap_or(Datum::Null),
    ])
}

/// Checks whether a multirange contains a whole range datum.
fn multi_contains_range(args: &[Datum]) -> Result<Datum, FuncError> {
    let multirange = multirange_arg(args, 0)?;
    let range = range_arg(args, 1)?;
    let contains = match (multirange, range) {
        (MultirangeDatum::Int4(m), RangeDatum::Int4(r)) => m.contains_range(r),
        (MultirangeDatum::Int8(m), RangeDatum::Int8(r)) => m.contains_range(r),
        (MultirangeDatum::Numeric(m), RangeDatum::Numeric(r)) => m.contains_range(r),
        (MultirangeDatum::Date(m), RangeDatum::Date(r)) => m.contains_range(r),
        (MultirangeDatum::Timestamp(m), RangeDatum::Timestamp(r)) => m.contains_range(r),
        _ => {
            return Err(FuncError::InvalidArgument(
                "cannot compare range types".into(),
            ));
        }
    };
    Ok(Datum::Bool(contains))
}

/// `range <@ multirange`.
fn range_contained_multi(args: &[Datum]) -> Result<Datum, FuncError> {
    multi_contains_range(&[
        args.get(1).cloned().unwrap_or(Datum::Null),
        args.first().cloned().unwrap_or(Datum::Null),
    ])
}

/// Builds an `int4multirange` from ranges.
fn int4multirange_ctor(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut result = Int4Multirange::new();
    for arg in flatten_range_args(args) {
        match arg {
            Datum::Range(r) => match &**r {
                RangeDatum::Int4(value) => result.add(value.clone()),
                _ => return Err(FuncError::InvalidArgument("expected int4range".into())),
            },
            Datum::Multirange(m) => match &**m {
                MultirangeDatum::Int4(value) => {
                    for range in value.ranges() {
                        result.add(range.clone());
                    }
                }
                _ => return Err(FuncError::InvalidArgument("expected int4multirange".into())),
            },
            _ => return Err(FuncError::InvalidArgument("expected int4range".into())),
        }
    }
    Ok(Datum::Multirange(Box::new(MultirangeDatum::Int4(result))))
}

/// Builds an `int8multirange` from ranges.
fn int8multirange_ctor(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut result = Int8Multirange::new();
    for arg in flatten_range_args(args) {
        match arg {
            Datum::Range(r) => match &**r {
                RangeDatum::Int8(value) => result.add(value.clone()),
                _ => return Err(FuncError::InvalidArgument("expected int8range".into())),
            },
            Datum::Multirange(m) => match &**m {
                MultirangeDatum::Int8(value) => {
                    for range in value.ranges() {
                        result.add(range.clone());
                    }
                }
                _ => return Err(FuncError::InvalidArgument("expected int8multirange".into())),
            },
            _ => return Err(FuncError::InvalidArgument("expected int8range".into())),
        }
    }
    Ok(Datum::Multirange(Box::new(MultirangeDatum::Int8(result))))
}

/// Builds a `nummultirange` from ranges.
fn nummultirange_ctor(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut result = NumericMultirange::new();
    for arg in flatten_range_args(args) {
        match arg {
            Datum::Range(r) => match &**r {
                RangeDatum::Numeric(value) => result.add(value.clone()),
                _ => return Err(FuncError::InvalidArgument("expected numrange".into())),
            },
            Datum::Multirange(m) => match &**m {
                MultirangeDatum::Numeric(value) => {
                    for range in value.ranges() {
                        result.add(range.clone());
                    }
                }
                _ => return Err(FuncError::InvalidArgument("expected nummultirange".into())),
            },
            _ => return Err(FuncError::InvalidArgument("expected numrange".into())),
        }
    }
    Ok(Datum::Multirange(Box::new(MultirangeDatum::Numeric(
        result,
    ))))
}

/// Builds a `datemultirange` from ranges.
fn datemultirange_ctor(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut result = DateMultirange::new();
    for arg in flatten_range_args(args) {
        match arg {
            Datum::Range(r) => match &**r {
                RangeDatum::Date(value) => result.add(value.clone()),
                _ => return Err(FuncError::InvalidArgument("expected daterange".into())),
            },
            Datum::Multirange(m) => match &**m {
                MultirangeDatum::Date(value) => {
                    for range in value.ranges() {
                        result.add(range.clone());
                    }
                }
                _ => return Err(FuncError::InvalidArgument("expected datemultirange".into())),
            },
            _ => return Err(FuncError::InvalidArgument("expected daterange".into())),
        }
    }
    Ok(Datum::Multirange(Box::new(MultirangeDatum::Date(result))))
}

/// Builds a `tsmultirange` from ranges.
fn tsmultirange_ctor(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut result = TimestampMultirange::new();
    for arg in flatten_range_args(args) {
        match arg {
            Datum::Range(r) => match &**r {
                RangeDatum::Timestamp(value) => result.add(value.clone()),
                _ => return Err(FuncError::InvalidArgument("expected tsrange".into())),
            },
            Datum::Multirange(m) => match &**m {
                MultirangeDatum::Timestamp(value) => {
                    for range in value.ranges() {
                        result.add(range.clone());
                    }
                }
                _ => return Err(FuncError::InvalidArgument("expected tsmultirange".into())),
            },
            _ => return Err(FuncError::InvalidArgument("expected tsrange".into())),
        }
    }
    Ok(Datum::Multirange(Box::new(MultirangeDatum::Timestamp(
        result,
    ))))
}

/// Flattens array arguments into individual range datums.
fn flatten_range_args(args: &[Datum]) -> Vec<&Datum> {
    let mut out = Vec::new();
    for arg in args {
        match arg {
            Datum::Array(items) => out.extend(items.iter()),
            other => out.push(other),
        }
    }
    out
}

/// Adds a range or multirange to an accumulator.
pub(crate) fn extend_accumulator(
    accumulator: &mut Option<crate::aggregate::RangeAccumulator>,
    value: &Datum,
) -> Result<(), FuncError> {
    use crate::aggregate::RangeAccumulator;
    match value {
        Datum::Range(range) => match (&**range, accumulator) {
            (RangeDatum::Int4(item), Some(RangeAccumulator::Int4(ranges))) => {
                ranges.add(item.clone())
            }
            (RangeDatum::Int8(item), Some(RangeAccumulator::Int8(ranges))) => {
                ranges.add(item.clone())
            }
            (RangeDatum::Numeric(item), Some(RangeAccumulator::Numeric(ranges))) => {
                ranges.add(item.clone());
            }
            (RangeDatum::Date(item), Some(RangeAccumulator::Date(ranges))) => {
                ranges.add(item.clone())
            }
            (RangeDatum::Timestamp(item), Some(RangeAccumulator::Timestamp(ranges))) => {
                ranges.add(item.clone());
            }
            (RangeDatum::Int4(item), slot) => {
                let mut ranges = Int4Multirange::new();
                ranges.add(item.clone());
                *slot = Some(RangeAccumulator::Int4(ranges));
            }
            (RangeDatum::Int8(item), slot) => {
                let mut ranges = Int8Multirange::new();
                ranges.add(item.clone());
                *slot = Some(RangeAccumulator::Int8(ranges));
            }
            (RangeDatum::Numeric(item), slot) => {
                let mut ranges = NumericMultirange::new();
                ranges.add(item.clone());
                *slot = Some(RangeAccumulator::Numeric(ranges));
            }
            (RangeDatum::Date(item), slot) => {
                let mut ranges = DateMultirange::new();
                ranges.add(item.clone());
                *slot = Some(RangeAccumulator::Date(ranges));
            }
            (RangeDatum::Timestamp(item), slot) => {
                let mut ranges = TimestampMultirange::new();
                ranges.add(item.clone());
                *slot = Some(RangeAccumulator::Timestamp(ranges));
            }
        },
        Datum::Multirange(multirange) => match (&**multirange, accumulator) {
            (MultirangeDatum::Int4(item), Some(RangeAccumulator::Int4(ranges))) => {
                for range in item.ranges() {
                    ranges.add(range.clone());
                }
            }
            (MultirangeDatum::Int8(item), Some(RangeAccumulator::Int8(ranges))) => {
                for range in item.ranges() {
                    ranges.add(range.clone());
                }
            }
            (MultirangeDatum::Numeric(item), Some(RangeAccumulator::Numeric(ranges))) => {
                for range in item.ranges() {
                    ranges.add(range.clone());
                }
            }
            (MultirangeDatum::Date(item), Some(RangeAccumulator::Date(ranges))) => {
                for range in item.ranges() {
                    ranges.add(range.clone());
                }
            }
            (MultirangeDatum::Timestamp(item), Some(RangeAccumulator::Timestamp(ranges))) => {
                for range in item.ranges() {
                    ranges.add(range.clone());
                }
            }
            (MultirangeDatum::Int4(item), slot) => {
                *slot = Some(RangeAccumulator::Int4(item.clone()));
            }
            (MultirangeDatum::Int8(item), slot) => {
                *slot = Some(RangeAccumulator::Int8(item.clone()));
            }
            (MultirangeDatum::Numeric(item), slot) => {
                *slot = Some(RangeAccumulator::Numeric(item.clone()));
            }
            (MultirangeDatum::Date(item), slot) => {
                *slot = Some(RangeAccumulator::Date(item.clone()));
            }
            (MultirangeDatum::Timestamp(item), slot) => {
                *slot = Some(RangeAccumulator::Timestamp(item.clone()));
            }
        },
        other => return Err(wrong_type("range or multirange", Some(other))),
    }
    Ok(())
}
