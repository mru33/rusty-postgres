//! In-memory sort with deterministic, PostgreSQL-compatible NULL ordering.
//!
//! The node buffers every input row, sorts them stably, then streams the
//! result back out. Buffering is accounted against the operator's memory
//! budget; when the budget is exhausted the query fails with
//! [`ExecError::OutOfMemory`].
//!
//! **Spill hook:** an external merge sort would replace the single in-memory
//! `Vec<BufferedRow>` with sorted runs written to a temporary file (through the
//! storage layer's temporary-file interface) and a k-way merge when the budget
//! is hit. The node boundary (`next_batch`) does not change: only the buffer
//! implementation would gain a spill-and-merge step, so this is where that
//! work belongs.

use std::cmp::Ordering;
use std::rc::Rc;

use rusty_funcs::Registry;
use rusty_planner::plan::{PlanColumn, Sort};

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::{CompiledExpr, compare_values};
use crate::memory::{MemoryAccount, row_width};
use crate::vector::Batch;
use rusty_types::datum::Datum;

/// One sort key.
struct SortKey {
    expr: CompiledExpr,
    ascending: bool,
    nulls_first: bool,
}

/// A row plus its precomputed sort key.
struct BufferedRow {
    key: Vec<Datum>,
    row: Vec<Datum>,
}

/// Buffers, sorts and streams rows.
struct SortNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    input: Box<dyn ExecNode>,
    keys: Vec<SortKey>,
    registry: Rc<Registry>,
    rows: Option<Vec<BufferedRow>>,
    position: usize,
    batch_size: usize,
    memory: MemoryAccount,
}

impl SortNode {
    /// Drains the input into the buffer and sorts it.
    fn fill(&mut self) -> Result<(), ExecError> {
        let mut rows = Vec::new();
        loop {
            let batch = match self.input.next_batch() {
                Some(Ok(batch)) => batch,
                Some(Err(error)) => return Err(error),
                None => break,
            };
            let key_vectors = self
                .keys
                .iter()
                .map(|key| key.expr.eval(&batch))
                .collect::<Result<Vec<_>, _>>()?;
            let batch_rows = batch.rows();
            let bytes: usize = batch_rows.iter().map(|row| row_width(row)).sum();
            self.memory.reserve(bytes)?;
            for (index, row) in batch_rows.into_iter().enumerate() {
                let key = key_vectors
                    .iter()
                    .map(|vector| vector.get(index).unwrap_or(Datum::Null))
                    .collect();
                rows.push(BufferedRow { key, row });
            }
        }
        let keys = &self.keys;
        let registry = Rc::clone(&self.registry);
        let mut sort_error: Option<ExecError> = None;
        rows.sort_by(|left, right| {
            if sort_error.is_some() {
                return Ordering::Equal;
            }
            match compare_keys(&registry, keys, &left.key, &right.key) {
                Ok(ordering) => ordering,
                Err(error) => {
                    sort_error = Some(error);
                    Ordering::Equal
                }
            }
        });
        if let Some(error) = sort_error {
            return Err(error);
        }
        self.rows = Some(rows);
        Ok(())
    }
}

impl ExecNode for SortNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        if self.rows.is_none() {
            if let Err(error) = self.fill() {
                return Some(Err(error));
            }
        }
        let rows = self.rows.as_ref()?;
        if self.position >= rows.len() {
            return None;
        }
        let end = self
            .position
            .saturating_add(self.batch_size)
            .min(rows.len());
        let chunk: Vec<Vec<Datum>> = rows[self.position..end]
            .iter()
            .map(|row| row.row.clone())
            .collect();
        self.position = end;
        match Batch::from_rows(&chunk, &self.types) {
            Ok(batch) => Some(Ok(batch)),
            Err(error) => Some(Err(error)),
        }
    }
}

/// Compares two key tuples, honoring direction and NULL placement.
fn compare_keys(
    registry: &Registry,
    keys: &[SortKey],
    left: &[Datum],
    right: &[Datum],
) -> Result<Ordering, ExecError> {
    for (index, key) in keys.iter().enumerate() {
        let left_value = left.get(index).unwrap_or(&Datum::Null);
        let right_value = right.get(index).unwrap_or(&Datum::Null);
        let ordering = match (left_value.is_null(), right_value.is_null()) {
            (true, true) => Ordering::Equal,
            (true, false) => {
                if key.nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (false, true) => {
                if key.nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (false, false) => {
                let ordering = compare_values(registry, left_value, right_value)?;
                if key.ascending {
                    ordering
                } else {
                    ordering.reverse()
                }
            }
        };
        if ordering != Ordering::Equal {
            return Ok(ordering);
        }
    }
    Ok(Ordering::Equal)
}

/// Compiles a [`Sort`].
pub(crate) fn compile(compiler: &Compiler, node: &Sort) -> Result<Box<dyn ExecNode>, ExecError> {
    let input = compiler.compile_plan(&node.input)?;
    let layout = compiler.layout_of(&node.input)?;
    let keys = node
        .sort_keys
        .iter()
        .map(|clause| {
            Ok(SortKey {
                expr: compiler.expr(&layout, &clause.expr)?,
                ascending: clause.ascending,
                nulls_first: clause.nulls_first,
            })
        })
        .collect::<Result<Vec<_>, ExecError>>()?;
    let types: Vec<u32> = node.schema.iter().map(|column| column.type_oid).collect();
    Ok(Box::new(SortNode {
        schema: node.schema.clone(),
        types,
        input,
        keys,
        registry: compiler.registry(),
        rows: None,
        position: 0,
        batch_size: compiler.batch_size(),
        memory: MemoryAccount::new("sort", compiler.work_mem()),
    }))
}
