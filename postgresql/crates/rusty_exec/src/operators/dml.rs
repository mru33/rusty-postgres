//! `INSERT`, `UPDATE` and `DELETE` through a [`TableSink`], with `RETURNING`.
//!
//! Rows are always materialized as full-width relation rows before reaching
//! the sink. `RETURNING` expressions are evaluated against the rows the sink
//! reports as stored (inserted, updated or deleted), using the target
//! relation's layout.
//!
//! `DEFAULT` in an assignment is currently written as SQL `NULL`: the
//! executor has no column-default catalog interface yet.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use rusty_funcs::cast;
use rusty_planner::plan::{DeletePlan, InsertPlan, PlanColumn, UpdatePlan};
use rusty_planner::query::{Expr, TargetEntry};
use rusty_types::datum::Datum;
use rusty_types::oid::OID_INVALID;

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::{CompiledExpr, Layout};
use crate::provider::TableSink;
use crate::vector::Batch;

/// Builds the output schema of a `RETURNING` list.
fn returning_schema(entries: &[TargetEntry]) -> Vec<PlanColumn> {
    entries
        .iter()
        .map(|entry| PlanColumn::new(entry.name.clone(), entry.type_oid()))
        .collect()
}

/// Casts every non-null value to its target column type.
fn cast_row(row: &[Datum], schema: &[PlanColumn]) -> Result<Vec<Datum>, ExecError> {
    row.iter()
        .zip(schema)
        .map(|(value, column)| {
            if value.is_null()
                || column.type_oid == OID_INVALID
                || value.type_oid() == column.type_oid
            {
                Ok(value.clone())
            } else {
                cast(value, column.type_oid).map_err(ExecError::Function)
            }
        })
        .collect()
}

/// Projects `RETURNING` expressions over stored rows, chunked to the target
/// batch size.
fn project_returning(
    expressions: &[CompiledExpr],
    rows: &[Vec<Datum>],
    input_types: &[u32],
    batch_size: usize,
) -> Result<Vec<Batch>, ExecError> {
    let mut batches = Vec::new();
    for chunk in rows.chunks(batch_size.max(1)) {
        let input = Batch::from_rows(chunk, input_types)?;
        let columns = expressions
            .iter()
            .map(|expression| expression.eval(&input))
            .collect::<Result<Vec<_>, _>>()?;
        batches.push(Batch::try_new_with_len(columns, chunk.len())?);
    }
    Ok(batches)
}

/// Pulls one source batch at a time through a sink.
struct InsertNode {
    schema: Vec<PlanColumn>,
    source: Box<dyn ExecNode>,
    sink: Rc<RefCell<dyn TableSink>>,
    sink_schema: Vec<PlanColumn>,
    sink_types: Vec<u32>,
    targets: Vec<usize>,
    returning: Vec<CompiledExpr>,
    pending: VecDeque<Batch>,
    finished: bool,
    batch_size: usize,
}

impl InsertNode {
    /// Inserts one source batch.
    fn apply(&mut self, batch: Batch) -> Result<Vec<Batch>, ExecError> {
        let mut rows = Vec::with_capacity(batch.len());
        for row in batch.rows() {
            let mut full = vec![Datum::Null; self.sink_schema.len()];
            for (source, target) in self.targets.iter().enumerate() {
                full[*target] = row.get(source).cloned().unwrap_or(Datum::Null);
            }
            rows.push(cast_row(&full, &self.sink_schema)?);
        }
        let stored = self.sink.borrow_mut().insert(&rows)?;
        if self.returning.is_empty() {
            return Ok(Vec::new());
        }
        project_returning(&self.returning, &stored, &self.sink_types, self.batch_size)
    }
}

impl ExecNode for InsertNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        loop {
            if let Some(batch) = self.pending.pop_front() {
                return Some(Ok(batch));
            }
            if self.finished {
                return None;
            }
            match self.source.next_batch() {
                None => {
                    self.finished = true;
                    return None;
                }
                Some(Err(error)) => {
                    self.finished = true;
                    return Some(Err(error));
                }
                Some(Ok(batch)) => match self.apply(batch) {
                    Ok(batches) => self.pending.extend(batches),
                    Err(error) => {
                        self.finished = true;
                        return Some(Err(error));
                    }
                },
            }
        }
    }
}

