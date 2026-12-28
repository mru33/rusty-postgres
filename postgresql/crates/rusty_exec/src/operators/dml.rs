//! `INSERT`, `UPDATE` and `DELETE` through a [`TableSink`], with `RETURNING`.
//!
//! Rows are always materialized as full-width relation rows before reaching
//! the sink. `RETURNING` expressions are evaluated against the rows the sink
//! reports as stored (inserted, updated or deleted), using the target
//! relation's layout.
//!
//! `DEFAULT` in an assignment is written as SQL `NULL`: the executor has no
//! column-default catalog interface.

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::rc::Rc;

use rusty_funcs::{Registry, cast};
use rusty_planner::plan::{DeletePlan, InsertPlan, PlanColumn, UpdatePlan};
use rusty_planner::query::{Expr, OnConflictAction, OnConflictTarget, TargetEntry};
use rusty_types::datum::Datum;
use rusty_types::oid::OID_INVALID;

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::{CompiledExpr, Layout, compare_values};
use crate::index::Tid;
use crate::provider::{TableProvider, TableSink};
use crate::vector::Batch;

/// Builds the layout `RETURNING` expressions are evaluated against: two
/// consecutive copies of the target relation. Index 1 is the row unqualified
/// references denote (`NEW` for `INSERT`/`UPDATE`, `OLD` for `DELETE`) and
/// index 2 is the other row.
fn returning_layout(schema: &[PlanColumn], default_new: bool) -> Layout {
    if default_new {
        Layout::concat(&Layout::from_scan(2, schema), &Layout::from_scan(1, schema))
    } else {
        Layout::concat(&Layout::from_scan(1, schema), &Layout::from_scan(2, schema))
    }
}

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

/// What a compiled `ON CONFLICT` clause does.
enum ConflictAction {
    DoNothing,
    DoUpdate {
        assignments: Vec<(usize, CompiledExpr)>,
        where_clause: Option<CompiledExpr>,
    },
}

/// A compiled `ON CONFLICT` clause.
struct ConflictPlan {
    target: Vec<usize>,
    action: ConflictAction,
}

/// One row visible to conflict detection.
struct ConflictRow {
    tid: Option<Tid>,
    row: Vec<Datum>,
}

/// Evaluates one compiled expression over a single row.
fn eval_single(
    expression: &CompiledExpr,
    row: &[Datum],
    types: &[u32],
) -> Result<Datum, ExecError> {
    let owned = row.to_vec();
    let batch = Batch::from_rows(std::slice::from_ref(&owned), types)?;
    let vector = expression.eval(&batch)?;
    Ok(vector.get(0).unwrap_or(Datum::Null))
}

/// Returns whether two rows conflict on the target columns. NULL values never
/// conflict, matching unique-index semantics.
fn conflict_match(
    registry: &Registry,
    target: &[usize],
    left: &[Datum],
    right: &[Datum],
) -> Result<bool, ExecError> {
    for index in target {
        let left_value = left.get(*index).unwrap_or(&Datum::Null);
        let right_value = right.get(*index).unwrap_or(&Datum::Null);
        if left_value.is_null() || right_value.is_null() {
            return Ok(false);
        }
        if compare_values(registry, left_value, right_value)? != std::cmp::Ordering::Equal {
            return Ok(false);
        }
    }
    Ok(true)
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
    on_conflict: Option<ConflictPlan>,
    provider: Option<Rc<dyn TableProvider>>,
    conflict_rows: Option<Vec<ConflictRow>>,
    affected: HashSet<usize>,
    combined_types: Vec<u32>,
    registry: Rc<Registry>,
    finished: bool,
    batch_size: usize,
}

impl InsertNode {
    /// Loads the target relation's current rows on first use.
    fn ensure_conflict_rows(&mut self) -> Result<(), ExecError> {
        if self.conflict_rows.is_some() {
            return Ok(());
        }
        let mut rows = Vec::new();
        if let Some(provider) = &self.provider {
            let mut cursor = provider.scan(self.batch_size)?;
            loop {
                match cursor.next_batch_with_tids()? {
                    Some((batch, tids)) => {
                        for (index, row) in batch.rows().into_iter().enumerate() {
                            let tid = tids.get(index).copied().filter(|tid| *tid != Tid::INVALID);
                            rows.push(ConflictRow { tid, row });
                        }
                    }
                    None => break,
                }
            }
        }
        self.conflict_rows = Some(rows);
        Ok(())
    }

