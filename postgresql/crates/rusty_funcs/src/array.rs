//! Array functions and the `array_agg` aggregate.
//!
//! [`Datum::Array`] stores nested arrays without dimension metadata, so
//! multidimensional values are handled by nesting and the lower bound is
//! always 1.

use std::cmp::Ordering;

use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_INT4, OID_INT4_ARRAY, OID_TEXT};

use crate::compare::compare_values;
use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, Volatility};
use crate::oid_names::OID_TEXT_ARRAY;
use crate::registry::{OID_ANY, Registry, scalar};

/// Registers array functions and `array_agg`.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    scalar(
        registry,
        "array_length",
        &[OID_ANY, OID_INT4],
        OID_INT4,
        true,
        array_length,
    )?;
    scalar(
        registry,
        "array_lower",
        &[OID_ANY, OID_INT4],
        OID_INT4,
        true,
        array_lower,
    )?;
    scalar(
        registry,
        "array_upper",
        &[OID_ANY, OID_INT4],
        OID_INT4,
        true,
        array_upper,
    )?;
    scalar(
        registry,
        "cardinality",
        &[OID_ANY],
        OID_INT4,
        true,
        cardinality,
    )?;
    scalar(
        registry,
        "array_ndims",
        &[OID_ANY],
        OID_INT4,
        true,
        array_ndims,
    )?;
    scalar(
        registry,
        "array_append",
        &[OID_ANY, OID_ANY],
        OID_ANY,
        false,
        array_append,
    )?;
    scalar(
        registry,
        "array_prepend",
        &[OID_ANY, OID_ANY],
        OID_ANY,
        false,
        array_prepend,
    )?;
    scalar(
        registry,
        "array_cat",
        &[OID_ANY, OID_ANY],
        OID_ANY,
        false,
        array_cat,
    )?;
    scalar(
        registry,
        "array_position",
        &[OID_ANY, OID_ANY],
        OID_INT4,
        false,
        array_position,
    )?;
    scalar(
        registry,
        "array_position",
        &[OID_ANY, OID_ANY, OID_INT4],
        OID_INT4,
        false,
        array_position_start,
    )?;
    scalar(
        registry,
        "array_remove",
        &[OID_ANY, OID_ANY],
        OID_ANY,
        false,
        array_remove,
    )?;
    scalar(
        registry,
        "array_replace",
        &[OID_ANY, OID_ANY, OID_ANY],
        OID_ANY,
        false,
        array_replace,
    )?;
    scalar(
        registry,
        "array_fill",
        &[OID_ANY, OID_ANY],
        OID_ANY,
        false,
        array_fill,
    )?;
    scalar(
        registry,
        "array_fill",
        &[OID_ANY, OID_ANY, OID_ANY],
        OID_ANY,
        false,
        array_fill_with_lower,
    )?;
    scalar(
        registry,
        "trim_array",
        &[OID_ANY, OID_INT4],
        OID_ANY,
        true,
        trim_array,
    )?;
    scalar(
        registry,
        "array_reverse",
        &[OID_ANY],
        OID_ANY,
        true,
        array_reverse,
    )?;
    scalar(
        registry,
        "array_sample",
        &[OID_ANY, OID_INT4],
        OID_ANY,
        true,
        array_sample,
    )?;
    for (name, function) in [
        (
            "@>",
            array_contains as fn(&[Datum]) -> Result<Datum, FuncError>,
        ),
        ("<@", array_contained),
        ("&&", array_overlaps),
    ] {
        scalar(
            registry,
            name,
            &[OID_ANY, OID_ANY],
            OID_BOOL,
            true,
            function,
        )?;
    }
    for (name, function) in [
        (
            "arraycontains",
            array_contains as fn(&[Datum]) -> Result<Datum, FuncError>,
        ),
        ("arraycontained", array_contained),
        ("arrayoverlap", array_overlaps),
    ] {
        scalar(
            registry,
            name,
            &[OID_ANY, OID_ANY],
            OID_BOOL,
            true,
            function,
        )?;
    }
    for (name, function) in [
        (
            "array_eq",
            array_eq as fn(&[Datum]) -> Result<Datum, FuncError>,
        ),
        ("array_ne", array_ne),
        ("array_lt", array_lt),
        ("array_le", array_le),
        ("array_gt", array_gt),
        ("array_ge", array_ge),
    ] {
        scalar(
            registry,
            name,
            &[OID_ANY, OID_ANY],
            OID_BOOL,
            true,
            function,
        )?;
    }
    scalar(
        registry,
        "array_larger",
        &[OID_ANY, OID_ANY],
        OID_ANY,
        true,
        array_larger,
    )?;
    scalar(
        registry,
        "array_smaller",
        &[OID_ANY, OID_ANY],
        OID_ANY,
        true,
        array_smaller,
    )?;
    scalar(registry, "unnest", &[OID_ANY], OID_ANY, true, unnest)?;
    scalar(
        registry,
        "string_to_array",
        &[OID_TEXT, OID_TEXT],
        OID_TEXT_ARRAY,
        false,
        string_to_array,
    )?;
    scalar(
        registry,
        "string_to_array",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_TEXT_ARRAY,
        false,
        string_to_array_null,
    )?;
    scalar(
        registry,
        "array_to_string",
        &[OID_ANY, OID_TEXT],
        OID_TEXT,
        false,
        array_to_string,
    )?;
    scalar(
        registry,
        "array_to_string",
        &[OID_ANY, OID_TEXT, OID_TEXT],
        OID_TEXT,
        false,
        array_to_string_null,
    )?;
    scalar(
        registry,
        "array_positions",
        &[OID_ANY, OID_ANY],
        OID_INT4_ARRAY,
        false,
        array_positions,
    )?;
    scalar(
        registry,
        "array_dims",
        &[OID_ANY],
        OID_TEXT,
        true,
        array_dims,
    )?;
    scalar(
        registry,
        "array_shuffle",
        &[OID_ANY],
        OID_ANY,
        true,
        array_shuffle,
    )?;
    scalar(
        registry,
        "array_sort",
        &[OID_ANY],
        OID_ANY,
        true,
        array_sort,
    )?;
    scalar(
        registry,
        "array_sort",
        &[OID_ANY, OID_BOOL],
        OID_ANY,
        true,
        array_sort_descending,
    )?;
    scalar(
        registry,
        "array_sort",
        &[OID_ANY, OID_BOOL, OID_BOOL],
        OID_ANY,
        true,
        array_sort_full,
    )?;
    scalar(
        registry,
        "generate_subscripts",
        &[OID_ANY, OID_INT4],
        OID_INT4_ARRAY,
        true,
        generate_subscripts,
    )?;
    scalar(
        registry,
        "generate_subscripts",
        &[OID_ANY, OID_INT4, OID_BOOL],
        OID_INT4_ARRAY,
        true,
        generate_subscripts_reverse,
    )?;
    scalar(
        registry,
        "string_to_table",
        &[OID_TEXT, OID_TEXT],
        OID_TEXT_ARRAY,
        false,
        string_to_array,
    )?;
    scalar(
        registry,
        "string_to_table",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_TEXT_ARRAY,
        false,
        string_to_array_null,
    )?;

    registry.register_builtin(
        "array_agg",
        &[OID_ANY],
        OID_ANY,
        FunctionKind::Aggregate,
        Volatility::Immutable,
        false,
        Implementation::Aggregate(crate::aggregate::AggregateKind::ArrayAgg),
    )?;
    Ok(())
}

