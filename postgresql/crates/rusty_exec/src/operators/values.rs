//! `VALUES` scan.

use rusty_planner::plan::{PlanColumn, ValuesPlan};

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::{CompiledExpr, Layout};
use crate::vector::Batch;

/// Evaluates the row expression lists in chunks.
struct ValuesNode {
    schema: Vec<PlanColumn>,
    rows: Vec<Vec<CompiledExpr>>,
    position: usize,
    batch_size: usize,
}

impl ExecNode for ValuesNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        if self.position >= self.rows.len() {
            return None;
        }
        let end = self
            .position
            .saturating_add(self.batch_size)
            .min(self.rows.len());
        let chunk = &self.rows[self.position..end];
        self.position = end;
        let types: Vec<u32> = self.schema.iter().map(|column| column.type_oid).collect();
        let mut rows = Vec::with_capacity(chunk.len());
        for expressions in chunk {
            let batch = match Batch::try_new_with_len(Vec::new(), 1) {
                Ok(batch) => batch,
                Err(error) => return Some(Err(error)),
            };
            let mut row = Vec::with_capacity(expressions.len());
            for expression in expressions {
                match expression.eval(&batch) {
                    Ok(vector) => {
                        row.push(vector.get(0).unwrap_or(rusty_types::datum::Datum::Null))
                    }
                    Err(error) => return Some(Err(error)),
                }
            }
            rows.push(row);
        }
        match Batch::from_rows(&rows, &types) {
            Ok(batch) => Some(Ok(batch)),
            Err(error) => Some(Err(error)),
        }
    }
}

/// Compiles a [`ValuesPlan`].
pub(crate) fn compile(
    compiler: &Compiler,
    node: &ValuesPlan,
) -> Result<Box<dyn ExecNode>, ExecError> {
    let layout = Layout::empty();
    let rows = node
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|expr| compiler.expr(&layout, expr))
                .collect::<Result<Vec<_>, _>>()
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Box::new(ValuesNode {
        schema: node.schema.clone(),
        rows,
        position: 0,
        batch_size: compiler.batch_size(),
    }))
}
