//! Recursive CTE execution.
//!
//! A [`RecursiveCte`] has a base term and a recursive term. The recursive term
//! scans a working table registered under [`RecursiveCte::working_table_oid`];
//! each iteration replaces that table with the previous iteration's new rows.
//! `UNION ALL` keeps duplicates, while `UNION` deduplicates against every row
//! produced so far, which also gives cycle termination. Depth and row-count
//! guards stop unbounded recursion with a clean [`ExecError`].

use std::collections::HashSet;

use rusty_catalog::Oid;
use rusty_planner::plan::{Plan, PlanColumn};
use rusty_types::datum::Datum;

use crate::error::ExecError;
use crate::exec::Executor;
use crate::expr::HashKey;
use crate::provider::InMemoryTable;
use crate::vector::Batch;

/// A recursive common table expression.
#[derive(Clone, Debug, PartialEq)]
pub struct RecursiveCte {
    /// The non-recursive term.
    pub base: Plan,
    /// The recursive term; it scans [`RecursiveCte::working_table_oid`].
    pub recursive: Plan,
    /// Relation OID the recursive term scans for the working table.
    pub working_table_oid: Oid,
    /// The CTE's output columns.
    pub schema: Vec<PlanColumn>,
    /// `true` for `UNION ALL`, `false` for `UNION` (deduplicating).
    pub union_all: bool,
    /// Maximum number of iterations.
    pub max_depth: usize,
    /// Maximum number of rows in the result.
    pub max_rows: usize,
}

impl RecursiveCte {
    /// Creates a recursive CTE with `UNION ALL` and default guards.
    #[must_use]
    pub fn new(
        base: Plan,
        recursive: Plan,
        working_table_oid: Oid,
        schema: Vec<PlanColumn>,
    ) -> Self {
        Self {
            base,
            recursive,
            working_table_oid,
            schema,
            union_all: true,
            max_depth: 1_000,
            max_rows: 1_000_000,
        }
    }

    /// Chooses `UNION ALL` (`true`) or deduplicating `UNION` (`false`).
    #[must_use]
    pub fn with_union_all(mut self, union_all: bool) -> Self {
        self.union_all = union_all;
        self
    }

    /// Sets the depth and row-count guards.
    #[must_use]
    pub fn with_limits(mut self, max_depth: usize, max_rows: usize) -> Self {
        self.max_depth = max_depth;
        self.max_rows = max_rows;
        self
    }
}

/// Drains one plan into rows.
fn drain(executor: &Executor, plan: &Plan) -> Result<Vec<Vec<Datum>>, ExecError> {
    let mut rows = Vec::new();
    for batch in executor.execute(plan)? {
        rows.extend(batch.rows());
    }
    Ok(rows)
}

/// Fails when the result exceeds the row-count guard.
fn check_rows(len: usize, max_rows: usize) -> Result<(), ExecError> {
    if len > max_rows {
        Err(ExecError::Plan(format!(
            "recursive CTE exceeded maximum row count {max_rows}"
        )))
    } else {
        Ok(())
    }
}

/// Runs a recursive CTE and returns its rows as batches.
pub(crate) fn execute(executor: &Executor, cte: &RecursiveCte) -> Result<Vec<Batch>, ExecError> {
    let batch_size = executor.config().batch_size.max(1);
    let mut seen: HashSet<Vec<HashKey>> = HashSet::new();
    let mut result: Vec<Vec<Datum>> = Vec::new();

    let mut working = Vec::new();
    for row in drain(executor, &cte.base)? {
        if cte.union_all || seen.insert(HashKey::from_row(&row)) {
            working.push(row);
        }
    }
    result.extend(working.iter().cloned());
    check_rows(result.len(), cte.max_rows)?;

    let mut depth = 0;
    while !working.is_empty() {
        if depth >= cte.max_depth {
            return Err(ExecError::Plan(format!(
                "recursive CTE exceeded maximum depth {}",
                cte.max_depth
            )));
        }
        depth += 1;
        let table = InMemoryTable::from_rows(cte.schema.clone(), working.clone())?;
        let forked = executor.fork_with_provider(cte.working_table_oid, table);
        let mut next = Vec::new();
        for row in drain(&forked, &cte.recursive)? {
            if cte.union_all || seen.insert(HashKey::from_row(&row)) {
                next.push(row);
            }
        }
        if next.is_empty() {
            break;
        }
        result.extend(next.iter().cloned());
        check_rows(result.len(), cte.max_rows)?;
        working = next;
    }

    let types: Vec<u32> = cte.schema.iter().map(|column| column.type_oid).collect();
    result
        .chunks(batch_size)
        .map(|chunk| Batch::from_rows(chunk, &types))
        .collect()
}