/// Pulls target rows through a sink, replacing assigned columns.
struct UpdateNode {
    schema: Vec<PlanColumn>,
    input: Box<dyn ExecNode>,
    sink: Rc<RefCell<dyn TableSink>>,
    sink_schema: Vec<PlanColumn>,
    sink_types: Vec<u32>,
    target_indices: Vec<usize>,
    assignments: Vec<(usize, Option<CompiledExpr>)>,
    returning: Vec<CompiledExpr>,
    pending: VecDeque<Batch>,
    finished: bool,
    batch_size: usize,
}

impl UpdateNode {
    /// Updates one input batch.
    fn apply(&mut self, batch: Batch) -> Result<Vec<Batch>, ExecError> {
        let assignment_vectors = self
            .assignments
            .iter()
            .map(|(_, expression)| {
                expression
                    .as_ref()
                    .map(|expression| expression.eval(&batch))
                    .transpose()
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut stored_rows = Vec::with_capacity(batch.len());
        for row in 0..batch.len() {
            let input_row = batch.row(row).unwrap_or_default();
            let old: Vec<Datum> = self
                .target_indices
                .iter()
                .map(|index| input_row.get(*index).cloned().unwrap_or(Datum::Null))
                .collect();
            let mut new = old.clone();
            for ((column, _), vector) in self.assignments.iter().zip(&assignment_vectors) {
                new[*column] = vector
                    .as_ref()
                    .map(|vector| vector.get(row).unwrap_or(Datum::Null))
                    .unwrap_or(Datum::Null);
            }
            let new = cast_row(&new, &self.sink_schema)?;
            stored_rows.push(self.sink.borrow_mut().update(&old, new)?);
        }
        if self.returning.is_empty() {
            return Ok(Vec::new());
        }
        project_returning(
            &self.returning,
            &stored_rows,
            &self.sink_types,
            self.batch_size,
        )
    }
}

impl ExecNode for UpdateNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        loop {
            if let Some(batch) = self.pending.pop_front() {
                return Some(Ok(batch));
            }
            if self.finished {
                return None;
            }
            match self.input.next_batch() {
                None => {
                    self.finished = true;
                    return None;
                }
                Some(Err(error)) => {
                    self.finished = true;
                    return Some(Err(error));
                }
                Some(Ok(batch)) => match self.apply(batch) {
                    Ok(batches) => self.pending.extend(batches),
                    Err(error) => {
                        self.finished = true;
                        return Some(Err(error));
                    }
                },
            }
        }
    }
}

/// Pulls target rows through a sink and deletes them.
struct DeleteNode {
    schema: Vec<PlanColumn>,
    input: Box<dyn ExecNode>,
    sink: Rc<RefCell<dyn TableSink>>,
    sink_types: Vec<u32>,
    target_indices: Vec<usize>,
    returning: Vec<CompiledExpr>,
    pending: VecDeque<Batch>,
    finished: bool,
    batch_size: usize,
}

impl DeleteNode {
    /// Deletes one input batch.
    fn apply(&mut self, batch: Batch) -> Result<Vec<Batch>, ExecError> {
        let mut deleted_rows = Vec::with_capacity(batch.len());
        for row in 0..batch.len() {
            let input_row = batch.row(row).unwrap_or_default();
            let target: Vec<Datum> = self
                .target_indices
                .iter()
                .map(|index| input_row.get(*index).cloned().unwrap_or(Datum::Null))
                .collect();
            deleted_rows.push(self.sink.borrow_mut().delete(&target)?);
        }
        if self.returning.is_empty() {
            return Ok(Vec::new());
        }
        project_returning(
            &self.returning,
            &deleted_rows,
            &self.sink_types,
            self.batch_size,
        )
    }
}

impl ExecNode for DeleteNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        loop {
            if let Some(batch) = self.pending.pop_front() {
                return Some(Ok(batch));
            }
            if self.finished {
                return None;
            }
            match self.input.next_batch() {
                None => {
                    self.finished = true;
                    return None;
                }
                Some(Err(error)) => {
                    self.finished = true;
                    return Some(Err(error));
                }
                Some(Ok(batch)) => match self.apply(batch) {
                    Ok(batches) => self.pending.extend(batches),
                    Err(error) => {
                        self.finished = true;
                        return Some(Err(error));
                    }
                },
            }
        }
    }
}

/// Returns the sink's schema without keeping the borrow alive.
fn sink_schema(sink: &Rc<RefCell<dyn TableSink>>) -> Vec<PlanColumn> {
    sink.borrow().schema()
}

