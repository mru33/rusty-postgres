//! Projection operator.

use rusty_planner::plan::{PlanColumn, Project};

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::CompiledExpr;
use crate::vector::{Batch, Vector};

/// Evaluates a target list per batch.
struct ProjectNode {
    schema: Vec<PlanColumn>,
    input: Box<dyn ExecNode>,
    expressions: Vec<CompiledExpr>,
}

impl ExecNode for ProjectNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        let mut batch = match self.input.next_batch()? {
            Ok(batch) => batch,
            Err(error) => return Some(Err(error)),
        };
        let tids = batch.take_tids();
        let row_count = batch.len();

        // Fast path: pure column references can be projected without expression eval.
        if !self.expressions.is_empty()
            && self.expressions.iter().all(|expr| expr.column_index().is_some())
        {
            let indices: Vec<usize> = self
                .expressions
                .iter()
                .map(|expr| expr.column_index().expect("checked above"))
                .collect();
            let width = batch.width();
            if let Some(&bad) = indices.iter().find(|&&index| index >= width) {
                return Some(Err(ExecError::InvalidBatch(format!(
                    "expression references column {bad} but the batch has {width} columns"
                ))));
            }
            let mut seen = vec![false; width];
            let unique = indices.iter().all(|&index| {
                if seen[index] {
                    false
                } else {
                    seen[index] = true;
                    true
                }
            });
            let columns = if unique {
                let mut source: Vec<Option<Vector>> =
                    batch.into_columns().into_iter().map(Some).collect();
                indices
                    .into_iter()
                    .map(|index| source[index].take().expect("unique checked index"))
                    .collect()
            } else {
                indices
                    .into_iter()
                    .map(|index| batch.column(index).cloned().expect("bounds checked"))
                    .collect()
            };
            return Some(match Batch::try_new_with_len(columns, row_count) {
                Ok(projected) => Ok(match tids {
                    Some(tids) => projected.with_tids(tids),
                    None => projected,
                }),
                Err(error) => Err(error),
            });
        }

        let mut columns = Vec::with_capacity(self.expressions.len());
        for expression in &self.expressions {
            match expression.eval(&batch) {
                Ok(column) => columns.push(column),
                Err(error) => return Some(Err(error)),
            }
        }
        match Batch::try_new_with_len(columns, row_count) {
            Ok(projected) => Some(Ok(match tids {
                Some(tids) => projected.with_tids(tids),
                None => projected,
            })),
            Err(error) => Some(Err(error)),
        }
    }
}

/// Compiles a [`Project`].
pub(crate) fn compile(compiler: &Compiler, node: &Project) -> Result<Box<dyn ExecNode>, ExecError> {
    let input = compiler.compile_plan(&node.input)?;
    let layout = compiler.layout_of(&node.input)?;
    let expressions = node
        .target_list
        .iter()
        .map(|target| compiler.expr(&layout, &target.expr))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Box::new(ProjectNode {
        schema: node.schema.clone(),
        input,
        expressions,
    }))
}
