//! Per-operator memory accounting.
//!
//! Blocking operators (sort, hash join build, aggregation, distinct) buffer
//! rows. Every reservation goes through a [`rusty_mem::MemoryContext`], so the
//! operator's state is owned by a context that frees it all at once, and a
//! `work_mem`-style byte limit turns into a clean [`ExecError::OutOfMemory`]
//! instead of an allocation abort.

use std::cell::RefCell;
use std::rc::Rc;

use rusty_mem::{MemoryContext, MemoryError};
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;

use crate::error::ExecError;
use crate::metrics::NodeMetrics;
use crate::vector::{Batch, Vector};

/// A memory context plus the executor's error mapping.
#[derive(Debug)]
pub(crate) struct MemoryAccount {
    context: MemoryContext,
    metrics: Option<Rc<RefCell<NodeMetrics>>>,
}

impl MemoryAccount {
    /// Creates an account, optionally bounded by `limit` bytes.
    pub fn new(name: &str, limit: Option<usize>) -> Self {
        let context = match limit {
            Some(limit) => MemoryContext::with_limit(name, limit),
            None => MemoryContext::new(name),
        };
        Self {
            context,
            metrics: None,
        }
    }

    /// Creates an account that also records its peak in `metrics`.
    pub fn with_metrics(
        name: &str,
        limit: Option<usize>,
        metrics: Rc<RefCell<NodeMetrics>>,
    ) -> Self {
        Self {
            metrics: Some(metrics),
            ..Self::new(name, limit)
        }
    }

    /// Reserves `bytes` from the account.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::OutOfMemory`] when the reservation would cross the
    /// configured limit.
    pub fn reserve(&mut self, bytes: usize) -> Result<(), ExecError> {
        if bytes == 0 {
            return Ok(());
        }
        match self.context.alloc(bytes) {
            Ok(_) => {
                if let Some(metrics) = &self.metrics {
                    let used = self.context.total_bytes();
                    let mut metrics = metrics.borrow_mut();
                    metrics.memory_peak = metrics.memory_peak.max(used);
                }
                Ok(())
            }
            Err(MemoryError::LimitExceeded {
                requested,
                used,
                limit,
            }) => Err(ExecError::OutOfMemory {
                requested,
                used,
                limit: Some(limit),
            }),
            Err(MemoryError::OutOfMemory { requested }) => Err(ExecError::OutOfMemory {
                requested,
                used: self.used(),
                limit: self.context.limit(),
            }),
            Err(other) => Err(ExecError::Plan(format!(
                "memory accounting failed: {other}"
            ))),
        }
    }

    /// Returns the number of bytes accounted so far.
    pub fn used(&self) -> usize {
        self.context.total_bytes()
    }

    /// Releases every reservation while keeping the configured limit.
    pub fn reset(&mut self) {
        self.context.reset();
    }
}

/// Estimates the in-memory width of one datum.
pub(crate) fn datum_width(value: &Datum) -> usize {
    // 16 bytes covers the discriminant and a scalar payload; heap-backed
    // values add their buffer length plus a pointer/allocation header.
    match value {
        Datum::Null => 0,
        Datum::Text(text) | Datum::Json(text) | Datum::Jsonb(text) => text.len() + 24,
        Datum::Bytea(bytes) => bytes.len() + 24,
        Datum::Array(values) => 24 + values.iter().map(datum_width).sum::<usize>(),
        Datum::Numeric(value) => numeric_width(value),
        _ => 16,
    }
}

/// Estimates the width of a numeric value from its rendered form.
fn numeric_width(value: &Numeric) -> usize {
    value.to_string().len() + 16
}

/// Estimates the in-memory width of one row.
pub(crate) fn row_width(row: &[Datum]) -> usize {
    row.iter().map(datum_width).sum::<usize>() + 8
}

/// Estimates a batch's row storage without materializing owned `Datum`s.
pub(crate) fn batch_width(batch: &Batch) -> usize {
    batch.columns().iter().map(vector_width).sum::<usize>() + batch.len() * 8
}