/// Maps the target relation's columns to positions in the input row.
fn target_indices(sink_schema: &[PlanColumn], layout: &Layout) -> Result<Vec<usize>, ExecError> {
    sink_schema
        .iter()
        .enumerate()
        .map(|(index, column)| {
            let attnum = i16::try_from(index + 1).unwrap_or(i16::MAX);
            layout.index_for(1, attnum, &column.name).ok_or_else(|| {
                ExecError::Plan(format!(
                    "target column {} is not available from the input",
                    column.name
                ))
            })
        })
        .collect()
}

/// Compiles an [`InsertPlan`].
pub(crate) fn compile_insert(
    compiler: &Compiler,
    node: &InsertPlan,
) -> Result<Box<dyn ExecNode>, ExecError> {
    let source = compiler.compile_plan(&node.source)?;
    let sink = compiler.sink(node.relation_oid)?;
    let schema = sink_schema(&sink);
    let targets = node
        .columns
        .iter()
        .map(|column| {
            schema
                .iter()
                .position(|candidate| candidate.name == column.name)
                .ok_or_else(|| {
                    ExecError::Plan(format!(
                        "insert target column {} does not exist",
                        column.name
                    ))
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let returning_layout = Layout::from_relation(&schema);
    let returning = node
        .returning
        .iter()
        .map(|entry| compiler.expr(&returning_layout, &entry.expr))
        .collect::<Result<Vec<_>, _>>()?;
    let sink_types = schema.iter().map(|column| column.type_oid).collect();
    Ok(Box::new(InsertNode {
        schema: returning_schema(&node.returning),
        source,
        sink,
        sink_schema: schema,
        sink_types,
        targets,
        returning,
        pending: VecDeque::new(),
        finished: false,
        batch_size: compiler.batch_size(),
    }))
}

/// Compiles an [`UpdatePlan`].
pub(crate) fn compile_update(
    compiler: &Compiler,
    node: &UpdatePlan,
) -> Result<Box<dyn ExecNode>, ExecError> {
    let input = compiler.compile_plan(&node.input)?;
    let input_layout = compiler.layout_of(&node.input)?;
    let sink = compiler.sink(node.relation_oid)?;
    let schema = sink_schema(&sink);
    let indices = target_indices(&schema, &input_layout)?;
    let assignments = node
        .assignments
        .iter()
        .map(|assignment| {
            let column = usize::try_from(assignment.column.attnum)
                .ok()
                .and_then(|attnum| attnum.checked_sub(1))
                .filter(|index| *index < schema.len())
                .or_else(|| {
                    schema
                        .iter()
                        .position(|candidate| candidate.name == assignment.column.name)
                })
                .ok_or_else(|| {
                    ExecError::Plan(format!(
                        "update target column {} does not exist",
                        assignment.column.name
                    ))
                })?;
            let expression = match &assignment.value {
                Expr::Default => None,
                other => Some(compiler.expr(&input_layout, other)?),
            };
            Ok((column, expression))
        })
        .collect::<Result<Vec<_>, ExecError>>()?;
    let returning_layout = Layout::from_relation(&schema);
    let returning = node
        .returning
        .iter()
        .map(|entry| compiler.expr(&returning_layout, &entry.expr))
        .collect::<Result<Vec<_>, _>>()?;
    let sink_types = schema.iter().map(|column| column.type_oid).collect();
    Ok(Box::new(UpdateNode {
        schema: returning_schema(&node.returning),
        input,
        sink,
        sink_schema: schema,
        sink_types,
        target_indices: indices,
        assignments,
        returning,
        pending: VecDeque::new(),
        finished: false,
        batch_size: compiler.batch_size(),
    }))
}

/// Compiles a [`DeletePlan`].
pub(crate) fn compile_delete(
    compiler: &Compiler,
    node: &DeletePlan,
) -> Result<Box<dyn ExecNode>, ExecError> {
    let input = compiler.compile_plan(&node.input)?;
    let input_layout = compiler.layout_of(&node.input)?;
    let sink = compiler.sink(node.relation_oid)?;
    let schema = sink_schema(&sink);
    let indices = target_indices(&schema, &input_layout)?;
    let returning_layout = Layout::from_relation(&schema);
    let returning = node
        .returning
        .iter()
        .map(|entry| compiler.expr(&returning_layout, &entry.expr))
        .collect::<Result<Vec<_>, _>>()?;
    let sink_types = schema.iter().map(|column| column.type_oid).collect();
    Ok(Box::new(DeleteNode {
        schema: returning_schema(&node.returning),
        input,
        sink,
        sink_types,
        target_indices: indices,
        returning,
        pending: VecDeque::new(),
        finished: false,
        batch_size: compiler.batch_size(),
    }))
}