/// Extracts an array argument.
fn array_arg(args: &[Datum], index: usize) -> Result<&[Datum], FuncError> {
    match args.get(index) {
        Some(Datum::Array(items)) => Ok(items),
        other => Err(wrong_type("array", other)),
    }
}

/// Extracts an `int4` argument.
fn int_arg(args: &[Datum], index: usize) -> Result<i32, FuncError> {
    match args.get(index) {
        Some(Datum::Int4(value)) => Ok(*value),
        other => Err(wrong_type("integer", other)),
    }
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

/// Returns the length of a 1-based array dimension, or `None` when it does
/// not exist.
fn dimension_length(items: &[Datum], dimension: i32) -> Option<usize> {
    if dimension < 1 || items.is_empty() {
        return None;
    }
    if dimension == 1 {
        return Some(items.len());
    }
    match items.first() {
        Some(Datum::Array(inner)) => dimension_length(inner, dimension - 1),
        _ => None,
    }
}

/// Counts the leaf elements of a possibly nested array.
fn element_count(items: &[Datum]) -> usize {
    items
        .iter()
        .map(|item| match item {
            Datum::Array(inner) => element_count(inner),
            _ => 1,
        })
        .sum()
}

/// Returns the number of dimensions of a possibly nested array.
fn dimension_count(items: &[Datum]) -> usize {
    if items.is_empty() {
        return 0;
    }
    match items.first() {
        Some(Datum::Array(inner)) => 1 + dimension_count(inner),
        _ => 1,
    }
}

/// Converts a length to `int4`.
fn count(value: usize) -> Result<Datum, FuncError> {
    i32::try_from(value)
        .map(Datum::Int4)
        .map_err(|_| FuncError::Overflow)
}

/// `array_length(array, dimension)`.
fn array_length(args: &[Datum]) -> Result<Datum, FuncError> {
    let items = array_arg(args, 0)?;
    match dimension_length(items, int_arg(args, 1)?) {
        Some(length) => count(length),
        None => Ok(Datum::Null),
    }
}

/// `array_lower(array, dimension)`.
fn array_lower(args: &[Datum]) -> Result<Datum, FuncError> {
    let items = array_arg(args, 0)?;
    Ok(if dimension_length(items, int_arg(args, 1)?).is_some() {
        Datum::Int4(1)
    } else {
        Datum::Null
    })
}

/// `array_upper(array, dimension)`.
fn array_upper(args: &[Datum]) -> Result<Datum, FuncError> {
    let items = array_arg(args, 0)?;
    match dimension_length(items, int_arg(args, 1)?) {
        Some(length) => count(length),
        None => Ok(Datum::Null),
    }
}

/// `cardinality(array)`.
fn cardinality(args: &[Datum]) -> Result<Datum, FuncError> {
    count(element_count(array_arg(args, 0)?))
}

/// `array_ndims(array)`.
fn array_ndims(args: &[Datum]) -> Result<Datum, FuncError> {
    let items = array_arg(args, 0)?;
    if items.is_empty() {
        return Ok(Datum::Null);
    }
    count(dimension_count(items))
}

/// `array_append(array, element)`.
fn array_append(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut items = match args.first() {
        Some(Datum::Null) | None => Vec::new(),
        Some(Datum::Array(items)) => items.clone(),
        Some(other) => return Err(wrong_type("array", Some(other))),
    };
    items.push(args.get(1).cloned().unwrap_or(Datum::Null));
    Ok(Datum::Array(items))
}

/// `array_prepend(element, array)`.
fn array_prepend(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut items = vec![args.first().cloned().unwrap_or(Datum::Null)];
    match args.get(1) {
        Some(Datum::Null) | None => {}
        Some(Datum::Array(existing)) => items.extend_from_slice(existing),
        Some(other) => return Err(wrong_type("array", Some(other))),
    }
    Ok(Datum::Array(items))
}

/// `array_cat(left, right)`, treating `NULL` as an empty array.
fn array_cat(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = args.first().unwrap_or(&Datum::Null);
    let right = args.get(1).unwrap_or(&Datum::Null);
    let mut items = match left {
        Datum::Null => Vec::new(),
        Datum::Array(items) => items.clone(),
        other => return Err(wrong_type("array", Some(other))),
    };
    match right {
        Datum::Null => {}
        Datum::Array(right) => items.extend_from_slice(right),
        other => return Err(wrong_type("array", Some(other))),
    }
    Ok(if left.is_null() && right.is_null() {
        Datum::Null
    } else {
        Datum::Array(items)
    })
}

/// Returns true when two datums are considered equal by array containment
/// operators. Ordinary SQL equality applies, so `NULL` never matches `NULL`.
fn array_element_eq(left: &Datum, right: &Datum) -> bool {
    !left.is_null() && !right.is_null() && left == right
}

/// Returns true when an array element matches the search element of
/// `array_position`, `array_remove` and related functions.
///
/// These functions treat a `NULL` search argument as a request to locate
/// `NULL` elements, so two `NULL` values match even though ordinary SQL
/// equality would yield `NULL`.
fn array_search_match(element: &Datum, target: &Datum) -> bool {
    match (element, target) {
        (Datum::Null, Datum::Null) => true,
        (Datum::Null, _) | (_, Datum::Null) => false,
        (left, right) => left == right,
    }
}

/// `array_position(array, element)`.
fn array_position(args: &[Datum]) -> Result<Datum, FuncError> {
    if args.first().is_none_or(Datum::is_null) {
        return Ok(Datum::Null);
    }
    let items = array_arg(args, 0)?;
    let target = args.get(1).cloned().unwrap_or(Datum::Null);
    match items
        .iter()
        .position(|item| array_search_match(item, &target))
    {
        Some(index) => count(index + 1),
        None => Ok(Datum::Null),
    }
}

/// `array_position(array, element, start)`.
fn array_position_start(args: &[Datum]) -> Result<Datum, FuncError> {
    if args.first().is_none_or(Datum::is_null) {
        return Ok(Datum::Null);
    }
    let items = array_arg(args, 0)?;
    let target = args.get(1).cloned().unwrap_or(Datum::Null);
    let start = match args.get(2) {
        Some(Datum::Null) => {
            return Err(FuncError::Runtime {
                sqlstate: "22004",
                message: "initial position must not be null".into(),
            });
        }
        Some(Datum::Int4(value)) => *value,
        Some(other) => return Err(wrong_type("integer", Some(other))),
        None => return Err(wrong_type("integer", None)),
    };
    // A start at or before the first element begins the search at the head.
    let skip = if start <= 1 { 0 } else { (start - 1) as usize };
    match items
        .iter()
        .enumerate()
        .skip(skip)
        .find(|(_, item)| array_search_match(item, &target))
    {
        Some((index, _)) => count(index + 1),
        None => Ok(Datum::Null),
    }
}

/// `array_remove(array, element)`.
fn array_remove(args: &[Datum]) -> Result<Datum, FuncError> {
    if args.first().is_none_or(Datum::is_null) {
        return Ok(Datum::Null);
    }
    let items = array_arg(args, 0)?;
    let target = args.get(1).cloned().unwrap_or(Datum::Null);
    Ok(Datum::Array(
        items
            .iter()
            .filter(|item| !array_search_match(item, &target))
            .cloned()
            .collect(),
    ))
}

/// `array_replace(array, from, to)`.
fn array_replace(args: &[Datum]) -> Result<Datum, FuncError> {
    if args.first().is_none_or(Datum::is_null) {
        return Ok(Datum::Null);
    }
    let items = array_arg(args, 0)?;
    let from = args.get(1).cloned().unwrap_or(Datum::Null);
    let to = args.get(2).cloned().unwrap_or(Datum::Null);
    Ok(Datum::Array(
        items
            .iter()
            .map(|item| {
                if array_search_match(item, &from) {
                    to.clone()
                } else {
                    item.clone()
                }
            })
            .collect(),
    ))
}

/// Maximum number of elements PostgreSQL allows in an array.
const MAX_ARRAY_ELEMENTS: usize = 134_217_727;

/// `array_fill(value, dimensions)`.
///
/// PostgreSQL rejects a NULL dimension array with 22004 and accepts an empty
/// dimension array as a zero-dimensional result.
fn array_fill(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = args.first().cloned().unwrap_or(Datum::Null);
    if matches!(args.get(1), None | Some(Datum::Null)) {
        return Err(FuncError::Runtime {
            sqlstate: "22004",
            message: "dimension array or low bound array cannot be null".into(),
        });
    }
    let dimensions = int_array_arg(args, 1, false)?;
    build_filled(&value, &dimensions)
}

/// `array_fill(value, dimensions, lower_bounds)`.
///
/// The array carries no lower-bound metadata, so the lower bounds are only
/// validated for presence and length.
fn array_fill_with_lower(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = args.first().cloned().unwrap_or(Datum::Null);
    if matches!(args.get(1), None | Some(Datum::Null))
        || matches!(args.get(2), None | Some(Datum::Null))
    {
        return Err(FuncError::Runtime {
            sqlstate: "22004",
            message: "dimension array or low bound array cannot be null".into(),
        });
    }
    let dimensions = int_array_arg(args, 1, false)?;
    let lower = int_array_arg(args, 2, true)?;
    if lower.len() != dimensions.len() {
        return Err(FuncError::Runtime {
            sqlstate: "2202E",
            message: "wrong number of array subscripts".into(),
        });
    }
    build_filled(&value, &dimensions)
}

/// Extracts an array of integer dimensions or lower bounds.
fn int_array_arg(args: &[Datum], index: usize, allow_negative: bool) -> Result<Vec<i64>, FuncError> {
    if matches!(args.get(index), Some(Datum::Null)) {
        return Err(FuncError::Runtime {
            sqlstate: "22004",
            message: "dimension array or low bound array cannot be null".into(),
        });
    }
    let items = array_arg(args, index)?;
    if items.len() > 6 {
        return Err(FuncError::Runtime {
            sqlstate: "54000",
            message: format!(
                "number of array dimensions ({}) exceeds the maximum allowed (6)",
                items.len()
            ),
        });
    }
    let mut values = Vec::with_capacity(items.len());
    for item in items {
        let value = match item {
            Datum::Int4(value) => i64::from(*value),
            Datum::Int2(value) => i64::from(*value),
            Datum::Int8(value) => *value,
            Datum::Null => {
                return Err(FuncError::Runtime {
                    sqlstate: "22004",
                    message: "dimension values cannot be null".into(),
                });
            }
            _ => {
                return Err(FuncError::InvalidArgument(
                    "dimension values must be integers".into(),
                ));
            }
        };
        if !allow_negative && value < 0 {
            return Err(FuncError::Runtime {
                sqlstate: "54000",
                message: format!("array size exceeds the maximum allowed ({MAX_ARRAY_ELEMENTS})"),
            });
        }
        values.push(value);
    }
    Ok(values)
}

/// Builds a possibly nested array filled with `value`.
fn build_filled(value: &Datum, dimensions: &[i64]) -> Result<Datum, FuncError> {
    if dimensions.is_empty() {
        return Ok(Datum::Array(Vec::new()));
    }
    let mut total: usize = 1;
    for dimension in dimensions {
        let dimension = usize::try_from(*dimension).map_err(|_| FuncError::Overflow)?;
        total = total.checked_mul(dimension).ok_or(FuncError::Overflow)?;
        if total > MAX_ARRAY_ELEMENTS {
            return Err(FuncError::Runtime {
                sqlstate: "54000",
                message: format!(
                    "array size exceeds the maximum allowed ({MAX_ARRAY_ELEMENTS})"
                ),
            });
        }
    }
    fn build(value: &Datum, dimensions: &[i64]) -> Datum {
        match dimensions {
            [] => value.clone(),
            [count, rest @ ..] => {
                let count = usize::try_from(*count).unwrap_or(0);
                Datum::Array((0..count).map(|_| build(value, rest)).collect::<Vec<_>>())
            }
        }
    }
    Ok(build(value, dimensions))
}

/// `trim_array(array, n)`.
fn trim_array(args: &[Datum]) -> Result<Datum, FuncError> {
    let items = array_arg(args, 0)?;
    let trim = int_arg(args, 1)?;
    let len = items.len();
    let trim_usize = usize::try_from(trim).unwrap_or(usize::MAX);
    if trim < 0 || trim_usize > len {
        return Err(FuncError::Runtime {
            sqlstate: "2202E",
            message: format!("number of elements to trim must be between 0 and {len}"),
        });
    }
    Ok(Datum::Array(items[..len - trim_usize].to_vec()))
}

/// `array_reverse(array)`.
fn array_reverse(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut items = array_arg(args, 0)?.to_vec();
    items.reverse();
    Ok(Datum::Array(items))
}

/// `array_sample(array, n)`: deterministic sample taking the first `n`
/// elements.
fn array_sample(args: &[Datum]) -> Result<Datum, FuncError> {
    let items = array_arg(args, 0)?;
    let n = int_arg(args, 1)?;
    if n < 0 {
        return Err(FuncError::InvalidArgument(
            "sample size must not be negative".into(),
        ));
    }
    let n = usize::try_from(n).map_err(|_| FuncError::Overflow)?;
    if n > items.len() {
        return Err(FuncError::InvalidArgument(format!(
            "sample size {n} exceeds array length {}",
            items.len()
        )));
    }
    Ok(Datum::Array(items[..n].to_vec()))
}

/// Extracts two array arguments or reports the operator as undefined so more
/// specific operator overloads can be selected.
fn array_pair<'a>(name: &str, args: &'a [Datum]) -> Result<(&'a [Datum], &'a [Datum]), FuncError> {
    match (args.first(), args.get(1)) {
        (Some(Datum::Array(left)), Some(Datum::Array(right))) => Ok((left, right)),
        _ => Err(FuncError::UndefinedFunction {
            name: name.to_owned(),
            args: args.iter().map(Datum::type_oid).collect(),
        }),
    }
}

