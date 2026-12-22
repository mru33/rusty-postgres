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
//!
//! [`Aggregator`] is the reusable core: the pull [`AggregateNode`] feeds it from
//! an [`ExecNode`], and the push [`crate::push::AggregateSink`] feeds it from a
//! pipeline. Both paths share the same accumulation and finalization code and
//! the same `work_mem` accounting; the hash table cannot spill, so exceeding
//! the budget returns [`ExecError::OutOfMemory`].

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

/// Reusable hash-aggregation core.
pub(crate) struct Aggregator {
    group_expressions: Vec<CompiledExpr>,
    aggregates: Vec<CompiledAggregate>,
    no_group: bool,
    groups: Vec<GroupState>,
    index: HashMap<Vec<HashKey>, usize>,
    memory: MemoryAccount,
    finished: bool,
}

impl Aggregator {
    /// Creates an aggregator over compiled grouping and aggregate expressions.
    pub fn new(
        group_expressions: Vec<CompiledExpr>,
        aggregates: Vec<CompiledAggregate>,
        no_group: bool,
        memory: MemoryAccount,
    ) -> Self {
        Self {
            group_expressions,
            aggregates,
            no_group,
            groups: Vec::new(),
            index: HashMap::new(),
            memory,
            finished: false,
        }
    }

    /// Folds one batch into the groups.
    pub fn push_batch(&mut self, batch: &Batch) -> Result<(), ExecError> {
        if self.finished {
            return Err(ExecError::Plan(
                "aggregate received a batch after finishing".into(),
            ));
        }
        let group_vectors = self
            .group_expressions
            .iter()
            .map(|expression| expression.eval(batch))
            .collect::<Result<Vec<_>, _>>()?;
        let argument_vectors = self
            .aggregates
            .iter()
            .map(|aggregate| {
                aggregate
                    .args
                    .iter()
                    .map(|arg| arg.eval(batch))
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
                    .map(|filter| filter.eval(batch))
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
        Ok(())
    }

    /// Finalizes every group and returns the result rows.
    pub fn finish(&mut self) -> Result<Vec<Vec<Datum>>, ExecError> {
        if self.finished {
            return Ok(Vec::new());
        }
        self.finished = true;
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

        let mut output = Vec::with_capacity(self.groups.len());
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
            output.push(row);
        }
        Ok(output)
    }
}

/// Consumes its input into groups, then emits one row per group.
struct AggregateNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    input: Box<dyn ExecNode>,
    aggregator: Aggregator,
    output: Option<Vec<Vec<Datum>>>,
    position: usize,
    batch_size: usize,
}

impl ExecNode for AggregateNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        if self.output.is_none() {
            loop {
                match self.input.next_batch() {
                    Some(Ok(batch)) => {
                        if let Err(error) = self.aggregator.push_batch(&batch) {
                            return Some(Err(error));
                        }
                    }
                    Some(Err(error)) => return Some(Err(error)),
                    None => break,
                }
            }
            match self.aggregator.finish() {
                Ok(rows) => self.output = Some(rows),
                Err(error) => return Some(Err(error)),
            }
        }
        let rows = self.output.as_ref()?;
        if self.position >= rows.len() {
            return None;
        }
        let end = self
            .position
            .saturating_add(self.batch_size)
            .min(rows.len());
        let chunk = &rows[self.position..end];
        self.position = end;
        let columns = self
            .types
            .iter()
            .enumerate()
            .map(|(column, type_oid)| {
                let values: Vec<Datum> = chunk.iter().map(|row| row[column].clone()).collect();
                Vector::try_from_datums(&values, *type_oid)
            })
            .collect::<Result<Vec<_>, _>>();
        match columns.and_then(|columns| Batch::try_new_with_len(columns, chunk.len())) {
            Ok(batch) => Some(Ok(batch)),
            Err(error) => Some(Err(error)),
        }
    }
}

/// Compiles a [`HashAggregate`] into a pull node.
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
    let aggregates = compiler.aggregates(&node.aggregates, &layout)?;
    Ok(Box::new(AggregateNode {
        schema: node.schema.clone(),
        types: node.schema.iter().map(|column| column.type_oid).collect(),
        input,
        aggregator: Aggregator::new(
            group_expressions,
            aggregates,
            node.group_by.is_empty(),
            MemoryAccount::new("hash aggregate", compiler.work_mem()),
        ),
        output: None,
        position: 0,
        batch_size: compiler.batch_size(),
    }))
}
