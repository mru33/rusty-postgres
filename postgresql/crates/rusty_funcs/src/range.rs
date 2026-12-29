//! Range and multirange constructors, accessors and operators.
//!
//! Operators are registered once per range type with exact OIDs. The
//! implementations dispatch on the concrete [`RangeDatum`] or
//! [`MultirangeDatum`] variant, so a mismatched pair such as `int4range` and
//! `daterange` is rejected at run time.

use std::cmp::Ordering;

use rusty_types::datetime::{Date, Timestamp, TimestampTz};
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BOOL, OID_DATE, OID_DATEMULTIRANGE, OID_DATERANGE, OID_FLOAT8, OID_INT4, OID_INT4MULTIRANGE,
    OID_INT4RANGE, OID_INT8, OID_INT8MULTIRANGE, OID_INT8RANGE, OID_NUMERIC, OID_NUMMULTIRANGE,
    OID_NUMRANGE, OID_TEXT, OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_TSMULTIRANGE, OID_TSRANGE,
    OID_TSTZMULTIRANGE, OID_TSTZRANGE,
};
use rusty_types::range::{
    Bound, DateMultirange, DateRange, Int4Multirange, Int4Range, Int8Multirange, Int8Range,
    Multirange, MultirangeDatum, NumericMultirange, Range, RangeDatum, TimestampMultirange,
    TimestampTzMultirange,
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

        // Named range comparison and positioning functions.
        scalar(
            $registry,
            "range_eq",
            &[$oid, $oid],
            OID_BOOL,
            true,
            range_eq,
        )?;
        scalar(
            $registry,
            "range_ne",
            &[$oid, $oid],
            OID_BOOL,
            true,
            range_ne,
        )?;
        scalar(
            $registry,
            "range_lt",
            &[$oid, $oid],
            OID_BOOL,
            true,
            range_lt,
        )?;
        scalar(
            $registry,
            "range_le",
            &[$oid, $oid],
            OID_BOOL,
            true,
            range_le,
        )?;
        scalar(
            $registry,
            "range_gt",
            &[$oid, $oid],
            OID_BOOL,
            true,
            range_gt,
        )?;
        scalar(
            $registry,
            "range_ge",
            &[$oid, $oid],
            OID_BOOL,
            true,
            range_ge,
        )?;
        scalar(
            $registry,
            "range_cmp",
            &[$oid, $oid],
            OID_INT4,
            true,
            range_cmp,
        )?;
        scalar(
            $registry,
            "range_contains",
            &[$oid, $oid],
            OID_BOOL,
            true,
            range_contains,
        )?;
        scalar(
            $registry,
            "range_contained_by",
            &[$oid, $oid],
            OID_BOOL,
            true,
            range_contained,
        )?;
        scalar(
            $registry,
            "range_contains_elem",
            &[$oid, $elem],
            OID_BOOL,
            true,
            range_contains_element,
        )?;
        scalar(
            $registry,
            "elem_contained_by_range",
            &[$elem, $oid],
            OID_BOOL,
            true,
            element_contained_range,
        )?;
        scalar(
            $registry,
            "range_overlaps",
            &[$oid, $oid],
            OID_BOOL,
            true,
            range_overlaps,
        )?;
        scalar(
            $registry,
            "range_overleft",
            &[$oid, $oid],
            OID_BOOL,
            true,
            range_overleft,
        )?;
        scalar(
            $registry,
            "range_overright",
            &[$oid, $oid],
            OID_BOOL,
            true,
            range_overright,
        )?;
        scalar(
            $registry,
            "range_adjacent",
            &[$oid, $oid],
            OID_BOOL,
            true,
            range_adjacent,
        )?;
        scalar(
            $registry,
            "range_before",
            &[$oid, $oid],
            OID_BOOL,
            true,
            range_before,
        )?;
        scalar(
            $registry,
            "range_after",
            &[$oid, $oid],
            OID_BOOL,
            true,
            range_after,
        )?;
        scalar(
            $registry,
            "range_union",
            &[$oid, $oid],
            $oid,
            true,
            range_union,
        )?;
        scalar(
            $registry,
            "range_intersect",
            &[$oid, $oid],
            $oid,
            true,
            range_intersection,
        )?;
        scalar(
            $registry,
            "range_minus",
            &[$oid, $oid],
            $oid,
            true,
            range_difference,
        )?;

        // Named multirange comparison functions.
        scalar(
            $registry,
            "multirange_eq",
            &[$moid, $moid],
            OID_BOOL,
            true,
            multi_eq,
        )?;
        scalar(
            $registry,
            "multirange_ne",
            &[$moid, $moid],
            OID_BOOL,
            true,
            multi_ne,
        )?;
        scalar(
            $registry,
            "multirange_lt",
            &[$moid, $moid],
            OID_BOOL,
            true,
            multi_lt,
        )?;
        scalar(
            $registry,
            "multirange_le",
            &[$moid, $moid],
            OID_BOOL,
            true,
            multi_le,
        )?;
        scalar(
            $registry,
            "multirange_gt",
            &[$moid, $moid],
            OID_BOOL,
            true,
            multi_gt,
        )?;
        scalar(
            $registry,
            "multirange_ge",
            &[$moid, $moid],
            OID_BOOL,
            true,
            multi_ge,
        )?;
        scalar(
            $registry,
            "multirange_cmp",
            &[$moid, $moid],
            OID_INT4,
            true,
            multi_cmp,
        )?;
        scalar(
            $registry,
            "multirange_contains_elem",
            &[$moid, $elem],
            OID_BOOL,
            true,
            multi_contains_element,
        )?;
        scalar(
            $registry,
            "elem_contained_by_multirange",
            &[$elem, $moid],
            OID_BOOL,
            true,
            element_contained_multi,
        )?;

        // Multirange/range cross-type predicates.
        scalar(
            $registry,
            "multirange_contains_range",
            &[$moid, $oid],
            OID_BOOL,
            true,
            multi_contains_range,
        )?;
        scalar(
            $registry,
            "range_contained_by_multirange",
            &[$oid, $moid],
            OID_BOOL,
            true,
            range_contained_multi,
        )?;
        scalar(
            $registry,
            "multirange_contained_by_range",
            &[$moid, $oid],
            OID_BOOL,
            true,
            multi_contained_by_range,
        )?;
        scalar(
            $registry,
            "range_contains_multirange",
            &[$oid, $moid],
            OID_BOOL,
            true,
            range_contains_multi,
        )?;
        scalar(
            $registry,
            "multirange_overlaps_range",
            &[$moid, $oid],
            OID_BOOL,
            true,
            multi_overlaps_range,
        )?;
        scalar(
            $registry,
            "range_overlaps_multirange",
            &[$oid, $moid],
            OID_BOOL,
            true,
            range_overlaps_multi,
        )?;
        scalar(
            $registry,
            "multirange_overlaps_multirange",
            &[$moid, $moid],
            OID_BOOL,
            true,
            multi_overlaps,
        )?;
        scalar(
            $registry,
            "multirange_overleft_range",
            &[$moid, $oid],
            OID_BOOL,
            true,
            multi_overleft_range,
        )?;
        scalar(
            $registry,
            "range_overleft_multirange",
            &[$oid, $moid],
            OID_BOOL,
            true,
            range_overleft_multi,
        )?;
        scalar(
            $registry,
            "multirange_overleft_multirange",
            &[$moid, $moid],
            OID_BOOL,
            true,
            multi_overleft,
        )?;
        scalar(
            $registry,
            "multirange_overright_range",
            &[$moid, $oid],
            OID_BOOL,
            true,
            multi_overright_range,
        )?;
        scalar(
            $registry,
            "range_overright_multirange",
            &[$oid, $moid],
            OID_BOOL,
            true,
            range_overright_multi,
        )?;
        scalar(
            $registry,
            "multirange_overright_multirange",
            &[$moid, $moid],
            OID_BOOL,
            true,
            multi_overright,
        )?;
        scalar(
            $registry,
            "multirange_adjacent_range",
            &[$moid, $oid],
            OID_BOOL,
            true,
            multi_adjacent_range,
        )?;
        scalar(
            $registry,
            "range_adjacent_multirange",
            &[$oid, $moid],
            OID_BOOL,
            true,
            range_adjacent_multi,
        )?;
        scalar(
            $registry,
            "multirange_adjacent_multirange",
            &[$moid, $moid],
            OID_BOOL,
            true,
            multi_adjacent,
        )?;
        scalar(
            $registry,
            "multirange_before_range",
            &[$moid, $oid],
            OID_BOOL,
            true,
            multi_before_range,
        )?;
        scalar(
            $registry,
            "range_before_multirange",
            &[$oid, $moid],
            OID_BOOL,
            true,
            range_before_multi,
        )?;
        scalar(
            $registry,
            "multirange_before_multirange",
            &[$moid, $moid],
            OID_BOOL,
            true,
            multi_before,
        )?;
        scalar(
            $registry,
            "multirange_after_range",
            &[$moid, $oid],
            OID_BOOL,
            true,
            multi_after_range,
        )?;
        scalar(
            $registry,
            "range_after_multirange",
            &[$oid, $moid],
            OID_BOOL,
            true,
            range_after_multi,
        )?;
        scalar(
            $registry,
            "multirange_after_multirange",
            &[$moid, $moid],
            OID_BOOL,
            true,
            multi_after,
        )?;
        scalar(
            $registry,
            "multirange_contains_multirange",
            &[$moid, $moid],
            OID_BOOL,
            true,
            multi_contains,
        )?;
        scalar(
            $registry,
            "multirange_contained_by_multirange",
            &[$moid, $moid],
            OID_BOOL,
            true,
            multi_contained,
        )?;
        scalar(
            $registry,
            "multirange_union",
            &[$moid, $moid],
            $moid,
            true,
            multi_union,
        )?;
        scalar(
            $registry,
            "multirange_intersect",
            &[$moid, $moid],
            $moid,
            true,
            multi_intersection,
        )?;
        scalar(
            $registry,
            "multirange_minus",
            &[$moid, $moid],
            $moid,
            true,
            multi_difference,
        )?;

        $registry.register_builtin(
            "range_intersect_agg",
            &[$oid],
            $oid,
            FunctionKind::Aggregate,
            Volatility::Immutable,
            false,
            Implementation::Aggregate(AggregateKind::RangeIntersectAgg),
        )?;
        $registry.register_builtin(
            "range_intersect_agg",
            &[$moid],
            $moid,
            FunctionKind::Aggregate,
            Volatility::Immutable,
            false,
            Implementation::Aggregate(AggregateKind::RangeIntersectAgg),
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
    register_family!(registry, OID_TSTZRANGE, OID_TSTZMULTIRANGE, OID_TIMESTAMPTZ);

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

    scalar(registry, "tstzrange", &[OID_TIMESTAMPTZ, OID_TIMESTAMPTZ], OID_TSTZRANGE, false, tstzrange)?;
    scalar(
        registry,
        "tstzrange",
        &[OID_TIMESTAMPTZ, OID_TIMESTAMPTZ, OID_TEXT],
        OID_TSTZRANGE,
        false,
        tstzrange,
    )?;
    scalar(registry, "tstzmultirange", &[], OID_TSTZMULTIRANGE, true, tstzmultirange_ctor)?;
    scalar(
        registry,
        "tstzmultirange",
        &[crate::registry::OID_ANY],
        OID_TSTZMULTIRANGE,
        true,
        tstzmultirange_ctor,
    )?;

    scalar(registry, "int4range_canonical", &[OID_INT4RANGE], OID_INT4RANGE, true, int4range_canonical)?;
    scalar(registry, "int8range_canonical", &[OID_INT8RANGE], OID_INT8RANGE, true, int8range_canonical)?;
    scalar(registry, "daterange_canonical", &[OID_DATERANGE], OID_DATERANGE, true, daterange_canonical)?;

    scalar(registry, "int4range_subdiff", &[OID_INT4, OID_INT4], OID_FLOAT8, true, int4range_subdiff)?;
    scalar(registry, "int8range_subdiff", &[OID_INT8, OID_INT8], OID_FLOAT8, true, int8range_subdiff)?;
    scalar(registry, "numrange_subdiff", &[OID_NUMERIC, OID_NUMERIC], OID_FLOAT8, true, numrange_subdiff)?;
    scalar(registry, "daterange_subdiff", &[OID_DATE, OID_DATE], OID_FLOAT8, true, daterange_subdiff)?;
    scalar(registry, "tsrange_subdiff", &[OID_TIMESTAMP, OID_TIMESTAMP], OID_FLOAT8, true, tsrange_subdiff)?;
    scalar(
        registry,
        "tstzrange_subdiff",
        &[OID_TIMESTAMPTZ, OID_TIMESTAMPTZ],
        OID_FLOAT8,
        true,
        tstzrange_subdiff,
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

/// Extracts an optional `timestamptz` endpoint.
fn timestamptz_value(value: &Datum) -> Result<Option<TimestampTz>, FuncError> {
    match value {
        Datum::Null => Ok(None),
        Datum::TimestampTz(value) => Ok(Some(*value)),
        other => Err(wrong_type("timestamptz", Some(other))),
    }
}

/// `tstzrange(lower, upper [, bounds])`.
fn tstzrange(args: &[Datum]) -> Result<Datum, FuncError> {
    let range = build_range(args, timestamptz_value)?;
    Ok(Datum::Range(Box::new(RangeDatum::TimestampTz(range))))
}

/// `int4range_canonical(int4range)`.
fn int4range_canonical(args: &[Datum]) -> Result<Datum, FuncError> {
    match range_arg(args, 0)? {
        RangeDatum::Int4(range) => Ok(Datum::Range(Box::new(RangeDatum::Int4(canonicalize_int4(range.clone())?)))),
        other => Err(wrong_type("int4range", Some(&Datum::Range(Box::new(other.clone()))))),
    }
}

/// `int8range_canonical(int8range)`.
fn int8range_canonical(args: &[Datum]) -> Result<Datum, FuncError> {
    match range_arg(args, 0)? {
        RangeDatum::Int8(range) => Ok(Datum::Range(Box::new(RangeDatum::Int8(canonicalize_int8(range.clone())?)))),
        other => Err(wrong_type("int8range", Some(&Datum::Range(Box::new(other.clone()))))),
    }
}

/// `daterange_canonical(daterange)`.
fn daterange_canonical(args: &[Datum]) -> Result<Datum, FuncError> {
    match range_arg(args, 0)? {
        RangeDatum::Date(range) => Ok(Datum::Range(Box::new(RangeDatum::Date(canonicalize_date(range.clone())?)))),
        other => Err(wrong_type("daterange", Some(&Datum::Range(Box::new(other.clone()))))),
    }
}

fn float8_datum(value: f64) -> Result<Datum, FuncError> {
    if !value.is_finite() {
        return Err(FuncError::Overflow);
    }
    Ok(Datum::Float8(value))
}

/// `int4range_subdiff(int4, int4)`.
fn int4range_subdiff(args: &[Datum]) -> Result<Datum, FuncError> {
    let a = int4_value(args.first().unwrap_or(&Datum::Null))?.ok_or_else(|| FuncError::InvalidArgument("missing integer argument".into()))?;
    let b = int4_value(args.get(1).unwrap_or(&Datum::Null))?.ok_or_else(|| FuncError::InvalidArgument("missing integer argument".into()))?;
    float8_datum((a as f64) - (b as f64))
}

/// `int8range_subdiff(int8, int8)`.
fn int8range_subdiff(args: &[Datum]) -> Result<Datum, FuncError> {
    let a = int8_value(args.first().unwrap_or(&Datum::Null))?.ok_or_else(|| FuncError::InvalidArgument("missing bigint argument".into()))?;
    let b = int8_value(args.get(1).unwrap_or(&Datum::Null))?.ok_or_else(|| FuncError::InvalidArgument("missing bigint argument".into()))?;
    float8_datum((a as f64) - (b as f64))
}

/// `numrange_subdiff(numeric, numeric)`.
fn numrange_subdiff(args: &[Datum]) -> Result<Datum, FuncError> {
    let a = numeric_value(args.first().unwrap_or(&Datum::Null))?.ok_or_else(|| FuncError::InvalidArgument("missing numeric argument".into()))?;
    let b = numeric_value(args.get(1).unwrap_or(&Datum::Null))?.ok_or_else(|| FuncError::InvalidArgument("missing numeric argument".into()))?;
    let diff = a.checked_sub(&b).map_err(|_| FuncError::InvalidArgument("invalid numeric subtraction".into()))?;
    let text = diff.to_string();
    let value: f64 = text.parse().map_err(|_| FuncError::InvalidArgument("numeric is out of range for float8".into()))?;
    float8_datum(value)
}

/// `daterange_subdiff(date, date)`.
fn daterange_subdiff(args: &[Datum]) -> Result<Datum, FuncError> {
    let a = date_value(args.first().unwrap_or(&Datum::Null))?.ok_or_else(|| FuncError::InvalidArgument("missing date argument".into()))?;
    let b = date_value(args.get(1).unwrap_or(&Datum::Null))?.ok_or_else(|| FuncError::InvalidArgument("missing date argument".into()))?;
    float8_datum((a.days_since_unix_epoch() - b.days_since_unix_epoch()) as f64)
}

/// `tsrange_subdiff(timestamp, timestamp)`.
fn tsrange_subdiff(args: &[Datum]) -> Result<Datum, FuncError> {
    let a = timestamp_value(args.first().unwrap_or(&Datum::Null))?.ok_or_else(|| FuncError::InvalidArgument("missing timestamp argument".into()))?;
    let b = timestamp_value(args.get(1).unwrap_or(&Datum::Null))?.ok_or_else(|| FuncError::InvalidArgument("missing timestamp argument".into()))?;
    float8_datum(((a.micros() - b.micros()) as f64) / 1_000_000.0)
}

/// `tstzrange_subdiff(timestamptz, timestamptz)`.
fn tstzrange_subdiff(args: &[Datum]) -> Result<Datum, FuncError> {
    let a = timestamptz_value(args.first().unwrap_or(&Datum::Null))?.ok_or_else(|| FuncError::InvalidArgument("missing timestamptz argument".into()))?;
    let b = timestamptz_value(args.get(1).unwrap_or(&Datum::Null))?.ok_or_else(|| FuncError::InvalidArgument("missing timestamptz argument".into()))?;
    float8_datum(((a.micros() - b.micros()) as f64) / 1_000_000.0)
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
            (RangeDatum::TimestampTz(a), RangeDatum::TimestampTz(b)) => a.$method(b),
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
            (MultirangeDatum::TimestampTz(a), MultirangeDatum::TimestampTz(b)) => $function(a, b),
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

/// Compares two bounds using PostgreSQL's `range_cmp_bounds` ordering.
fn compare_bounds<T: Ord>(
    left: &Bound<T>,
    left_lower: bool,
    right: &Bound<T>,
    right_lower: bool,
) -> Ordering {
    match (left, right) {
        (Bound::Unbounded, Bound::Unbounded) => {
            if left_lower == right_lower {
                Ordering::Equal
            } else if left_lower {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (Bound::Unbounded, _) => {
            if left_lower {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (_, Bound::Unbounded) => {
            if right_lower {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        _ => {
            let left_value = left.as_value().expect("finite bound");
            let right_value = right.as_value().expect("finite bound");
            let by_value = left_value.cmp(right_value);
            if by_value != Ordering::Equal {
                return by_value;
            }
            let left_included = matches!(left, Bound::Included(_));
            let right_included = matches!(right, Bound::Included(_));
            match (left_included, right_included) {
                (true, true) => Ordering::Equal,
                (false, false) => {
                    if left_lower == right_lower {
                        Ordering::Equal
                    } else if left_lower {
                        Ordering::Greater
                    } else {
                        Ordering::Less
                    }
                }
                (false, true) => {
                    if left_lower {
                        Ordering::Greater
                    } else {
                        Ordering::Less
                    }
                }
                (true, false) => {
                    if right_lower {
                        Ordering::Less
                    } else {
                        Ordering::Greater
                    }
                }
            }
        }
    }
}

/// Compares two ranges using PostgreSQL's `range_cmp` ordering.
fn compare_ranges<T: Ord>(left: &Range<T>, right: &Range<T>) -> Ordering {
    match (left.is_empty(), right.is_empty()) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Less,
        (false, true) => return Ordering::Greater,
        (false, false) => {}
    }
    let lower = compare_bounds(&left.lower, true, &right.lower, true);
    if lower != Ordering::Equal {
        return lower;
    }
    compare_bounds(&left.upper, false, &right.upper, false)
}

/// Compares two ranges of the same family.
fn range_cmp_values(left: &RangeDatum, right: &RangeDatum) -> Result<Ordering, FuncError> {
    match (left, right) {
        (RangeDatum::Int4(a), RangeDatum::Int4(b)) => Ok(compare_ranges(a, b)),
        (RangeDatum::Int8(a), RangeDatum::Int8(b)) => Ok(compare_ranges(a, b)),
        (RangeDatum::Numeric(a), RangeDatum::Numeric(b)) => Ok(compare_ranges(a, b)),
        (RangeDatum::Date(a), RangeDatum::Date(b)) => Ok(compare_ranges(a, b)),
        (RangeDatum::Timestamp(a), RangeDatum::Timestamp(b)) => Ok(compare_ranges(a, b)),
        (RangeDatum::TimestampTz(a), RangeDatum::TimestampTz(b)) => Ok(compare_ranges(a, b)),
        (a, b) => Err(range_mismatch(a, b)),
    }
}

/// Converts an ordering to PostgreSQL's `int4` comparison result.
fn ordering_to_int4(ordering: Ordering) -> i32 {
    match ordering {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

/// `range_cmp(range, range)`: three-way comparison.
fn range_cmp(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = range_arg(args, 0)?;
    let right = range_arg(args, 1)?;
    Ok(Datum::Int4(ordering_to_int4(range_cmp_values(
        left, right,
    )?)))
}

/// Builds a boolean range comparison function.
macro_rules! range_cmp_fn {
    ($name:ident, $pattern:pat) => {
        fn $name(args: &[Datum]) -> Result<Datum, FuncError> {
            let left = range_arg(args, 0)?;
            let right = range_arg(args, 1)?;
            let ordering = range_cmp_values(left, right)?;
            Ok(Datum::Bool(matches!(ordering, $pattern)))
        }
    };
}

range_cmp_fn!(range_eq, Ordering::Equal);
range_cmp_fn!(range_ne, Ordering::Less | Ordering::Greater);
range_cmp_fn!(range_lt, Ordering::Less);
range_cmp_fn!(range_le, Ordering::Less | Ordering::Equal);
range_cmp_fn!(range_gt, Ordering::Greater);
range_cmp_fn!(range_ge, Ordering::Greater | Ordering::Equal);

/// `range &< range` semantics: does not extend to the right of.
fn range_overleft_values<T: Ord>(left: &Range<T>, right: &Range<T>) -> bool {
    if left.is_empty() || right.is_empty() {
        return false;
    }
    compare_bounds(&left.upper, false, &right.upper, false) != Ordering::Greater
}

/// `range &> range` semantics: does not extend to the left of.
fn range_overright_values<T: Ord>(left: &Range<T>, right: &Range<T>) -> bool {
    if left.is_empty() || right.is_empty() {
        return false;
    }
    compare_bounds(&left.lower, true, &right.lower, true) != Ordering::Less
}

/// Strictly-left-of semantics used by `range_before`.
fn range_before_values<T: Ord>(left: &Range<T>, right: &Range<T>) -> bool {
    if left.is_empty() || right.is_empty() {
        return false;
    }
    compare_bounds(&left.upper, false, &right.lower, true) == Ordering::Less
}

/// Strictly-right-of semantics used by `range_after`.
fn range_after_values<T: Ord>(left: &Range<T>, right: &Range<T>) -> bool {
    if left.is_empty() || right.is_empty() {
        return false;
    }
    compare_bounds(&left.lower, true, &right.upper, false) == Ordering::Greater
}

/// Builds a boolean predicate function over two ranges.
macro_rules! range_bool_fn {
    ($name:ident, $function:ident) => {
        fn $name(args: &[Datum]) -> Result<Datum, FuncError> {
            let left = range_arg(args, 0)?;
            let right = range_arg(args, 1)?;
            let result = match (left, right) {
                (RangeDatum::Int4(a), RangeDatum::Int4(b)) => $function(a, b),
                (RangeDatum::Int8(a), RangeDatum::Int8(b)) => $function(a, b),
                (RangeDatum::Numeric(a), RangeDatum::Numeric(b)) => $function(a, b),
                (RangeDatum::Date(a), RangeDatum::Date(b)) => $function(a, b),
                (RangeDatum::Timestamp(a), RangeDatum::Timestamp(b)) => $function(a, b),
                (RangeDatum::TimestampTz(a), RangeDatum::TimestampTz(b)) => $function(a, b),
                (a, b) => return Err(range_mismatch(a, b)),
            };
            Ok(Datum::Bool(result))
        }
    };
}

range_bool_fn!(range_overleft, range_overleft_values);
range_bool_fn!(range_overright, range_overright_values);
range_bool_fn!(range_before, range_before_values);
range_bool_fn!(range_after, range_after_values);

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
            (RangeDatum::TimestampTz(a), RangeDatum::TimestampTz(b)) => {
                RangeDatum::TimestampTz(range_set(a, b, $operation)?)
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
    let (Some(left_first), Some(left_last), Some(right_first), Some(right_last)) = (
        left.ranges().first(),
        left.ranges().last(),
        right.ranges().first(),
        right.ranges().last(),
    ) else {
        return false;
    };
    if adjacent_bounds(&left_last.upper, &right_first.lower) {
        return true;
    }
    adjacent_bounds(&right_last.upper, &left_first.lower)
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

/// Returns whether an upper bound touches a lower bound with exactly one side
/// including the shared value.
fn adjacent_bounds<T: PartialEq>(upper: &Bound<T>, lower: &Bound<T>) -> bool {
    match (upper, lower) {
        (Bound::Included(a), Bound::Excluded(b)) | (Bound::Excluded(a), Bound::Included(b)) => {
            a == b
        }
        _ => false,
    }
}

/// Compares two multiranges lexicographically by their normalized ranges.
fn compare_multiranges<T: Ord + Clone>(left: &Multirange<T>, right: &Multirange<T>) -> Ordering {
    let left_ranges = left.ranges();
    let right_ranges = right.ranges();
    let max = left_ranges.len().max(right_ranges.len());
    for index in 0..max {
        if index >= left_ranges.len() {
            return Ordering::Less;
        }
        if index >= right_ranges.len() {
            return Ordering::Greater;
        }
        let ordering = compare_ranges(&left_ranges[index], &right_ranges[index]);
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

/// Compares two multiranges of the same family.
fn multirange_cmp_values(
    left: &MultirangeDatum,
    right: &MultirangeDatum,
) -> Result<Ordering, FuncError> {
    match (left, right) {
        (MultirangeDatum::Int4(a), MultirangeDatum::Int4(b)) => Ok(compare_multiranges(a, b)),
        (MultirangeDatum::Int8(a), MultirangeDatum::Int8(b)) => Ok(compare_multiranges(a, b)),
        (MultirangeDatum::Numeric(a), MultirangeDatum::Numeric(b)) => Ok(compare_multiranges(a, b)),
        (MultirangeDatum::Date(a), MultirangeDatum::Date(b)) => Ok(compare_multiranges(a, b)),
        (MultirangeDatum::Timestamp(a), MultirangeDatum::Timestamp(b)) => {
            Ok(compare_multiranges(a, b))
        }
        (MultirangeDatum::TimestampTz(a), MultirangeDatum::TimestampTz(b)) => {
            Ok(compare_multiranges(a, b))
        }
        (a, b) => Err(multirange_mismatch(a, b)),
    }
}

/// `multirange_cmp(multirange, multirange)`: three-way comparison.
fn multi_cmp(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = multirange_arg(args, 0)?;
    let right = multirange_arg(args, 1)?;
    Ok(Datum::Int4(ordering_to_int4(multirange_cmp_values(
        left, right,
    )?)))
}

/// Builds a boolean multirange comparison function.
macro_rules! multirange_cmp_fn {
    ($name:ident, $pattern:pat) => {
        fn $name(args: &[Datum]) -> Result<Datum, FuncError> {
            let left = multirange_arg(args, 0)?;
            let right = multirange_arg(args, 1)?;
            let ordering = multirange_cmp_values(left, right)?;
            Ok(Datum::Bool(matches!(ordering, $pattern)))
        }
    };
}

multirange_cmp_fn!(multi_eq, Ordering::Equal);
multirange_cmp_fn!(multi_ne, Ordering::Less | Ordering::Greater);
multirange_cmp_fn!(multi_lt, Ordering::Less);
multirange_cmp_fn!(multi_le, Ordering::Less | Ordering::Equal);
multirange_cmp_fn!(multi_gt, Ordering::Greater);
multirange_cmp_fn!(multi_ge, Ordering::Greater | Ordering::Equal);

/// `multirange &< multirange`: does not extend to the right of.
fn multirange_overleft<T: Ord + Clone>(left: &Multirange<T>, right: &Multirange<T>) -> bool {
    match (left.ranges().last(), right.ranges().last()) {
        (Some(left), Some(right)) => range_overleft_values(left, right),
        _ => false,
    }
}

/// `multirange &> multirange`: does not extend to the left of.
fn multirange_overright<T: Ord + Clone>(left: &Multirange<T>, right: &Multirange<T>) -> bool {
    match (left.ranges().first(), right.ranges().first()) {
        (Some(left), Some(right)) => range_overright_values(left, right),
        _ => false,
    }
}

/// `multirange << multirange`: strictly left of.
fn multirange_before<T: Ord + Clone>(left: &Multirange<T>, right: &Multirange<T>) -> bool {
    match (left.ranges().last(), right.ranges().first()) {
        (Some(left), Some(right)) => range_before_values(left, right),
        _ => false,
    }
}

/// `multirange >> multirange`: strictly right of.
fn multirange_after<T: Ord + Clone>(left: &Multirange<T>, right: &Multirange<T>) -> bool {
    match (left.ranges().first(), right.ranges().last()) {
        (Some(left), Some(right)) => range_after_values(left, right),
        _ => false,
    }
}

multirange_bool_fn!(multi_overleft, multirange_overleft);
multirange_bool_fn!(multi_overright, multirange_overright);
multirange_bool_fn!(multi_before, multirange_before);
multirange_bool_fn!(multi_after, multirange_after);

/// Returns whether any range of a multirange overlaps a range.
fn multirange_overlaps_range_value<T: Ord + Clone>(
    multirange: &Multirange<T>,
    range: &Range<T>,
) -> bool {
    multirange
        .ranges()
        .iter()
        .any(|candidate| candidate.overlaps(range))
}

/// Returns whether a multirange does not extend right of a range.
fn multirange_overleft_range_value<T: Ord + Clone>(
    multirange: &Multirange<T>,
    range: &Range<T>,
) -> bool {
    match multirange.ranges().last() {
        Some(last) => range_overleft_values(last, range),
        None => false,
    }
}

/// Returns whether a multirange does not extend left of a range.
fn multirange_overright_range_value<T: Ord + Clone>(
    multirange: &Multirange<T>,
    range: &Range<T>,
) -> bool {
    match multirange.ranges().first() {
        Some(first) => range_overright_values(first, range),
        None => false,
    }
}

/// Returns whether a multirange and a range are adjacent.
fn multirange_adjacent_range_value<T: Ord + Clone>(
    multirange: &Multirange<T>,
    range: &Range<T>,
) -> bool {
    let (Some(first), Some(last)) = (multirange.ranges().first(), multirange.ranges().last())
    else {
        return false;
    };
    if range.is_empty() {
        return false;
    }
    adjacent_bounds(&range.upper, &first.lower) || adjacent_bounds(&last.upper, &range.lower)
}

/// Returns whether a range and a multirange are adjacent.
fn range_adjacent_multirange_value<T: Ord + Clone>(
    range: &Range<T>,
    multirange: &Multirange<T>,
) -> bool {
    multirange_adjacent_range_value(multirange, range)
}

/// Returns whether a range overlaps a multirange.
fn range_overlaps_multirange_value<T: Ord + Clone>(
    range: &Range<T>,
    multirange: &Multirange<T>,
) -> bool {
    multirange_overlaps_range_value(multirange, range)
}

/// Returns whether a multirange is strictly left of a range.
fn multirange_before_range_value<T: Ord + Clone>(
    multirange: &Multirange<T>,
    range: &Range<T>,
) -> bool {
    match multirange.ranges().last() {
        Some(last) => range_before_values(last, range),
        None => false,
    }
}

/// Returns whether a range is strictly left of a multirange.
fn range_before_multirange_value<T: Ord + Clone>(
    range: &Range<T>,
    multirange: &Multirange<T>,
) -> bool {
    match multirange.ranges().first() {
        Some(first) => range_before_values(range, first),
        None => false,
    }
}

/// Returns whether a multirange is strictly right of a range.
fn multirange_after_range_value<T: Ord + Clone>(
    multirange: &Multirange<T>,
    range: &Range<T>,
) -> bool {
    match multirange.ranges().first() {
        Some(first) => range_after_values(first, range),
        None => false,
    }
}

/// Returns whether a range is strictly right of a multirange.
fn range_after_multirange_value<T: Ord + Clone>(
    range: &Range<T>,
    multirange: &Multirange<T>,
) -> bool {
    match multirange.ranges().last() {
        Some(last) => range_after_values(range, last),
        None => false,
    }
}

/// Returns whether a range contains every range of a multirange.
fn range_contains_multirange_value<T: Ord + Clone>(
    range: &Range<T>,
    multirange: &Multirange<T>,
) -> bool {
    multirange
        .ranges()
        .iter()
        .all(|item| range.contains_range(item))
}

/// Returns whether a multirange is contained by a range.
fn multirange_contained_by_range_value<T: Ord + Clone>(
    multirange: &Multirange<T>,
    range: &Range<T>,
) -> bool {
    range_contains_multirange_value(range, multirange)
}

/// Builds an error for mismatched range and multirange families.
fn multirange_range_mismatch(multirange: &MultirangeDatum, range: &RangeDatum) -> FuncError {
    FuncError::InvalidArgument(format!(
        "range types {} and {} do not match",
        multirange.type_name(),
        range.type_name()
    ))
}

/// Builds a boolean predicate function taking a multirange then a range.
macro_rules! multirange_range_bool_fn {
    ($name:ident, $function:ident) => {
        fn $name(args: &[Datum]) -> Result<Datum, FuncError> {
            let multirange = multirange_arg(args, 0)?;
            let range = range_arg(args, 1)?;
            let result = match (multirange, range) {
                (MultirangeDatum::Int4(m), RangeDatum::Int4(r)) => $function(m, r),
                (MultirangeDatum::Int8(m), RangeDatum::Int8(r)) => $function(m, r),
                (MultirangeDatum::Numeric(m), RangeDatum::Numeric(r)) => $function(m, r),
                (MultirangeDatum::Date(m), RangeDatum::Date(r)) => $function(m, r),
                (MultirangeDatum::Timestamp(m), RangeDatum::Timestamp(r)) => $function(m, r),
                (MultirangeDatum::TimestampTz(m), RangeDatum::TimestampTz(r)) => $function(m, r),
                (m, r) => return Err(multirange_range_mismatch(m, r)),
            };
            Ok(Datum::Bool(result))
        }
    };
}

multirange_range_bool_fn!(multi_overlaps_range, multirange_overlaps_range_value);
multirange_range_bool_fn!(multi_overleft_range, multirange_overleft_range_value);
multirange_range_bool_fn!(multi_overright_range, multirange_overright_range_value);
multirange_range_bool_fn!(multi_adjacent_range, multirange_adjacent_range_value);
multirange_range_bool_fn!(multi_before_range, multirange_before_range_value);
multirange_range_bool_fn!(multi_after_range, multirange_after_range_value);
multirange_range_bool_fn!(
    multi_contained_by_range,
    multirange_contained_by_range_value
);

/// Builds a boolean predicate function taking a range then a multirange.
macro_rules! range_multirange_bool_fn {
    ($name:ident, $function:ident) => {
        fn $name(args: &[Datum]) -> Result<Datum, FuncError> {
            let range = range_arg(args, 0)?;
            let multirange = multirange_arg(args, 1)?;
            let result = match (range, multirange) {
                (RangeDatum::Int4(r), MultirangeDatum::Int4(m)) => $function(r, m),
                (RangeDatum::Int8(r), MultirangeDatum::Int8(m)) => $function(r, m),
                (RangeDatum::Numeric(r), MultirangeDatum::Numeric(m)) => $function(r, m),
                (RangeDatum::Date(r), MultirangeDatum::Date(m)) => $function(r, m),
                (RangeDatum::Timestamp(r), MultirangeDatum::Timestamp(m)) => $function(r, m),
                (RangeDatum::TimestampTz(r), MultirangeDatum::TimestampTz(m)) => $function(r, m),
                (r, m) => return Err(multirange_range_mismatch(m, r)),
            };
            Ok(Datum::Bool(result))
        }
    };
}

range_multirange_bool_fn!(range_overlaps_multi, range_overlaps_multirange_value);
range_multirange_bool_fn!(range_overleft_multi, range_overleft_multirange_value);
range_multirange_bool_fn!(range_overright_multi, range_overright_multirange_value);
range_multirange_bool_fn!(range_adjacent_multi, range_adjacent_multirange_value);
range_multirange_bool_fn!(range_before_multi, range_before_multirange_value);
range_multirange_bool_fn!(range_after_multi, range_after_multirange_value);
range_multirange_bool_fn!(range_contains_multi, range_contains_multirange_value);

/// Returns whether a range does not extend right of a multirange.
fn range_overleft_multirange_value<T: Ord + Clone>(
    range: &Range<T>,
    multirange: &Multirange<T>,
) -> bool {
    match multirange.ranges().last() {
        Some(last) => range_overleft_values(range, last),
        None => false,
    }
}

/// Returns whether a range does not extend left of a multirange.
fn range_overright_multirange_value<T: Ord + Clone>(
    range: &Range<T>,
    multirange: &Multirange<T>,
) -> bool {
    match multirange.ranges().first() {
        Some(first) => range_overright_values(range, first),
        None => false,
    }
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
            (MultirangeDatum::TimestampTz(a), MultirangeDatum::TimestampTz(b)) => {
                MultirangeDatum::TimestampTz(a.$method(b))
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

/// Intersects two accumulated range or multirange values for
/// `range_intersect_agg`.
pub(crate) fn intersect_aggregate_values(left: &Datum, right: &Datum) -> Result<Datum, FuncError> {
    match (left, right) {
        (Datum::Range(a), Datum::Range(b)) => Ok(Datum::Range(Box::new(range_set_apply!(
            &**a,
            &**b,
            RangeSetOp::Intersection
        )))),
        (Datum::Multirange(a), Datum::Multirange(b)) => Ok(Datum::Multirange(Box::new(
            multirange_set_apply!(&**a, &**b, intersection),
        ))),
        (Datum::Null, other) => Ok(other.clone()),
        (other, Datum::Null) => Ok(other.clone()),
        _ => Err(FuncError::InvalidArgument(
            "range_intersect_agg arguments must have matching types".into(),
        )),
    }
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
            MultirangeDatum::TimestampTz(r) => r
                .ranges()
                .first()
                .and_then(lower_endpoint)
                .map_or(Datum::Null, |value| Datum::TimestampTz(*value)),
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
        RangeDatum::TimestampTz(range) => {
            lower_endpoint(range).map_or(Datum::Null, |value| Datum::TimestampTz(*value))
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
            MultirangeDatum::TimestampTz(r) => r
                .ranges()
                .last()
                .and_then(upper_endpoint)
                .map_or(Datum::Null, |value| Datum::TimestampTz(*value)),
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
        RangeDatum::TimestampTz(range) => {
            upper_endpoint(range).map_or(Datum::Null, |value| Datum::TimestampTz(*value))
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
            RangeDatum::TimestampTz(r) => lower_included(r),
        },
        Some(Datum::Multirange(range)) => match &**range {
            MultirangeDatum::Int4(r) => first_lower_included(r),
            MultirangeDatum::Int8(r) => first_lower_included(r),
            MultirangeDatum::Numeric(r) => first_lower_included(r),
            MultirangeDatum::Date(r) => first_lower_included(r),
            MultirangeDatum::Timestamp(r) => first_lower_included(r),
            MultirangeDatum::TimestampTz(r) => first_lower_included(r),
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
            RangeDatum::TimestampTz(r) => upper_included(r),
        },
        Some(Datum::Multirange(range)) => match &**range {
            MultirangeDatum::Int4(r) => last_upper_included(r),
            MultirangeDatum::Int8(r) => last_upper_included(r),
            MultirangeDatum::Numeric(r) => last_upper_included(r),
            MultirangeDatum::Date(r) => last_upper_included(r),
            MultirangeDatum::Timestamp(r) => last_upper_included(r),
            MultirangeDatum::TimestampTz(r) => last_upper_included(r),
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
            RangeDatum::TimestampTz(r) => r.is_empty(),
        },
        Some(Datum::Multirange(range)) => match &**range {
            MultirangeDatum::Int4(r) => r.is_empty(),
            MultirangeDatum::Int8(r) => r.is_empty(),
            MultirangeDatum::Numeric(r) => r.is_empty(),
            MultirangeDatum::Date(r) => r.is_empty(),
            MultirangeDatum::Timestamp(r) => r.is_empty(),
            MultirangeDatum::TimestampTz(r) => r.is_empty(),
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
            RangeDatum::TimestampTz(r) => lower_unbounded(r),
        },
        Some(Datum::Multirange(range)) => match &**range {
            MultirangeDatum::Int4(r) => first_lower_unbounded(r),
            MultirangeDatum::Int8(r) => first_lower_unbounded(r),
            MultirangeDatum::Numeric(r) => first_lower_unbounded(r),
            MultirangeDatum::Date(r) => first_lower_unbounded(r),
            MultirangeDatum::Timestamp(r) => first_lower_unbounded(r),
            MultirangeDatum::TimestampTz(r) => first_lower_unbounded(r),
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
            RangeDatum::TimestampTz(r) => upper_unbounded(r),
        },
        Some(Datum::Multirange(range)) => match &**range {
            MultirangeDatum::Int4(r) => last_upper_unbounded(r),
            MultirangeDatum::Int8(r) => last_upper_unbounded(r),
            MultirangeDatum::Numeric(r) => last_upper_unbounded(r),
            MultirangeDatum::Date(r) => last_upper_unbounded(r),
            MultirangeDatum::Timestamp(r) => last_upper_unbounded(r),
            MultirangeDatum::TimestampTz(r) => last_upper_unbounded(r),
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
            MultirangeDatum::TimestampTz(r) => {
                RangeDatum::TimestampTz(span(r, TimestampTz::POSTGRES_EPOCH))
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
        (MultirangeDatum::TimestampTz(r), Datum::TimestampTz(v)) => r.contains(v),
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
        (MultirangeDatum::TimestampTz(m), RangeDatum::TimestampTz(r)) => m.contains_range(r),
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

/// Builds a `tstzmultirange` from ranges.
fn tstzmultirange_ctor(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut result = TimestampTzMultirange::new();
    for arg in flatten_range_args(args) {
        match arg {
            Datum::Range(r) => match &**r {
                RangeDatum::TimestampTz(value) => result.add(value.clone()),
                _ => return Err(FuncError::InvalidArgument("expected tstzrange".into())),
            },
            Datum::Multirange(m) => match &**m {
                MultirangeDatum::TimestampTz(value) => {
                    for range in value.ranges() {
                        result.add(range.clone());
                    }
                }
                _ => return Err(FuncError::InvalidArgument("expected tstzmultirange".into())),
            },
            _ => return Err(FuncError::InvalidArgument("expected tstzrange".into())),
        }
    }
    Ok(Datum::Multirange(Box::new(MultirangeDatum::TimestampTz(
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
            (RangeDatum::TimestampTz(item), Some(RangeAccumulator::TimestampTz(ranges))) => {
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
            (RangeDatum::TimestampTz(item), slot) => {
                let mut ranges = TimestampTzMultirange::new();
                ranges.add(item.clone());
                *slot = Some(RangeAccumulator::TimestampTz(ranges));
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
            (MultirangeDatum::TimestampTz(item), Some(RangeAccumulator::TimestampTz(ranges))) => {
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
            (MultirangeDatum::TimestampTz(item), slot) => {
                *slot = Some(RangeAccumulator::TimestampTz(item.clone()));
            }
        },
        other => return Err(wrong_type("range or multirange", Some(other))),
    }
    Ok(())
}