/// `array @> array`: contains every element of the right array.
fn array_contains(args: &[Datum]) -> Result<Datum, FuncError> {
    let (left, right) = array_pair("@>", args)?;
    Ok(Datum::Bool(right.iter().all(|needle| {
        left.iter().any(|item| array_element_eq(item, needle))
    })))
}

/// `array <@ array`: is contained by the right array.
fn array_contained(args: &[Datum]) -> Result<Datum, FuncError> {
    let (left, right) = array_pair("<@", args)?;
    Ok(Datum::Bool(left.iter().all(|needle| {
        right.iter().any(|item| array_element_eq(item, needle))
    })))
}

/// `array && array`: shares at least one element.
fn array_overlaps(args: &[Datum]) -> Result<Datum, FuncError> {
    let (left, right) = array_pair("&&", args)?;
    Ok(Datum::Bool(left.iter().any(|needle| {
        right.iter().any(|item| array_element_eq(item, needle))
    })))
}

/// Macro for named array comparison functions.
macro_rules! array_compare {
    ($name:ident, $predicate:expr) => {
        fn $name(args: &[Datum]) -> Result<Datum, FuncError> {
            let left = args.first().cloned().unwrap_or(Datum::Null);
            let right = args.get(1).cloned().unwrap_or(Datum::Null);
            let predicate: fn(std::cmp::Ordering) -> bool = $predicate;
            Ok(Datum::Bool(predicate(compare_values(&left, &right)?)))
        }
    };
}

