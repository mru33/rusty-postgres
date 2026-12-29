//! Projection operator.

use rusty_planner::plan::{PlanColumn, Project};

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::CompiledExpr;
use crate::vector::Batch;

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
