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
        let batch = match self.input.next_batch()? {
            Ok(batch) => batch,
            Err(error) => return Some(Err(error)),
        };
        let columns = self
            .expressions
            .iter()
            .map(|expression| expression.eval(&batch))
            .collect::<Result<Vec<_>, _>>();
        match columns.and_then(|columns| Batch::try_new_with_len(columns, batch.len())) {
            Ok(projected) => {
                let projected = match batch.tids() {
                    Some(tids) => projected.with_tids(tids.to_vec()),
                    None => projected,
                };
                Some(Ok(projected))
            }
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
