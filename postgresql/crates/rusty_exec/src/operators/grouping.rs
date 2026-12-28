//! `GROUPING()` bitmask materialization for grouping sets, `ROLLUP` and
//! `CUBE`.
//!
//! Each branch of the input produces rows with only its active grouping
//! columns followed by the aggregate outputs. This node expands each branch
//! row back to the full grouping-key width, filling aggregated-away columns
//! with NULL, and appends the grouping bitmask for that branch.

use rusty_planner::plan::{GroupingPlan, Plan, PlanColumn};
use rusty_types::datum::Datum;

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::index::Tid;
use crate::vector::Batch;

/// One grouping-set branch and the mask it contributes.
struct Branch {
    input: Box<dyn ExecNode>,
    mask: u32,
}

/// Expands branch rows and appends the grouping mask.
struct GroupingNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    branches: Vec<Branch>,
    branch_index: usize,
    group_count: usize,
    aggregate_count: usize,
    output: Vec<Vec<Datum>>,
    output_tids: Vec<Tid>,
    has_tids: bool,
    batch_size: usize,
}

impl GroupingNode {
    /// Expands one branch batch into full-width rows plus the mask column.
    fn expand(&mut self, batch: Batch, mask: u32) -> Result<(), ExecError> {
        if batch.tids().is_some() {
            self.has_tids = true;
        }
        let tids = batch.tids().map(ToOwned::to_owned);
        let rows = batch.rows();
        for (row_index, row) in rows.into_iter().enumerate() {
            let mut expanded = Vec::with_capacity(self.schema.len());
            let mut values = row.into_iter();
            let absent = |index: usize| -> bool {
                let Some(shift) = self.group_count.checked_sub(1 + index) else {
                    return true;
                };
                shift < 32 && mask & (1u32 << shift) != 0
            };
            for index in 0..self.group_count {
                if absent(index) {
                    expanded.push(Datum::Null);
                } else {
                    expanded.push(values.next().unwrap_or(Datum::Null));
                }
            }
            for _ in 0..self.aggregate_count {
                expanded.push(values.next().unwrap_or(Datum::Null));
            }
            expanded.push(Datum::Int4(mask as i32));
            self.output.push(expanded);
            self.output_tids.push(
                tids.as_ref()
                    .and_then(|tids| tids.get(row_index).copied())
                    .unwrap_or(Tid::INVALID),
            );
        }
        Ok(())
    }
}

impl ExecNode for GroupingNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        loop {
            if !self.output.is_empty() {
                let take = self.batch_size.min(self.output.len());
                let rows: Vec<Vec<Datum>> = self.output.drain(..take).collect();
                let batch = match Batch::from_rows(&rows, &self.types) {
                    Ok(batch) => batch,
                    Err(error) => return Some(Err(error)),
                };
                let tids: Vec<Tid> = self.output_tids.drain(..take).collect();
                let batch = if self.has_tids {
                    batch.with_tids(tids)
                } else {
                    batch
                };
                return Some(Ok(batch));
            }
            if self.branch_index >= self.branches.len() {
                return None;
            }
            let mask = self.branches[self.branch_index].mask;
            match self.branches[self.branch_index].input.next_batch() {
                Some(Ok(batch)) => {
                    if let Err(error) = self.expand(batch, mask) {
                        return Some(Err(error));
                    }
                }
                Some(Err(error)) => return Some(Err(error)),
                None => self.branch_index += 1,
            }
        }
    }
}

/// Compiles a [`GroupingPlan`].
pub(crate) fn compile(
    compiler: &Compiler,
    node: &GroupingPlan,
) -> Result<Box<dyn ExecNode>, ExecError> {
    let branches: Vec<&Plan> = match &*node.input {
        Plan::Append(append) => append.inputs.iter().collect(),
        other => vec![other],
    };
    let mut compiled = Vec::with_capacity(branches.len());
    for (index, branch) in branches.iter().enumerate() {
        compiled.push(Branch {
            input: compiler.compile_plan(branch)?,
            mask: node.set_masks.get(index).copied().unwrap_or(0),
        });
    }
    Ok(Box::new(GroupingNode {
        schema: node.schema.clone(),
        types: node.schema.iter().map(|column| column.type_oid).collect(),
        branches: compiled,
        branch_index: 0,
        group_count: node.group_by.len(),
        aggregate_count: node.aggregates.len(),
        output: Vec::new(),
        output_tids: Vec::new(),
        has_tids: false,
        batch_size: compiler.batch_size(),
    }))
}