/// Estimates the payload width of a vector without cloning its elements.
fn vector_width(vector: &Vector) -> usize {
    match vector {
        Vector::Null(_) => 0,
        Vector::Bool(values) => values.iter().filter(|value| value.is_some()).count() * 16,
        Vector::Int2(values) => values.iter().filter(|value| value.is_some()).count() * 16,
        Vector::Int4(values) => values.iter().filter(|value| value.is_some()).count() * 16,
        Vector::Int8(values) => values.iter().filter(|value| value.is_some()).count() * 16,
        Vector::Float4(values) => values.iter().filter(|value| value.is_some()).count() * 16,
        Vector::Float8(values) => values.iter().filter(|value| value.is_some()).count() * 16,
        Vector::Numeric(values) => values
            .iter()
            .filter_map(Option::as_ref)
            .map(numeric_width)
            .sum(),
        Vector::Text(values) => values
            .iter()
            .filter_map(Option::as_ref)
            .map(|value| value.len() + 24)
            .sum(),
        Vector::Bytes(values) => values
            .iter()
            .filter_map(Option::as_ref)
            .map(|value| value.len() + 24)
            .sum(),
        Vector::Datum(values) => values
            .iter()
            .filter_map(Option::as_ref)
            .map(datum_width)
            .sum(),
        Vector::Dictionary { codes, values } => codes
            .iter()
            .filter_map(|code| code.map(|code| vector_datum_width(values, code as usize)))
            .sum(),
    }
}

/// Estimates the width of one vector element, following dictionary codes.
fn vector_datum_width(vector: &Vector, index: usize) -> usize {
    match vector {
        Vector::Null(_) => 0,
        Vector::Bool(values) => values.get(index).is_some_and(Option::is_some) as usize * 16,
        Vector::Int2(values) => values.get(index).is_some_and(Option::is_some) as usize * 16,
        Vector::Int4(values) => values.get(index).is_some_and(Option::is_some) as usize * 16,
        Vector::Int8(values) => values.get(index).is_some_and(Option::is_some) as usize * 16,
        Vector::Float4(values) => values.get(index).is_some_and(Option::is_some) as usize * 16,
        Vector::Float8(values) => values.get(index).is_some_and(Option::is_some) as usize * 16,
        Vector::Numeric(values) => values
            .get(index)
            .and_then(Option::as_ref)
            .map_or(0, numeric_width),
        Vector::Text(values) => values
            .get(index)
            .and_then(Option::as_ref)
            .map_or(0, |value| value.len() + 24),
        Vector::Bytes(values) => values
            .get(index)
            .and_then(Option::as_ref)
            .map_or(0, |value| value.len() + 24),
        Vector::Datum(values) => values
            .get(index)
            .and_then(Option::as_ref)
            .map_or(0, datum_width),
        Vector::Dictionary { codes, values } => codes
            .get(index)
            .copied()
            .flatten()
            .map_or(0, |code| vector_datum_width(values, code as usize)),
    }
}

#[cfg(test)]
mod tests {
    use super::{MemoryAccount, batch_width, datum_width, row_width};
    use crate::error::ExecError;
    use crate::vector::{Batch, Vector};
    use rusty_types::datum::Datum;

    #[test]
    fn reserves_until_the_limit_then_fails_cleanly() {
        let mut account = MemoryAccount::new("test", Some(64));
        account.reserve(32).unwrap();
        account.reserve(32).unwrap();
        assert_eq!(account.used(), 64);
        match account.reserve(1) {
            Err(ExecError::OutOfMemory {
                requested,
                used,
                limit,
            }) => {
                assert_eq!(requested, 1);
                assert_eq!(used, 64);
                assert_eq!(limit, Some(64));
            }
            other => panic!("expected OutOfMemory, got {other:?}"),
        }
    }

    #[test]
    fn unlimited_account_accepts_reservations() {
        let mut account = MemoryAccount::new("unlimited", None);
        account.reserve(1_000).unwrap();
        assert_eq!(account.used(), 1_000);
    }

    #[test]
    fn width_estimates_grow_with_payloads() {
        assert_eq!(datum_width(&Datum::Null), 0);
        assert!(datum_width(&Datum::Text("hello".into())) > datum_width(&Datum::Int4(1)));
        assert!(row_width(&[Datum::Int4(1), Datum::Text("x".into())]) > 8);
    }

    #[test]
    fn batch_width_matches_rows_without_materializing_datums() {
        let batch = Batch::try_new_with_len(
            vec![
                Vector::Dictionary {
                    codes: vec![Some(0), None, Some(1)],
                    values: Box::new(Vector::Text(vec![
                        Some("short".into()),
                        Some("longer".into()),
                    ])),
                },
                Vector::Int4(vec![Some(7), Some(8), None]),
                Vector::Datum(vec![
                    Some(Datum::Array(vec![Datum::Text("nested".into())])),
                    None,
                    Some(Datum::Bytea(vec![0, 1])),
                ]),
            ],
            3,
        )
        .unwrap();

        let expected: usize = batch.rows().iter().map(|row| row_width(row)).sum();
        assert_eq!(batch_width(&batch), expected);
    }

    #[test]
    fn batch_width_counts_rows_with_no_columns() {
        let batch = Batch::try_new_with_len(Vec::new(), 3).unwrap();
        assert_eq!(batch_width(&batch), 24);
    }
}