    /// Builds a full-width target row from one source row.
    fn full_row(&self, row: &[Datum]) -> Result<Vec<Datum>, ExecError> {
        let mut full = vec![Datum::Null; self.sink_schema.len()];
        for (source, target) in self.targets.iter().enumerate() {
            full[*target] = row.get(source).cloned().unwrap_or(Datum::Null);
        }
        cast_row(&full, &self.sink_schema)
    }

    /// Inserts one source batch, resolving conflicts when requested.
    fn apply(&mut self, batch: Batch) -> Result<Vec<Batch>, ExecError> {
        let combined = if self.on_conflict.is_none() {
            let mut rows = Vec::with_capacity(batch.len());
            for row in batch.rows() {
                rows.push(self.full_row(&row)?);
            }
            let stored = self.sink.borrow_mut().insert(&rows)?;
            let old = vec![Datum::Null; self.sink_types.len()];
            stored
                .into_iter()
                .map(|new| {
                    let mut row = old.clone();
                    row.extend(new);
                    row
                })
                .collect()
        } else {
            self.apply_conflict(batch)?
        };
        if self.returning.is_empty() {
            return Ok(Vec::new());
        }
        project_returning(
            &self.returning,
            &combined,
            &self.combined_types,
            self.batch_size,
        )
    }

