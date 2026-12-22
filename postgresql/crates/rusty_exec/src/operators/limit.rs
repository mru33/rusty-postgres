//! `LIMIT`/`OFFSET` operator.

use rusty_planner::plan::{Limit, PlanColumn};

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::vector::Batch;

/// Skips `offset` rows and stops after `limit` rows.
struct LimitNode {
    schema: Vec<PlanColumn>,
    input: Box<dyn ExecNode>,
    remaining: Option<usize>,
    offset: usize,
    finished: bool,
}

impl ExecNode for LimitNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        while !self.finished {
            let batch = match self.input.next_batch()? {
                Ok(batch) => batch,
                Err(error) => return Some(Err(error)),
            };
            if self.offset >= batch.len() {
                self.offset -= batch.len();
                continue;
            }
            let batch = batch.slice(self.offset, batch.len() - self.offset);
            self.offset = 0;
            let take = match self.remaining {
                Some(remaining) => remaining.min(batch.len()),
                None => batch.len(),
            };
            if let Some(remaining) = &mut self.remaining {
                *remaining -= take;
                if *remaining == 0 {
                    self.finished = true;
                }
            }
            let output = batch.slice(0, take);
            if !output.is_empty() {
                return Some(Ok(output));
            }
        }
        None
    }
}

/// Compiles a [`Limit`].
pub(crate) fn compile(compiler: &Compiler, node: &Limit) -> Result<Box<dyn ExecNode>, ExecError> {
    let input = compiler.compile_plan(&node.input)?;
    let offset = usize::try_from(node.offset)
        .map_err(|_| ExecError::Plan(format!("negative OFFSET {}", node.offset)))?;
    let remaining = match node.limit {
        Some(limit) => Some(
            usize::try_from(limit)
                .map_err(|_| ExecError::Plan(format!("negative LIMIT {limit}")))?,
        ),
        None => None,
    };
    let finished = remaining == Some(0);
    Ok(Box::new(LimitNode {
        schema: node.schema.clone(),
        input,
        remaining,
        offset,
        finished,
    }))
}
