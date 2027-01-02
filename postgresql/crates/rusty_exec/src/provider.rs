//! Storage interfaces used by the executor.
//!
//! The executor never links a particular heap or columnar store. Scans read
//! through [`TableProvider`] and modifications write through [`TableSink`].
//! [`InMemoryTable`] implements both over a shared `Vec<Vec<Datum>>` and is
//! used by the tests.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use rusty_funcs::{AggregateKind, AggregateState};
use rusty_planner::plan::PlanColumn;
use rusty_types::datum::Datum;

use crate::error::ExecError;
use crate::index::Tid;
use crate::vector::Batch;

/// A simple scalar aggregate a [`TableProvider`] can evaluate while scanning.
///
/// Column indexes are zero-based positions in the provider's row schema, the
/// same positions used by scan batches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanAggregate {
    /// `count(*)`: counts every row the scan yields, reading no columns.
    CountStar,
    /// `count(column)`: counts rows where `column` is not SQL `NULL`.
    CountColumn(usize),
    /// `sum(column)` over an integer, floating-point or numeric column.
    Sum(usize),
}

/// Creates the canonical aggregate state for each requested aggregate.
fn aggregate_states(aggregates: &[ScanAggregate]) -> Vec<AggregateState> {
    aggregates
        .iter()
        .map(|aggregate| match aggregate {
            ScanAggregate::CountStar => AggregateState::init(AggregateKind::CountStar),
            ScanAggregate::CountColumn(_) => AggregateState::init(AggregateKind::Count),
            ScanAggregate::Sum(_) => AggregateState::init(AggregateKind::Sum),
        })
        .collect()
}

/// Folds one columnar batch into the aggregate states.
fn fold_aggregate_batch(
    states: &mut [AggregateState],
    aggregates: &[ScanAggregate],
    batch: &Batch,
) -> Result<(), ExecError> {
    for (index, aggregate) in aggregates.iter().enumerate() {
        match aggregate {
            ScanAggregate::CountStar => {
                for _ in 0..batch.len() {
                    states[index].accumulate(&[]).map_err(ExecError::Function)?;
                }
            }
            ScanAggregate::CountColumn(column) | ScanAggregate::Sum(column) => {
                let vector = batch.column(*column).ok_or_else(|| {
                    ExecError::InvalidBatch(format!(
                        "aggregate references column {column} but the batch has {} columns",
                        batch.width()
                    ))
                })?;
                for row in 0..batch.len() {
                    let value = vector.get(row).unwrap_or(Datum::Null);
                    states[index]
                        .accumulate(std::slice::from_ref(&value))
                        .map_err(ExecError::Function)?;
                }
            }
        }
    }
    Ok(())
}

/// Folds one materialized row into the aggregate states.
fn fold_aggregate_row(
    states: &mut [AggregateState],
    aggregates: &[ScanAggregate],
    row: &[Datum],
) -> Result<(), ExecError> {
    for (index, aggregate) in aggregates.iter().enumerate() {
        let result = match aggregate {
            ScanAggregate::CountStar => states[index].accumulate(&[]),
            ScanAggregate::CountColumn(column) | ScanAggregate::Sum(column) => {
                let value = row.get(*column).cloned().unwrap_or(Datum::Null);
                states[index].accumulate(std::slice::from_ref(&value))
            }
        };
        result.map_err(ExecError::Function)?;
    }
    Ok(())
}

/// Finalizes every aggregate state into its result datum.
fn finalize_aggregate_states(states: Vec<AggregateState>) -> Result<Vec<Datum>, ExecError> {
    states
        .into_iter()
        .map(|state| state.finalize().map_err(ExecError::Function))
        .collect()
}

/// A cursor over the rows of a table, producing batches of a bounded size.
pub trait TableCursor: Send {
    /// Returns the next batch, or `None` when the scan is exhausted.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when the underlying storage fails or a stored row
    /// cannot be decoded.
    fn next_batch(&mut self) -> Result<Option<Batch>, ExecError>;

    /// Returns the next batch together with one opaque tuple identifier per
    /// row.
    ///
    /// Providers that can identify their tuples override this method; the
    /// default attaches [`Tid::INVALID`] to every row.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when the underlying storage fails.
    fn next_batch_with_tids(&mut self) -> Result<Option<(Batch, Vec<Tid>)>, ExecError> {
        Ok(self.next_batch()?.map(|batch| {
            let tids = vec![Tid::INVALID; batch.len()];
            (batch, tids)
        }))
    }
}

