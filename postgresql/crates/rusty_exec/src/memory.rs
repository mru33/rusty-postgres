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

#[cfg(test)]
mod tests {
    use super::{MemoryAccount, datum_width, row_width};
    use crate::error::ExecError;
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
}
