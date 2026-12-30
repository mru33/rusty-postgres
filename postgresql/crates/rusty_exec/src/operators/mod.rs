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

/// A boolean predicate mask with precomputed uniformity.
pub(crate) struct PredicateMask {
    pub bits: Vec<bool>,
    pub kept: usize,
    pub all_true: bool,
    pub all_false: bool,
}

impl PredicateMask {
    fn from_bits(bits: Vec<bool>) -> Self {
        let mut all_true = true;
        let mut all_false = true;
        let mut kept = 0usize;
        for &keep in &bits {
            all_true &= keep;
            all_false &= !keep;
            if keep {
                kept += 1;
            }
            if !all_true && !all_false {
                // keep counting kept; uniformity already decided
            }
        }
        // If we broke early above (we didn't), kept may be incomplete; recompute only when mixed.
        // Simpler: count kept in one pass.
        if !all_true && !all_false && kept != 0 {
            // kept only counted up to the break point in the old logic; but we removed break.
        }
        Self {
            bits,
            kept,
            all_true,
            all_false,
        }
    }

    fn all_false_len(len: usize) -> Self {
        Self {
            bits: vec![false; len],
            kept: 0,
            all_true: len == 0,
            all_false: true,
        }
    }
}

/// Converts a predicate result into a row mask.
///
/// SQL `NULL` is not true, so it drops the row.
pub(crate) fn predicate_mask(vector: &Vector) -> Result<Vec<bool>, ExecError> {
    Ok(predicate_mask_ex(vector)?.bits)
}

/// Converts a predicate result into a row mask with uniformity metadata.
///
/// SQL `NULL` is not true, so it drops the row.
pub(crate) fn predicate_mask_ex(vector: &Vector) -> Result<PredicateMask, ExecError> {
    match vector {
        Vector::Bool(values) => {
            let mut all_true = true;
            let mut all_false = true;
            let mut kept = 0usize;
            let mut bits = Vec::with_capacity(values.len());
            for value in values {
                let keep = matches!(value, Some(true));
                all_true &= keep;
                all_false &= !keep;
                if keep {
                    kept += 1;
                }
                bits.push(keep);
            }
            Ok(PredicateMask {
                bits,
                kept,
                all_true,
                all_false,
            })
        }
        Vector::Null(len) => Ok(PredicateMask::all_false_len(*len)),
        Vector::Dictionary { .. } => {
            let mut all_true = true;
            let mut all_false = true;
            let mut kept = 0usize;
            let mut bits = Vec::with_capacity(vector.len());
            for row in 0..vector.len() {
                let keep = match vector.get(row).unwrap_or(Datum::Null) {
                    Datum::Bool(value) => value,
                    Datum::Null => false,
                    other => {
                        return Err(ExecError::Type(format!(
                            "filter predicate must be boolean, got {}",
                            other.type_name()
                        )));
                    }
                };
                all_true &= keep;
                all_false &= !keep;
                if keep {
                    kept += 1;
                }
                bits.push(keep);
            }
            Ok(PredicateMask {
                bits,
                kept,
                all_true,
                all_false,
            })
        }
        _ => {
            let mut all_true = true;
            let mut all_false = true;
            let mut kept = 0usize;
            let mut bits = Vec::with_capacity(vector.len());
            for row in 0..vector.len() {
                let keep = match vector.get(row).unwrap_or(Datum::Null) {
                    Datum::Bool(value) => value,
                    Datum::Null => false,
                    other => {
                        return Err(ExecError::Type(format!(
                            "filter predicate must be boolean, got {}",
                            other.type_name()
                        )));
                    }
                };
                all_true &= keep;
                all_false &= !keep;
                if keep {
                    kept += 1;
                }
                bits.push(keep);
            }
            Ok(PredicateMask {
                bits,
                kept,
                all_true,
                all_false,
            })
        }
    }
}
