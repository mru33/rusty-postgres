//! The one-row `Result` node.

use rusty_planner::plan::{PlanColumn, ResultPlan};

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::{CompiledExpr, Layout};
use crate::operators::predicate_mask;
use crate::vector::Batch;

/// Produces at most one row, optionally filtered, then projects the target
/// list.
struct ResultNode {
    schema: Vec<PlanColumn>,
    one_row: bool,
    filter: Option<CompiledExpr>,
    target_list: Vec<CompiledExpr>,
    emitted: bool,
}

impl ExecNode for ResultNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        if self.emitted || !self.one_row {
            return None;
        }
        self.emitted = true;
        let batch = match Batch::try_new_with_len(Vec::new(), 1) {
            Ok(batch) => batch,
            Err(error) => return Some(Err(error)),
        };
        if let Some(filter) = &self.filter {
            let predicate = match filter.eval(&batch) {
                Ok(predicate) => predicate,
                Err(error) => return Some(Err(error)),
            };
            let mask = match predicate_mask(&predicate) {
                Ok(mask) => mask,
                Err(error) => return Some(Err(error)),
            };
            if mask.first().copied() != Some(true) {
                return None;
            }
        }
        let columns = self
            .target_list
            .iter()
            .map(|expression| expression.eval(&batch))
            .collect::<Result<Vec<_>, _>>();
        match columns.and_then(|columns| Batch::try_new_with_len(columns, 1)) {
            Ok(projected) => Some(Ok(projected)),
            Err(error) => Some(Err(error)),
        }
    }
}

/// Compiles a [`ResultPlan`].
pub(crate) fn compile(
    compiler: &Compiler,
    node: &ResultPlan,
) -> Result<Box<dyn ExecNode>, ExecError> {
    let layout = Layout::empty();
    let filter = node
        .filter
        .as_ref()
        .map(|filter| compiler.expr(&layout, filter))
        .transpose()?;
    let target_list = node
        .target_list
        .iter()
        .map(|target| compiler.expr(&layout, &target.expr))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Box::new(ResultNode {
        schema: node.schema.clone(),
        one_row: node.one_row,
        filter,
        target_list,
        emitted: false,
    }))
}