/// A source of table rows for sequential scans.
pub trait TableProvider {
    /// Returns the relation's column definitions in storage order.
    fn schema(&self) -> Vec<PlanColumn>;

    /// Starts a sequential scan.
    ///
    /// `batch_size` is the executor's target batch size; a cursor may return
    /// smaller batches.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when the scan cannot be started.
    fn scan(&self, batch_size: usize) -> Result<Box<dyn TableCursor>, ExecError>;

    /// Returns whether every scan batch contains all schema columns, in order,
    /// converted according to their declared types.
    ///
    /// Providers may opt in when their batches are built with
    /// [`Batch::from_rows`] or an equivalent conversion. The default retains
    /// all columns so an unrecognized provider's conversion errors cannot be
    /// hidden by projection.
    fn guarantees_typed_batches(&self) -> bool {
        false
    }

    /// Computes simple scalar aggregates ([`ScanAggregate`]) directly over the
    /// sequential scan, returning one finalized datum per request.
    ///
    /// The default implementation drains [`scan`](Self::scan) batches and
    /// folds them with the same aggregate state the vectorized path uses, so
    /// results are identical while skipping per-row expression and argument
    /// vector construction. Providers that store rows themselves can override
    /// this to avoid building batches (or full row vectors) for columns the
    /// aggregates never read.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when the scan, accumulation or finalization fails.
    fn scan_aggregate(
        &self,
        aggregates: &[ScanAggregate],
        batch_size: usize,
    ) -> Result<Vec<Datum>, ExecError> {
        let mut cursor = self.scan(batch_size)?;
        let mut states = aggregate_states(aggregates);
        while let Some(batch) = cursor.next_batch()? {
            fold_aggregate_batch(&mut states, aggregates, &batch)?;
        }
        finalize_aggregate_states(states)
    }

    /// Fetches heap rows by tuple location, in the given order.
    ///
    /// `None` marks a tuple that is no longer visible. Providers that do not
    /// support random access return [`ExecError::Unsupported`].
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when the heap cannot be read.
    fn fetch(&self, tids: &[Tid]) -> Result<Vec<Option<Vec<Datum>>>, ExecError> {
        let _ = tids;
        Err(ExecError::Unsupported(
            "this table provider does not support tuple fetches".into(),
        ))
    }

    /// Returns `true` when the visibility map marks every page all-visible, so
    /// an index-only scan can skip heap fetches for visibility.
    fn visibility_map_all_visible(&self) -> bool {
        false
    }
}

/// A destination for `INSERT`, `UPDATE` and `DELETE`.
///
/// Rows are always full-width relation rows in [`TableSink::schema`] order.
/// Each method returns the row(s) as the relation stored them, which is what
/// `RETURNING` evaluates against.
pub trait TableSink {
    /// Returns the relation's column definitions in storage order.
    fn schema(&self) -> Vec<PlanColumn>;

    /// Inserts full-width rows and returns the stored rows.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] on a constraint violation or storage failure.
    fn insert(&mut self, rows: &[Vec<Datum>]) -> Result<Vec<Vec<Datum>>, ExecError>;

    /// Replaces `old` with `new` and returns the stored row.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when the row does not exist or storage fails.
    fn update(&mut self, old: &[Datum], new: Vec<Datum>) -> Result<Vec<Datum>, ExecError>;

    /// Deletes `row` and returns the deleted row.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when the row does not exist or storage fails.
    fn delete(&mut self, row: &[Datum]) -> Result<Vec<Datum>, ExecError>;

    /// Replaces the tuple identified by `tid` with `new`.
    ///
    /// The default implementation falls back to locating `old` by value.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when the tuple does not exist or storage fails.
    fn update_at(
        &mut self,
        _tid: Tid,
        old: &[Datum],
        new: Vec<Datum>,
    ) -> Result<Vec<Datum>, ExecError> {
        self.update(old, new)
    }

    /// Deletes the tuple identified by `tid`.
    ///
    /// The default implementation falls back to locating `row` by value.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when the tuple does not exist or storage fails.
    fn delete_at(&mut self, _tid: Tid, row: &[Datum]) -> Result<Vec<Datum>, ExecError> {
        self.delete(row)
    }
}

