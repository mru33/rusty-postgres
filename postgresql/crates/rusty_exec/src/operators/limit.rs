//! `LIMIT`/`OFFSET` operators, including `LIMIT ... WITH TIES`.

use std::cmp::Ordering;
use std::rc::Rc;

use rusty_funcs::Registry;
use rusty_planner::plan::{Limit, Plan, PlanColumn};
use rusty_planner::query::SortGroupClause;
use rusty_types::datum::Datum;

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::{CompiledExpr, compare_values};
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

/// Null-safe equality of two key tuples.
fn keys_equal(registry: &Registry, left: &[Datum], right: &[Datum]) -> Result<bool, ExecError> {
    if left.len() != right.len() {
        return Ok(false);
    }
    for (left, right) in left.iter().zip(right) {
        match (left.is_null(), right.is_null()) {
            (true, true) => {}
            (false, false) => {
                if compare_values(registry, left, right)? != Ordering::Equal {
                    return Ok(false);
                }
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}

/// Keeps the first `limit` rows plus every peer of the last kept row.
struct LimitWithTiesNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    input: Box<dyn ExecNode>,
    limit: usize,
    keys: Vec<CompiledExpr>,
    registry: Rc<Registry>,
    kept: usize,
    last_key: Option<Vec<Datum>>,
    finished: bool,
}

impl ExecNode for LimitWithTiesNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        while !self.finished {
            let batch = match self.input.next_batch()? {
                Ok(batch) => batch,
                Err(error) => return Some(Err(error)),
            };
            let key_vectors = match self
                .keys
                .iter()
                .map(|key| key.eval(&batch))
                .collect::<Result<Vec<_>, _>>()
            {
                Ok(vectors) => vectors,
                Err(error) => return Some(Err(error)),
            };
            let mut kept_rows = Vec::new();
            for row in 0..batch.len() {
                let key: Vec<Datum> = key_vectors
                    .iter()
                    .map(|vector| vector.get(row).unwrap_or(Datum::Null))
                    .collect();
                if self.kept < self.limit {
                    self.kept += 1;
                    self.last_key = Some(key);
                    kept_rows.push(batch.row(row).unwrap_or_default());
                } else {
                    let ties = match &self.last_key {
                        Some(last) => match keys_equal(&self.registry, last, &key) {
                            Ok(ties) => ties,
                            Err(error) => return Some(Err(error)),
                        },
                        None => false,
                    };
                    if ties {
                        kept_rows.push(batch.row(row).unwrap_or_default());
                    } else {
                        self.finished = true;
                        break;
                    }
                }
            }
            if !kept_rows.is_empty() {
                return Some(Batch::from_rows(&kept_rows, &self.types));
            }
        }
        None
    }
}

/// Compiles `LIMIT n WITH TIES` over a sorted input.
pub(crate) fn compile_with_ties(
    compiler: &Compiler,
    input: &Plan,
    limit: usize,
    keys: &[SortGroupClause],
) -> Result<Box<dyn ExecNode>, ExecError> {
    let compiled_input = compiler.compile_plan(input)?;
    let layout = compiler.layout_of(input)?;
    let keys = keys
        .iter()
        .map(|key| compiler.expr(&layout, &key.expr))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Box::new(LimitWithTiesNode {
        schema: input.schema().to_vec(),
        types: input
            .schema()
            .iter()
            .map(|column| column.type_oid)
            .collect(),
        input: compiled_input,
        limit,
        keys,
        registry: compiler.registry(),
        kept: 0,
        last_key: None,
        finished: limit == 0,
    }))
}