    /// Inserts one source batch with `ON CONFLICT` handling.
    fn apply_conflict(&mut self, batch: Batch) -> Result<Vec<Vec<Datum>>, ExecError> {
        let Some(conflict) = self.on_conflict.as_ref() else {
            return Err(ExecError::Plan("missing conflict plan".into()));
        };
        let target = conflict.target.clone();
        let action = match &conflict.action {
            ConflictAction::DoNothing => ConflictAction::DoNothing,
            ConflictAction::DoUpdate {
                assignments,
                where_clause,
            } => ConflictAction::DoUpdate {
                assignments: assignments.clone(),
                where_clause: where_clause.clone(),
            },
        };
        self.ensure_conflict_rows()?;
        let mut stored_rows = Vec::new();
        for row in batch.rows() {
            let full = self.full_row(&row)?;
            let mut conflict_index = None;
            if let Some(rows) = &self.conflict_rows {
                for (index, candidate) in rows.iter().enumerate() {
                    if conflict_match(&self.registry, &target, &candidate.row, &full)? {
                        conflict_index = Some(index);
                        break;
                    }
                }
            }
            match conflict_index {
                Some(index) => match &action {
                    ConflictAction::DoNothing => {}
                    ConflictAction::DoUpdate {
                        assignments,
                        where_clause,
                    } => {
                        let existing = self
                            .conflict_rows
                            .as_ref()
                            .and_then(|rows| rows.get(index))
                            .map(|row| row.row.clone())
                            .unwrap_or_default();
                        let mut combined = existing.clone();
                        combined.extend(full.iter().cloned());
                        if let Some(where_clause) = where_clause {
                            if !matches!(
                                eval_single(where_clause, &combined, &self.combined_types)?,
                                Datum::Bool(true)
                            ) {
                                continue;
                            }
                        }
                        if self.affected.contains(&index) {
                            return Err(ExecError::CardinalityViolation(
                                "ON CONFLICT DO UPDATE command cannot affect row a second time"
                                    .into(),
                            ));
                        }
                        let mut new = existing.clone();
                        for (column, expression) in assignments {
                            new[*column] =
                                eval_single(expression, &combined, &self.combined_types)?;
                        }
                        let new = cast_row(&new, &self.sink_schema)?;
                        let tid = self
                            .conflict_rows
                            .as_ref()
                            .and_then(|rows| rows.get(index))
                            .and_then(|row| row.tid);
                        let stored = match tid {
                            Some(tid) => self.sink.borrow_mut().update_at(tid, &existing, new)?,
                            None => self.sink.borrow_mut().update(&existing, new)?,
                        };
                        self.affected.insert(index);
                        if let Some(rows) = &mut self.conflict_rows {
                            rows[index].row = stored.clone();
                        }
                        let mut combined = existing;
                        combined.extend(stored);
                        stored_rows.push(combined);
                    }
                },
                None => {
                    let stored = self.sink.borrow_mut().insert(std::slice::from_ref(&full))?;
                    let stored_row = stored.into_iter().next().unwrap_or(full);
                    let index = self.conflict_rows.as_ref().map_or(0, Vec::len);
                    if let Some(rows) = &mut self.conflict_rows {
                        rows.push(ConflictRow {
                            tid: None,
                            row: stored_row.clone(),
                        });
                    }
                    self.affected.insert(index);
                    let mut combined = vec![Datum::Null; self.sink_types.len()];
                    combined.extend(stored_row);
                    stored_rows.push(combined);
                }
            }
        }
        Ok(stored_rows)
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
    target_indices: Vec<usize>,
    assignments: Vec<(usize, Option<CompiledExpr>)>,
    returning: Vec<CompiledExpr>,
    combined_types: Vec<u32>,
    pending: VecDeque<Batch>,
    seen: HashSet<Tid>,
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
            let tid = batch.tid(row);
            if let Some(tid) = tid {
                if !self.seen.insert(tid) {
                    continue;
                }
            }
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
            let stored = match tid {
                Some(tid) => self.sink.borrow_mut().update_at(tid, &old, new)?,
                None => self.sink.borrow_mut().update(&old, new)?,
            };
            let mut combined = old;
            combined.extend(stored);
            stored_rows.push(combined);
        }
        if self.returning.is_empty() {
            return Ok(Vec::new());
        }
        project_returning(
            &self.returning,
            &stored_rows,
            &self.combined_types,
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
    combined_types: Vec<u32>,
    pending: VecDeque<Batch>,
    seen: HashSet<Tid>,
    finished: bool,
    batch_size: usize,
}

impl DeleteNode {
    /// Deletes one input batch.
    fn apply(&mut self, batch: Batch) -> Result<Vec<Batch>, ExecError> {
        let mut deleted_rows = Vec::with_capacity(batch.len());
        for row in 0..batch.len() {
            let tid = batch.tid(row);
            if let Some(tid) = tid {
                if !self.seen.insert(tid) {
                    continue;
                }
            }
            let input_row = batch.row(row).unwrap_or_default();
            let target: Vec<Datum> = self
                .target_indices
                .iter()
                .map(|index| input_row.get(*index).cloned().unwrap_or(Datum::Null))
                .collect();
            let deleted = match tid {
                Some(tid) => self.sink.borrow_mut().delete_at(tid, &target)?,
                None => self.sink.borrow_mut().delete(&target)?,
            };
            let mut combined = deleted;
            combined.extend(vec![Datum::Null; self.sink_types.len()]);
            deleted_rows.push(combined);
        }
        if self.returning.is_empty() {
            return Ok(Vec::new());
        }
        project_returning(
            &self.returning,
            &deleted_rows,
            &self.combined_types,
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
    let returning_layout = returning_layout(&schema, true);
    let returning = node
        .returning
        .iter()
        .map(|entry| compiler.expr(&returning_layout, &entry.expr))
        .collect::<Result<Vec<_>, _>>()?;
    let sink_types: Vec<u32> = schema.iter().map(|column| column.type_oid).collect();
    let on_conflict = match &node.on_conflict {
        None => None,
        Some(on_conflict) => {
            let target = match &on_conflict.target {
                Some(OnConflictTarget::Columns(columns)) => columns
                    .iter()
                    .map(|column| resolve_insert_column(&schema, column.attnum, &column.name))
                    .collect::<Result<Vec<_>, _>>()?,
                Some(OnConflictTarget::Constraint(name)) => {
                    let index = schema
                        .iter()
                        .position(|column| column.name == *name)
                        .unwrap_or(0);
                    vec![index]
                }
                None => (0..schema.len()).collect(),
            };
            let conflict_layout = Layout::concat(
                &Layout::from_relation(&schema),
                &Layout::from_scan(2, &schema),
            );
            let action = match &on_conflict.action {
                OnConflictAction::DoNothing => ConflictAction::DoNothing,
                OnConflictAction::DoUpdate {
                    assignments,
                    where_clause,
                } => {
                    let assignments = assignments
                        .iter()
                        .map(|assignment| {
                            let column = resolve_insert_column(
                                &schema,
                                assignment.column.attnum,
                                &assignment.column.name,
                            )?;
                            let value = match &assignment.value {
                                Expr::Default => Expr::Const(rusty_planner::query::Const {
                                    value: rusty_planner::query::ConstValue::Null,
                                    const_type: assignment.column.type_oid,
                                }),
                                other => other.clone(),
                            };
                            Ok((column, compiler.expr(&conflict_layout, &value)?))
                        })
                        .collect::<Result<Vec<_>, ExecError>>()?;
                    let where_clause = where_clause
                        .as_ref()
                        .map(|clause| compiler.expr(&conflict_layout, clause))
                        .transpose()?;
                    ConflictAction::DoUpdate {
                        assignments,
                        where_clause,
                    }
                }
            };
            Some(ConflictPlan { target, action })
        }
    };
    let provider = if on_conflict.is_some() {
        compiler.provider(node.relation_oid).ok()
    } else {
        None
    };
    let mut combined_types = sink_types.clone();
    combined_types.extend(sink_types.iter().copied());
    Ok(Box::new(InsertNode {
        schema: returning_schema(&node.returning),
        source,
        sink,
        sink_schema: schema,
        sink_types,
        targets,
        returning,
        pending: VecDeque::new(),
        on_conflict,
        provider,
        conflict_rows: None,
        affected: HashSet::new(),
        combined_types,
        registry: compiler.registry(),
        finished: false,
        batch_size: compiler.batch_size(),
    }))
}

/// Resolves an insert target column by attribute number, then by name.
fn resolve_insert_column(
    schema: &[PlanColumn],
    attnum: i16,
    name: &str,
) -> Result<usize, ExecError> {
    usize::try_from(attnum)
        .ok()
        .and_then(|attnum| attnum.checked_sub(1))
        .filter(|index| *index < schema.len())
        .or_else(|| schema.iter().position(|column| column.name == name))
        .ok_or_else(|| ExecError::Plan(format!("insert target column {name} does not exist")))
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
    let returning_layout = returning_layout(&schema, true);
    let returning = node
        .returning
        .iter()
        .map(|entry| compiler.expr(&returning_layout, &entry.expr))
        .collect::<Result<Vec<_>, _>>()?;
    let sink_types: Vec<u32> = schema.iter().map(|column| column.type_oid).collect();
    let mut combined_types = sink_types.clone();
    combined_types.extend(sink_types.iter().copied());
    Ok(Box::new(UpdateNode {
        schema: returning_schema(&node.returning),
        input,
        sink,
        sink_schema: schema,
        target_indices: indices,
        assignments,
        returning,
        combined_types,
        pending: VecDeque::new(),
        seen: HashSet::new(),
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
    let returning_layout = returning_layout(&schema, false);
    let returning = node
        .returning
        .iter()
        .map(|entry| compiler.expr(&returning_layout, &entry.expr))
        .collect::<Result<Vec<_>, _>>()?;
    let sink_types: Vec<u32> = schema.iter().map(|column| column.type_oid).collect();
    let mut combined_types = sink_types.clone();
    combined_types.extend(sink_types.iter().copied());
    Ok(Box::new(DeleteNode {
        schema: returning_schema(&node.returning),
        input,
        sink,
        sink_types,
        target_indices: indices,
        returning,
        combined_types,
        pending: VecDeque::new(),
        seen: HashSet::new(),
        finished: false,
        batch_size: compiler.batch_size(),
    }))
}