/// The mutable state shared by every clone of an [`InMemoryTable`].
#[derive(Debug)]
struct TableData {
    schema: Vec<PlanColumn>,
    rows: Vec<Vec<Datum>>,
    ids: Vec<u64>,
    next_id: u64,
    fetch_count: Cell<usize>,
    all_visible: bool,
}

impl Default for TableData {
    fn default() -> Self {
        Self {
            schema: Vec::new(),
            rows: Vec::new(),
            ids: Vec::new(),
            next_id: 0,
            fetch_count: Cell::new(0),
            all_visible: true,
        }
    }
}

/// A simple in-memory table implementing both [`TableProvider`] and
/// [`TableSink`].
///
/// Clones share the same rows, so the same table can be registered as a scan
/// source and as a modification target.
#[derive(Clone, Debug, Default)]
pub struct InMemoryTable {
    inner: Rc<RefCell<TableData>>,
}

impl InMemoryTable {
    /// Creates an empty table with the given schema.
    #[must_use]
    pub fn new(schema: Vec<PlanColumn>) -> Self {
        Self {
            inner: Rc::new(RefCell::new(TableData {
                schema,
                rows: Vec::new(),
                ids: Vec::new(),
                next_id: 0,
                fetch_count: Cell::new(0),
                all_visible: true,
            })),
        }
    }

    /// Creates a table pre-filled with rows.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidBatch`] when a row's width does not match
    /// the schema.
    pub fn from_rows(schema: Vec<PlanColumn>, rows: Vec<Vec<Datum>>) -> Result<Self, ExecError> {
        let table = Self::new(schema);
        {
            let mut data = table.inner.borrow_mut();
            for (index, row) in rows.into_iter().enumerate() {
                if row.len() != data.schema.len() {
                    return Err(ExecError::InvalidBatch(format!(
                        "row {index} has {} values but the table has {} columns",
                        row.len(),
                        data.schema.len()
                    )));
                }
                let id = data.next_id;
                data.next_id = data.next_id.saturating_add(1);
                data.ids.push(id);
                data.rows.push(row);
            }
        }
        Ok(table)
    }

    /// Returns a snapshot of the stored rows.
    #[must_use]
    pub fn rows(&self) -> Vec<Vec<Datum>> {
        self.inner.borrow().rows.clone()
    }

    /// Appends one full-width row.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidBatch`] when the row width does not match
    /// the schema.
    pub fn push(&self, row: Vec<Datum>) -> Result<(), ExecError> {
        let mut data = self.inner.borrow_mut();
        if row.len() != data.schema.len() {
            return Err(ExecError::InvalidBatch(format!(
                "row has {} values but the table has {} columns",
                row.len(),
                data.schema.len()
            )));
        }
        let id = data.next_id;
        data.next_id = data.next_id.saturating_add(1);
        data.ids.push(id);
        data.rows.push(row);
        Ok(())
    }

    /// Returns how many tuples have been fetched by heap lookups.
    #[must_use]
    pub fn fetch_count(&self) -> usize {
        self.inner.borrow().fetch_count.get()
    }

    /// Resets the heap-fetch counter.
    pub fn reset_fetch_count(&self) {
        self.inner.borrow().fetch_count.set(0);
    }

    /// Sets whether the visibility map reports every page all-visible.
    pub fn set_all_visible(&self, all_visible: bool) {
        self.inner.borrow_mut().all_visible = all_visible;
    }
}

/// The cursor returned by [`InMemoryTable::scan`].
struct InMemoryCursor {
    rows: Vec<Vec<Datum>>,
    ids: Vec<u64>,
    types: Vec<u32>,
    position: usize,
    batch_size: usize,
}

impl TableCursor for InMemoryCursor {
    fn next_batch(&mut self) -> Result<Option<Batch>, ExecError> {
        Ok(self.next_batch_with_tids()?.map(|(batch, _)| batch))
    }

    fn next_batch_with_tids(&mut self) -> Result<Option<(Batch, Vec<Tid>)>, ExecError> {
        if self.position >= self.rows.len() {
            return Ok(None);
        }
        let end = self
            .position
            .saturating_add(self.batch_size.max(1))
            .min(self.rows.len());
        let batch = Batch::from_rows(&self.rows[self.position..end], &self.types)?;
        let tids = self.ids[self.position..end]
            .iter()
            .map(|id| Tid::new(*id))
            .collect();
        self.position = end;
        Ok(Some((batch, tids)))
    }
}