array_compare!(array_eq, std::cmp::Ordering::is_eq);
array_compare!(array_ne, std::cmp::Ordering::is_ne);
array_compare!(array_lt, std::cmp::Ordering::is_lt);
array_compare!(array_le, std::cmp::Ordering::is_le);
array_compare!(array_gt, std::cmp::Ordering::is_gt);
array_compare!(array_ge, std::cmp::Ordering::is_ge);

/// Extracts an array argument as an owned datum.
fn array_datum(args: &[Datum], index: usize) -> Result<Datum, FuncError> {
    array_arg(args, index)?;
    Ok(args[index].clone())
}

/// `array_larger(anyarray, anyarray)`: the lexicographically larger array.
fn array_larger(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = array_datum(args, 0)?;
    let right = array_datum(args, 1)?;
    if compare_values(&left, &right)? == Ordering::Greater {
        Ok(left)
    } else {
        Ok(right)
    }
}

/// `array_smaller(anyarray, anyarray)`: the lexicographically smaller array.
fn array_smaller(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = array_datum(args, 0)?;
    let right = array_datum(args, 1)?;
    if compare_values(&left, &right)? == Ordering::Less {
        Ok(left)
    } else {
        Ok(right)
    }
}

/// `unnest(array)`: returns the whole array as one value.
///
/// The registry has no set-returning protocol, so the flattened set is
/// returned as a single array.
fn unnest(args: &[Datum]) -> Result<Datum, FuncError> {
    array_arg(args, 0)?;
    Ok(args.first().cloned().unwrap_or(Datum::Null))
}

