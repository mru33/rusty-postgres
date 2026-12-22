//! Hash aggregation, including `GROUP BY`, `DISTINCT` and scalar aggregates.
//!
//! Groups are keyed by the canonical [`HashKey`] of every grouping expression.
//! Each group owns one [`AggregateState`] per aggregate call, initialized,
//! accumulated and finalized through [`rusty_funcs`]. `DISTINCT` aggregates
//! additionally remember the argument keys they have already seen.
//!
//! A scalar aggregate over an empty input still produces one row
//! (`count(*) = 0`, `sum = NULL`), matching PostgreSQL. Grouped aggregation
//! over empty input produces no rows.

use std::collections::{HashMap, HashSet};

use rusty_funcs::{AggregateState, cast};
use rusty_planner::plan::{HashAggregate, PlanColumn};
use rusty_types::datum::Datum;
use rusty_types::oid::OID_INVALID;

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::{CompiledAggregate, CompiledExpr, HashKey};
use crate::memory::{MemoryAccount, datum_width};
use crate::vector::{Batch, Vector};

/// One aggregate's state inside a group.
struct AggregateSlot {
    state: AggregateState,
    seen: Option<HashSet<Vec<HashKey>>>,
}

/// The accumulated state of one group.
struct GroupState {
    values: Vec<Datum>,
    aggregates: Vec<AggregateSlot>,
}

/// Consumes its input into groups, then emits one row per group.
struct AggregateNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    input: Box<dyn ExecNode>,
    group_expressions: Vec<CompiledExpr>,
    aggregates: Vec<CompiledAggregate>,
    no_group: bool,
    groups: Vec<GroupState>,
    index: HashMap<Vec<HashKey>, usize>,
    drained: bool,
    output: Vec<Vec<Datum>>,
    position: usize,
    batch_size: usize,
    memory: MemoryAccount,
}

impl AggregateNode {
    /// Drains the input and finalizes every group.
    fn consume(&mut self) -> Result<(), ExecError> {
        loop {
            let batch = match self.input.next_batch() {
                Some(Ok(batch)) => batch,
                Some(Err(error)) => return Err(error),
                None => break,
            };
            let group_vectors = self
                .group_expressions
                .iter()
                .map(|expression| expression.eval(&batch))
                .collect::<Result<Vec<_>, _>>()?;
            let argument_vectors = self
                .aggregates
                .iter()
                .map(|aggregate| {
                    aggregate
                        .args
                        .iter()
                        .map(|arg| arg.eval(&batch))
                        .collect::<Result<Vec<_>, _>>()
                })
                .collect::<Result<Vec<_>, _>>()?;
            let filter_vectors = self
                .aggregates
                .iter()
                .map(|aggregate| {
                    aggregate
                        .filter
                        .as_ref()
                        .map(|filter| filter.eval(&batch))
                        .transpose()
                })
                .collect::<Result<Vec<_>, _>>()?;

            for row in 0..batch.len() {
                let key: Vec<HashKey> = group_vectors
                    .iter()
                    .map(|vector| HashKey::from_datum(&vector.get(row).unwrap_or(Datum::Null)))
                    .collect();
                let existing = self.index.get(&key).copied();
                let group = match existing {
                    Some(group) => group,
                    None => {
                        let values: Vec<Datum> = group_vectors
                            .iter()
                            .map(|vector| vector.get(row).unwrap_or(Datum::Null))
                            .collect();
                        let bytes: usize = values.iter().map(datum_width).sum::<usize>() + 64;
                        self.memory.reserve(bytes)?;
                        let aggregates = self
                            .aggregates
                            .iter()
                            .map(|aggregate| AggregateSlot {
                                state: AggregateState::init(aggregate.kind),
                                seen: aggregate.distinct.then(HashSet::new),
                            })
                            .collect();
                        self.groups.push(GroupState { values, aggregates });
                        let group = self.groups.len() - 1;
                        self.index.insert(key, group);
                        group
                    }
                };

                for aggregate_index in 0..self.aggregates.len() {
                    if let Some(filter) = &filter_vectors[aggregate_index] {
                        match filter.get(row).unwrap_or(Datum::Null) {
                            Datum::Bool(true) => {}
                            _ => continue,
                        }
                    }
                    let args: Vec<Datum> = argument_vectors[aggregate_index]
                        .iter()
                        .map(|vector| vector.get(row).unwrap_or(Datum::Null))
                        .collect();
                    let slot = &mut self.groups[group].aggregates[aggregate_index];
                    if let Some(seen) = &mut slot.seen {
                        if !seen.insert(HashKey::from_row(&args)) {
                            continue;
                        }
                    }
                    slot.state.accumulate(&args).map_err(ExecError::Function)?;
                }
            }
        }

        if self.no_group && self.groups.is_empty() {
            let aggregates = self
                .aggregates
                .iter()
                .map(|aggregate| AggregateSlot {
                    state: AggregateState::init(aggregate.kind),
                    seen: None,
                })
                .collect();
            self.groups.push(GroupState {
                values: Vec::new(),
                aggregates,
            });
        }

        for group in std::mem::take(&mut self.groups) {
            let mut row = group.values;
            for (slot, aggregate) in group.aggregates.into_iter().zip(&self.aggregates) {
                let mut value = slot.state.finalize().map_err(ExecError::Function)?;
                if !value.is_null()
                    && aggregate.result_type != OID_INVALID
                    && value.type_oid() != aggregate.result_type
                {
                    value = cast(&value, aggregate.result_type).map_err(ExecError::Function)?;
                }
                row.push(value);
            }
            self.output.push(row);
        }
        Ok(())
    }
}