impl TableProvider for InMemoryTable {
    fn schema(&self) -> Vec<PlanColumn> {
        self.inner.borrow().schema.clone()
    }

    fn guarantees_typed_batches(&self) -> bool {
        true
    }

    fn scan(&self, batch_size: usize) -> Result<Box<dyn TableCursor>, ExecError> {
        let data = self.inner.borrow();
        Ok(Box::new(InMemoryCursor {
            rows: data.rows.clone(),
            ids: data.ids.clone(),
            types: data.schema.iter().map(|column| column.type_oid).collect(),
            position: 0,
            batch_size,
        }))
    }

    fn scan_aggregate(
        &self,
        aggregates: &[ScanAggregate],
        _batch_size: usize,
    ) -> Result<Vec<Datum>, ExecError> {
        let data = self.inner.borrow();
        let mut states = aggregate_states(aggregates);
        for row in &data.rows {
            fold_aggregate_row(&mut states, aggregates, row)?;
        }
        finalize_aggregate_states(states)
    }

    fn fetch(&self, tids: &[Tid]) -> Result<Vec<Option<Vec<Datum>>>, ExecError> {
        let data = self.inner.borrow();
        data.fetch_count.set(data.fetch_count.get() + tids.len());
        Ok(tids
            .iter()
            .map(|tid| {
                data.ids
                    .iter()
                    .position(|id| *id == tid.raw())
                    .and_then(|index| data.rows.get(index).cloned())
            })
            .collect())
    }

    fn visibility_map_all_visible(&self) -> bool {
        self.inner.borrow().all_visible
    }
}

impl TableSink for InMemoryTable {
    fn schema(&self) -> Vec<PlanColumn> {
        self.inner.borrow().schema.clone()
    }

    fn insert(&mut self, rows: &[Vec<Datum>]) -> Result<Vec<Vec<Datum>>, ExecError> {
        let mut data = self.inner.borrow_mut();
        let mut stored = Vec::with_capacity(rows.len());
        for row in rows {
            if row.len() != data.schema.len() {
                return Err(ExecError::InvalidBatch(format!(
                    "inserted row has {} values but the table has {} columns",
                    row.len(),
                    data.schema.len()
                )));
            }
            let id = data.next_id;
            data.next_id = data.next_id.saturating_add(1);
            data.ids.push(id);
            data.rows.push(row.clone());
            stored.push(row.clone());
        }
        Ok(stored)
    }

    fn update(&mut self, old: &[Datum], new: Vec<Datum>) -> Result<Vec<Datum>, ExecError> {
        let mut data = self.inner.borrow_mut();
        if new.len() != data.schema.len() {
            return Err(ExecError::InvalidBatch(format!(
                "updated row has {} values but the table has {} columns",
                new.len(),
                data.schema.len()
            )));
        }
        let position = data
            .rows
            .iter()
            .position(|row| row == old)
            .ok_or_else(|| ExecError::Plan("updated row does not exist".into()))?;
        data.rows[position].clone_from(&new);
        Ok(new)
    }

    fn delete(&mut self, row: &[Datum]) -> Result<Vec<Datum>, ExecError> {
        let mut data = self.inner.borrow_mut();
        let position = data
            .rows
            .iter()
            .position(|stored| stored == row)
            .ok_or_else(|| ExecError::Plan("deleted row does not exist".into()))?;
        data.ids.remove(position);
        Ok(data.rows.remove(position))
    }

    fn update_at(
        &mut self,
        tid: Tid,
        _old: &[Datum],
        new: Vec<Datum>,
    ) -> Result<Vec<Datum>, ExecError> {
        let mut data = self.inner.borrow_mut();
        if new.len() != data.schema.len() {
            return Err(ExecError::InvalidBatch(format!(
                "updated row has {} values but the table has {} columns",
                new.len(),
                data.schema.len()
            )));
        }
        let position = data
            .ids
            .iter()
            .position(|id| *id == tid.raw())
            .ok_or_else(|| ExecError::Plan("updated row does not exist".into()))?;
        data.rows[position].clone_from(&new);
        Ok(new)
    }