/// `string_to_array(text, delimiter)`.
fn string_to_array(args: &[Datum]) -> Result<Datum, FuncError> {
    if args.first().is_none_or(Datum::is_null) {
        return Ok(Datum::Null);
    }
    split_text(text_arg(args, 0)?, args.get(1), None)
}

/// `string_to_array(text, delimiter, null_string)`.
fn string_to_array_null(args: &[Datum]) -> Result<Datum, FuncError> {
    if args.first().is_none_or(Datum::is_null) {
        return Ok(Datum::Null);
    }
    split_text(text_arg(args, 0)?, args.get(1), args.get(2))
}

/// Splits text into a text array.
fn split_text(
    text: &str,
    delimiter: Option<&Datum>,
    null_string: Option<&Datum>,
) -> Result<Datum, FuncError> {
    if text.is_empty() {
        return Ok(Datum::Array(Vec::new()));
    }
    let null_string = match null_string {
        None | Some(Datum::Null) => None,
        Some(Datum::Text(value)) => Some(value.as_str()),
        Some(other) => return Err(wrong_type("text", Some(other))),
    };
    let pieces: Vec<&str> = match delimiter {
        None | Some(Datum::Null) => text
            .char_indices()
            .map(|(index, character)| &text[index..index + character.len_utf8()])
            .collect(),
        Some(Datum::Text(delimiter)) if delimiter.is_empty() => vec![text],
        Some(Datum::Text(delimiter)) => text.split(delimiter.as_str()).collect(),
        Some(other) => return Err(wrong_type("text", Some(other))),
    };
    Ok(Datum::Array(
        pieces
            .into_iter()
            .map(|piece| match null_string {
                Some(null_string) if piece == null_string => Datum::Null,
                _ => Datum::Text(piece.to_owned()),
            })
            .collect(),
    ))
}