impl ExecNode for AggregateNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        if !self.drained {
            self.drained = true;
            if let Err(error) = self.consume() {
                return Some(Err(error));
            }
        }
        if self.position >= self.output.len() {
            return None;
        }
        let end = self
            .position
            .saturating_add(self.batch_size)
            .min(self.output.len());
        let rows = &self.output[self.position..end];
        self.position = end;
        let columns = self
            .types
            .iter()
            .enumerate()
            .map(|(column, type_oid)| {
                let values: Vec<Datum> = rows.iter().map(|row| row[column].clone()).collect();
                Vector::try_from_datums(&values, *type_oid)
            })
            .collect::<Result<Vec<_>, _>>();
        match columns.and_then(|columns| Batch::try_new_with_len(columns, rows.len())) {
            Ok(batch) => Some(Ok(batch)),
            Err(error) => Some(Err(error)),
        }
    }
}

/// Compiles a [`HashAggregate`].
pub(crate) fn compile(
    compiler: &Compiler,
    node: &HashAggregate,
) -> Result<Box<dyn ExecNode>, ExecError> {
    let input = compiler.compile_plan(&node.input)?;
    let layout = compiler.layout_of(&node.input)?;
    let group_expressions = node
        .group_by
        .iter()
        .map(|expression| compiler.expr(&layout, expression))
        .collect::<Result<Vec<_>, _>>()?;
    let aggregates = node
        .aggregates
        .iter()
        .map(|aggregate| match aggregate {
            rusty_planner::query::Expr::Aggregate(aggregate) => {
                compiler.aggregate(&layout, aggregate)
            }
            other => Err(ExecError::Plan(format!(
                "HashAggregate expected an aggregate, got {}",
                other_label(other)
            ))),
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Box::new(AggregateNode {
        schema: node.schema.clone(),
        types: node.schema.iter().map(|column| column.type_oid).collect(),
        input,
        group_expressions,
        aggregates,
        no_group: node.group_by.is_empty(),
        groups: Vec::new(),
        index: HashMap::new(),
        drained: false,
        output: Vec::new(),
        position: 0,
        batch_size: compiler.batch_size(),
        memory: MemoryAccount::new("hash aggregate", compiler.work_mem()),
    }))
}

/// A short label for an expression in error messages.
fn other_label(expr: &rusty_planner::query::Expr) -> String {
    format!("{:?}", expr.expr_type())
}
