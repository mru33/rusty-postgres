//! Sequential scan over a [`TableProvider`].

use rusty_planner::plan::{PlanColumn, SeqScan};

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::{CompiledExpr, Layout};
use crate::operators::predicate_mask;
use crate::provider::TableCursor;
use crate::vector::Batch;

/// A scan that optionally applies a pushed-down filter.
struct ScanNode {
    schema: Vec<PlanColumn>,
    cursor: Box<dyn TableCursor>,
    filter: Option<CompiledExpr>,
}

impl ExecNode for ScanNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        loop {
            match self.cursor.next_batch() {
                Ok(Some(batch)) => {
                    let filtered = match &self.filter {
                        None => batch,
                        Some(filter) => match filter.eval(&batch) {
                            Ok(predicate) => match predicate_mask(&predicate) {
                                Ok(mask) => batch.filter(&mask),
                                Err(error) => return Some(Err(error)),
                            },
                            Err(error) => return Some(Err(error)),
                        },
                    };
                    if filtered.is_empty() {
                        continue;
                    }
                    return Some(Ok(filtered));
                }
                Ok(None) => return None,
                Err(error) => return Some(Err(error)),
            }
        }
    }
}

/// Compiles a [`SeqScan`].
pub(crate) fn compile(compiler: &Compiler, node: &SeqScan) -> Result<Box<dyn ExecNode>, ExecError> {
    let provider = compiler.provider(node.relation_oid)?;
    let cursor = provider.scan(compiler.batch_size())?;
    let layout = Layout::from_scan(node.rte_index, &node.schema);
    let filter = node
        .filter
        .as_ref()
        .map(|filter| compiler.expr(&layout, filter))
        .transpose()?;
    Ok(Box::new(ScanNode {
        schema: node.schema.clone(),
        cursor,
        filter,
    }))
}