/// `array_to_string(array, delimiter)`.
fn array_to_string(args: &[Datum]) -> Result<Datum, FuncError> {
    join_array(args, None)
}

/// `array_to_string(array, delimiter, null_string)`.
fn array_to_string_null(args: &[Datum]) -> Result<Datum, FuncError> {
    join_array(args, args.get(2))
}

/// Joins array elements with a delimiter.
fn join_array(args: &[Datum], null_string: Option<&Datum>) -> Result<Datum, FuncError> {
    let items = match args.first() {
        Some(Datum::Null) | None => return Ok(Datum::Null),
        Some(Datum::Array(items)) => items,
        Some(other) => return Err(wrong_type("array", Some(other))),
    };
    let delimiter = match args.get(1) {
        Some(Datum::Null) | None => return Ok(Datum::Null),
        Some(Datum::Text(value)) => value.as_str(),
        Some(other) => return Err(wrong_type("text", Some(other))),
    };
    let null_string = match null_string {
        None | Some(Datum::Null) => None,
        Some(Datum::Text(value)) => Some(value.as_str()),
        Some(other) => return Err(wrong_type("text", Some(other))),
    };
    let mut out = String::new();
    let mut wrote = false;
    write_joined(items, delimiter, null_string, &mut out, &mut wrote);
    Ok(Datum::Text(out))
}

