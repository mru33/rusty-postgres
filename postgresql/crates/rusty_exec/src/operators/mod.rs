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
    match vector {
        Vector::Bool(values) => Ok(values
            .iter()
            .map(|value| matches!(value, Some(true)))
            .collect()),
        Vector::Null(len) => Ok(vec![false; *len]),
        Vector::Dictionary { .. } => {
            let mut mask = Vec::with_capacity(vector.len());
            for row in 0..vector.len() {
                match vector.get(row).unwrap_or(Datum::Null) {
                    Datum::Bool(value) => mask.push(value),
                    Datum::Null => mask.push(false),
                    other => {
                        return Err(ExecError::Type(format!(
                            "filter predicate must be boolean, got {}",
                            other.type_name()
                        )));
                    }
                }
            }
            Ok(mask)
        }
        _ => {
            let mut mask = Vec::with_capacity(vector.len());
            for row in 0..vector.len() {
                match vector.get(row).unwrap_or(Datum::Null) {
                    Datum::Bool(value) => mask.push(value),
                    Datum::Null => mask.push(false),
                    other => {
                        return Err(ExecError::Type(format!(
                            "filter predicate must be boolean, got {}",
                            other.type_name()
                        )));
                    }
                }
            }
            Ok(mask)
        }
    }
}
