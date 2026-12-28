//! Physical operator implementations.

pub(crate) mod aggregate;
pub(crate) mod cte;
pub(crate) mod dml;
pub(crate) mod filter;
pub(crate) mod function_scan;
pub(crate) mod grouping;
pub(crate) mod index;
pub(crate) mod join;
pub(crate) mod limit;
pub(crate) mod lock;
pub(crate) mod misc;
pub(crate) mod project;
pub(crate) mod result;
pub(crate) mod scan;
pub(crate) mod sort;
pub(crate) mod values;
pub(crate) mod window;

use rusty_types::datum::Datum;

use crate::error::ExecError;
use crate::vector::Vector;

/// Converts a predicate result into a row mask.
///
/// SQL `NULL` is not true, so it drops the row.
pub(crate) fn predicate_mask(vector: &Vector) -> Result<Vec<bool>, ExecError> {
    (0..vector.len())
        .map(|row| match vector.get(row).unwrap_or(Datum::Null) {
            Datum::Bool(value) => Ok(value),
            Datum::Null => Ok(false),
            other => Err(ExecError::Type(format!(
                "filter predicate must be boolean, got {}",
                other.type_name()
            ))),
        })
        .collect()
}