/// Appends array elements, recursing into nested arrays.
fn write_joined(
    items: &[Datum],
    delimiter: &str,
    null_string: Option<&str>,
    out: &mut String,
    wrote: &mut bool,
) {
    for item in items {
        match item {
            Datum::Array(inner) => write_joined(inner, delimiter, null_string, out, wrote),
            Datum::Null => {
                if let Some(null_string) = null_string {
                    if *wrote {
                        out.push_str(delimiter);
                    }
                    out.push_str(null_string);
                    *wrote = true;
                }
            }
            other => {
                if *wrote {
                    out.push_str(delimiter);
                }
                out.push_str(&other.to_string());
                *wrote = true;
            }
        }
    }
}

/// `array_positions(array, element)`.
fn array_positions(args: &[Datum]) -> Result<Datum, FuncError> {
    if args.first().is_none_or(Datum::is_null) {
        return Ok(Datum::Null);
    }
    let items = array_arg(args, 0)?;
    let target = args.get(1).cloned().unwrap_or(Datum::Null);
    let positions: Vec<Datum> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| array_search_match(item, &target))
        .map(|(index, _)| Datum::Int4(index as i32 + 1))
        .collect();
    Ok(Datum::Array(positions))
}

/// Returns the length of every dimension of a nested array.
fn dimension_lengths(items: &[Datum]) -> Vec<usize> {
    if items.is_empty() {
        return Vec::new();
    }
    let mut lengths = vec![items.len()];
    if let Some(Datum::Array(inner)) = items.first() {
        lengths.extend(dimension_lengths(inner));
    }
    lengths
}

/// `array_dims(array)`.
fn array_dims(args: &[Datum]) -> Result<Datum, FuncError> {
    let items = array_arg(args, 0)?;
    let lengths = dimension_lengths(items);
    if lengths.is_empty() {
        return Ok(Datum::Null);
    }
    let mut text = String::new();
    for length in lengths {
        text.push_str(&format!("[1:{length}]"));
    }
    Ok(Datum::Text(text))
}

/// `array_shuffle(array)`.
///
/// Deterministic stub: the array is reversed rather than shuffled, so results
/// are reproducible without a random source.
fn array_shuffle(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut items = array_arg(args, 0)?.to_vec();
    items.reverse();
    Ok(Datum::Array(items))
}

/// Extracts an optional boolean argument.
fn bool_arg(args: &[Datum], index: usize) -> Option<bool> {
    match args.get(index) {
        Some(Datum::Bool(value)) => Some(*value),
        _ => None,
    }
}

/// `array_sort(array)`.
fn array_sort(args: &[Datum]) -> Result<Datum, FuncError> {
    sort_array(args, false, false)
}

/// `array_sort(array, descending)`.
fn array_sort_descending(args: &[Datum]) -> Result<Datum, FuncError> {
    sort_array(args, bool_arg(args, 1).unwrap_or(false), false)
}

/// `array_sort(array, descending, nulls_first)`.
fn array_sort_full(args: &[Datum]) -> Result<Datum, FuncError> {
    sort_array(
        args,
        bool_arg(args, 1).unwrap_or(false),
        bool_arg(args, 2).unwrap_or(false),
    )
}