    fn delete_at(&mut self, tid: Tid, _row: &[Datum]) -> Result<Vec<Datum>, ExecError> {
        let mut data = self.inner.borrow_mut();
        let position = data
            .ids
            .iter()
            .position(|id| *id == tid.raw())
            .ok_or_else(|| ExecError::Plan("deleted row does not exist".into()))?;
        data.ids.remove(position);
        Ok(data.rows.remove(position))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        InMemoryTable, ScanAggregate, TableProvider, TableSink, aggregate_states,
        finalize_aggregate_states, fold_aggregate_batch,
    };
    use crate::Batch;
    use rusty_planner::plan::PlanColumn;
    use rusty_types::datum::Datum;
    use rusty_types::oid::{OID_INT4, OID_TEXT};

    fn table() -> InMemoryTable {
        InMemoryTable::from_rows(
            vec![
                PlanColumn::new("id", OID_INT4),
                PlanColumn::new("name", OID_TEXT),
            ],
            vec![
                vec![Datum::Int4(1), Datum::Text("a".into())],
                vec![Datum::Int4(2), Datum::Null],
                vec![Datum::Int4(3), Datum::Text("c".into())],
            ],
        )
        .unwrap()
    }

    #[test]
    fn scan_returns_batches_of_the_requested_size() {
        let table = table();
        let mut cursor = table.scan(2).unwrap();
        let first = cursor.next_batch().unwrap().unwrap();
        assert_eq!(first.len(), 2);
        let second = cursor.next_batch().unwrap().unwrap();
        assert_eq!(second.len(), 1);
        assert!(cursor.next_batch().unwrap().is_none());
    }

    #[test]
    fn insert_update_delete_share_state() {
        let table = table();
        let mut sink = table.clone();
        let inserted = sink
            .insert(&[vec![Datum::Int4(4), Datum::Text("d".into())]])
            .unwrap();
        assert_eq!(inserted.len(), 1);
        assert_eq!(table.rows().len(), 4);

        let old = vec![Datum::Int4(4), Datum::Text("d".into())];
        let new = vec![Datum::Int4(4), Datum::Text("changed".into())];
        let updated = sink.update(&old, new.clone()).unwrap();
        assert_eq!(updated, new);

        let deleted = sink.delete(&new).unwrap();
        assert_eq!(deleted, new);
        assert_eq!(table.rows().len(), 3);
    }

    #[test]
    fn delete_missing_row_is_an_error() {
        let table = table();
        let mut sink = table.clone();
        let error = sink.delete(&[Datum::Int4(99)]).unwrap_err();
        assert!(error.to_string().contains("does not exist"));
    }

    #[test]
    fn ragged_rows_are_rejected() {
        let error = InMemoryTable::from_rows(
            vec![PlanColumn::new("id", OID_INT4)],
            vec![vec![Datum::Int4(1), Datum::Int4(2)]],
        )
        .unwrap_err();
        assert!(error.to_string().contains("columns"));
    }

    #[test]
    fn scan_aggregate_counts_and_sums_without_batches() {
        let table = InMemoryTable::from_rows(
            vec![
                PlanColumn::new("g", OID_INT4),
                PlanColumn::new("v", OID_INT4),
            ],
            vec![
                vec![Datum::Int4(1), Datum::Int4(10)],
                vec![Datum::Int4(2), Datum::Null],
                vec![Datum::Int4(1), Datum::Int4(30)],
            ],
        )
        .unwrap();
        let results = table
            .scan_aggregate(
                &[
                    ScanAggregate::CountStar,
                    ScanAggregate::CountColumn(1),
                    ScanAggregate::Sum(1),
                ],
                1024,
            )
            .unwrap();
        assert_eq!(
            results,
            vec![Datum::Int8(3), Datum::Int8(2), Datum::Int8(40)]
        );
    }

    #[test]
    fn default_batch_fold_matches_row_semantics() {
        let batch = Batch::from_rows(
            &[
                vec![Datum::Int4(10)],
                vec![Datum::Null],
                vec![Datum::Int4(20)],
            ],
            &[OID_INT4],
        )
        .unwrap();
        let operations = [
            ScanAggregate::CountStar,
            ScanAggregate::CountColumn(0),
            ScanAggregate::Sum(0),
        ];
        let mut states = aggregate_states(&operations);
        fold_aggregate_batch(&mut states, &operations, &batch).unwrap();
        let output = finalize_aggregate_states(states).unwrap();
        assert_eq!(
            output,
            vec![Datum::Int8(3), Datum::Int8(2), Datum::Int8(30)]
        );
    }
}
