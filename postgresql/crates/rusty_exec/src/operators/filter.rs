//! Filter operator.

use rusty_planner::plan::{Filter, PlanColumn};

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::CompiledExpr;
use crate::operators::predicate_mask_ex;
use crate::vector::Batch;

/// Drops rows whose predicate is not true.
struct FilterNode {
    schema: Vec<PlanColumn>,
    input: Box<dyn ExecNode>,
    predicate: CompiledExpr,
    batch_size: usize,
}

impl ExecNode for FilterNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        let mut pending: Option<Batch> = None;
        loop {
            let batch = match self.input.next_batch() {
                Some(Ok(batch)) => batch,
                Some(Err(error)) => return Some(Err(error)),
                None => return pending.map(Ok),
            };
            let predicate = match self.predicate.eval_ref(&batch) {
                Ok(predicate) => predicate,
                Err(error) => return Some(Err(error)),
            };
            let mask = match predicate_mask_ex(&predicate) {
                Ok(mask) => mask,
                Err(error) => return Some(Err(error)),
            };
            // Fast path: keep the original batch when every row matches.
            if mask.all_true {
                if let Some(mut existing) = pending {
                    if let Err(error) = existing.append(batch) {
                        return Some(Err(error));
                    }
                    return Some(Ok(existing));
                }
                return Some(Ok(batch));
            }
            if mask.all_false {
                continue;
            }
            let filtered = batch.filter_with_kept(&mask.bits, mask.kept);
            if filtered.is_empty() {
                continue;
            }
            match &mut pending {
                Some(existing) => {
                    if let Err(error) = existing.append(filtered) {
                        return Some(Err(error));
                    }
                }
                None => pending = Some(filtered),
            }
            if pending.as_ref().is_some_and(|batch| batch.len() >= self.batch_size) {
                return Some(Ok(pending.take().expect("pending batch")));
            }
        }
    }
}

/// Compiles a [`Filter`].
pub(crate) fn compile(compiler: &Compiler, node: &Filter) -> Result<Box<dyn ExecNode>, ExecError> {
    let input = compiler.compile_plan(&node.input)?;
    let layout = compiler.layout_of(&node.input)?;
    let predicate = compiler.expr(&layout, &node.predicate)?;
    Ok(Box::new(FilterNode {
        schema: node.schema.clone(),
        input,
        predicate,
        batch_size: compiler.batch_size(),
    }))
}