/// Sorts an array with the registry's cross-type comparison.
fn sort_array(args: &[Datum], descending: bool, nulls_first: bool) -> Result<Datum, FuncError> {
    let items = array_arg(args, 0)?;
    let mut values = items.to_vec();
    let mut failure = None;
    values.sort_by(|left, right| {
        let ordering = match (left.is_null(), right.is_null()) {
            (true, true) => Ordering::Equal,
            (true, false) => {
                if nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (false, true) => {
                if nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (false, false) => match compare_values(left, right) {
                Ok(ordering) => ordering,
                Err(error) => {
                    failure = Some(error);
                    Ordering::Equal
                }
            },
        };
        if descending && !left.is_null() && !right.is_null() {
            ordering.reverse()
        } else {
            ordering
        }
    });
    match failure {
        Some(error) => Err(error),
        None => Ok(Datum::Array(values)),
    }
}

/// `generate_subscripts(array, dimension)`.
///
/// The registry has no row protocol, so the subscripts are returned as an
/// `int4[]`.
fn generate_subscripts(args: &[Datum]) -> Result<Datum, FuncError> {
    subscripts(args, false)
}

/// `generate_subscripts(array, dimension, reverse)`.
fn generate_subscripts_reverse(args: &[Datum]) -> Result<Datum, FuncError> {
    let reverse = matches!(args.get(2), Some(Datum::Bool(true)));
    subscripts(args, reverse)
}

/// Builds the subscript array for one dimension.
fn subscripts(args: &[Datum], reverse: bool) -> Result<Datum, FuncError> {
    let items = array_arg(args, 0)?;
    let dimension = int_arg(args, 1)?;
    let length = match dimension_length(items, dimension) {
        Some(length) => length,
        None => return Ok(Datum::Array(Vec::new())),
    };
    let mut values: Vec<Datum> = (1..=length)
        .map(|index| Datum::Int4(index as i32))
        .collect();
    if reverse {
        values.reverse();
    }
    Ok(Datum::Array(values))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_array_negative_uses_pg_sqlstate_and_message() {
        let err = trim_array(&[Datum::Array(vec![Datum::Int4(1), Datum::Int4(2), Datum::Int4(3)]), Datum::Int4(-1)])
            .unwrap_err();
        match err {
            FuncError::Runtime { sqlstate, message } => {
                assert_eq!(sqlstate, "2202E");
                assert_eq!(message, "number of elements to trim must be between 0 and 3");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn trim_array_too_large_uses_pg_sqlstate_and_message() {
        let err = trim_array(&[Datum::Array(vec![Datum::Int4(1), Datum::Int4(2), Datum::Int4(3)]), Datum::Int4(4)])
            .unwrap_err();
        match err {
            FuncError::Runtime { sqlstate, message } => {
                assert_eq!(sqlstate, "2202E");
                assert_eq!(message, "number of elements to trim must be between 0 and 3");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn array_append_to_null_array_creates_singleton() {
        let result = array_append(&[Datum::Null, Datum::Int4(1)]).unwrap();
        assert_eq!(result, Datum::Array(vec![Datum::Int4(1)]));
    }

    #[test]
    fn array_prepend_to_null_array_creates_singleton() {
        let result = array_prepend(&[Datum::Int4(1), Datum::Null]).unwrap();
        assert_eq!(result, Datum::Array(vec![Datum::Int4(1)]));
    }

    #[test]
    fn array_append_null_element_to_null_array_creates_null_singleton() {
        let result = array_append(&[Datum::Null, Datum::Null]).unwrap();
        assert_eq!(result, Datum::Array(vec![Datum::Null]));
    }

    #[test]
    fn array_fill_null_dimensions_is_error() {
        let err = array_fill(&[Datum::Int4(1), Datum::Null]).unwrap_err();
        match err {
            FuncError::Runtime { sqlstate, message } => {
                assert_eq!(sqlstate, "22004");
                assert_eq!(message, "dimension array or low bound array cannot be null");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn array_fill_null_lower_bounds_is_error() {
        let err = array_fill_with_lower(&[
            Datum::Int4(1),
            Datum::Array(vec![Datum::Int4(1)]),
            Datum::Null,
        ])
        .unwrap_err();
        match err {
            FuncError::Runtime { sqlstate, message } => {
                assert_eq!(sqlstate, "22004");
                assert_eq!(message, "dimension array or low bound array cannot be null");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn array_fill_null_dimension_value_is_error() {
        let err = array_fill(&[
            Datum::Int4(1),
            Datum::Array(vec![Datum::Null]),
        ])
        .unwrap_err();
        match err {
            FuncError::Runtime { sqlstate, message } => {
                assert_eq!(sqlstate, "22004");
                assert_eq!(message, "dimension values cannot be null");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn array_fill_empty_dimensions_returns_empty_array() {
        let result = array_fill(&[Datum::Int4(1), Datum::Array(vec![])]).unwrap();
        assert_eq!(result, Datum::Array(vec![]));
    }

    #[test]
    fn array_fill_lower_bounds_length_mismatch_uses_pg_sqlstate() {
        let err = array_fill_with_lower(&[
            Datum::Int4(1),
            Datum::Array(vec![Datum::Int4(2), Datum::Int4(3)]),
            Datum::Array(vec![Datum::Int4(1)]),
        ])
        .unwrap_err();
        match err {
            FuncError::Runtime { sqlstate, message } => {
                assert_eq!(sqlstate, "2202E");
                assert_eq!(message, "wrong number of array subscripts");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }
}
