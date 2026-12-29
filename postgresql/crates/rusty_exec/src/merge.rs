//! `MERGE` execution.
//!
//! The source is joined against the target on the `ON` condition. For every
//! source row, `WHEN` clauses are evaluated in order and exactly one action is
//! taken: `UPDATE`, `DELETE`, `INSERT` or `DO NOTHING`. `WHEN MATCHED` actions
//! see the combined target+source row; `WHEN NOT MATCHED` actions see the
//! source row. Target rows are a mutable working set, so duplicate source rows
//! act in sequence. Inserted rows do not re-enter the join in the same `MERGE`,
//! matching PostgreSQL.
//!
//! `RETURNING` is evaluated against each affected row as stored by the sink.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use rusty_catalog::Oid;
use rusty_planner::plan::{MergePlan as PlannerMergePlan, Plan, PlanColumn};
use rusty_planner::query::{Assignment, Expr, MergeActionPlan, TargetEntry};
use rusty_types::datum::Datum;
use rusty_types::oid::OID_INVALID;

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::{CompiledExpr, Layout};
use crate::subquery::Runtime;
use crate::vector::Batch;

/// One action of a `WHEN` clause.
#[derive(Clone, Debug, PartialEq)]
pub enum MergeAction {
    /// `DO NOTHING`.
    DoNothing,
    /// `UPDATE SET ...`.
    Update(Vec<Assignment>),
    /// `DELETE`.
    Delete,
    /// `INSERT (columns) VALUES (...)`; each entry's name selects a target
    /// column and its expression is evaluated over the source row.
    Insert(Vec<TargetEntry>),
}

/// A `WHEN [NOT] MATCHED [AND condition] THEN action` clause.
#[derive(Clone, Debug, PartialEq)]
pub struct MergeWhen {
    /// `true` for `WHEN MATCHED`, `false` for `WHEN NOT MATCHED`.
    pub matched: bool,
    /// Extra `AND` condition.
    pub condition: Option<Expr>,
    /// Action taken when the clause fires.
    pub action: MergeAction,
}

/// A `MERGE` statement.
#[derive(Clone, Debug, PartialEq)]
pub struct MergePlan {
    /// Plan producing the target rows (normally a scan of the target table).
    pub target: Plan,
    /// Target relation OID, used to reach the sink.
    pub relation_oid: Oid,
    /// Plan producing the source rows.
    pub source: Plan,
    /// `ON` join condition over target+source columns.
    pub on: Expr,
    /// `WHEN` clauses in written order.
    pub whens: Vec<MergeWhen>,
    /// `RETURNING` target list.
    pub returning: Vec<TargetEntry>,
}

/// A compiled action.
enum CompiledAction {
    DoNothing,
    Update(Vec<(usize, CompiledExpr)>),
    Delete,
    Insert(Vec<(usize, CompiledExpr)>),
}

/// A compiled `WHEN` clause.
struct CompiledWhen {
    matched: bool,
    condition: Option<CompiledExpr>,
    action: CompiledAction,
}

/// Evaluates one expression over a single row.
fn eval(expression: &CompiledExpr, row: &[Datum], types: &[u32]) -> Result<Datum, ExecError> {
    let owned = row.to_vec();
    let batch = Batch::from_rows(std::slice::from_ref(&owned), types)?;
    let vector = expression.eval(&batch)?;
    Ok(vector.get(0).unwrap_or(Datum::Null))
}

/// Casts non-null values to their target column type.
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
                rusty_funcs::cast(value, column.type_oid).map_err(ExecError::Function)
            }
        })
        .collect()
}

/// Projects `RETURNING` expressions over stored rows.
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

/// Runs a `MERGE` and returns its `RETURNING` rows.
pub(crate) fn execute(runtime: &Runtime, merge: &MergePlan) -> Result<Vec<Batch>, ExecError> {
    let compiler = runtime_compiler(runtime);
    let sink = runtime
        .sinks
        .get(&merge.relation_oid.value())
        .cloned()
        .ok_or_else(|| {
            ExecError::Plan(format!(
                "no table sink registered for relation {}",
                merge.relation_oid
            ))
        })?;
    let sink_schema = sink.borrow().schema();
    let sink_types: Vec<u32> = sink_schema.iter().map(|column| column.type_oid).collect();

    let target_layout = compiler.layout_of(&merge.target)?;
    let source_layout = compiler.layout_of(&merge.source)?;
    let match_layout = Layout::concat(&target_layout, &source_layout);
    let target_schema = merge.target.schema().to_vec();
    let source_schema = merge.source.schema().to_vec();
    let mut match_types: Vec<u32> = target_schema.iter().map(|column| column.type_oid).collect();
    match_types.extend(source_schema.iter().map(|column| column.type_oid));
    let source_types: Vec<u32> = source_schema.iter().map(|column| column.type_oid).collect();

    let on = compiler.expr(&match_layout, &merge.on)?;
    let mut whens = Vec::with_capacity(merge.whens.len());
    for when in &merge.whens {
        let layout = if when.matched {
            &match_layout
        } else {
            &source_layout
        };
        let condition = when
            .condition
            .as_ref()
            .map(|condition| compiler.expr(layout, condition))
            .transpose()?;
        let action = match &when.action {
            MergeAction::DoNothing => CompiledAction::DoNothing,
            MergeAction::Delete => CompiledAction::Delete,
            MergeAction::Update(assignments) => {
                let mut compiled = Vec::with_capacity(assignments.len());
                for assignment in assignments {
                    let column = usize::try_from(assignment.column.attnum)
                        .ok()
                        .and_then(|attnum| attnum.checked_sub(1))
                        .filter(|index| *index < sink_schema.len())
                        .or_else(|| {
                            sink_schema
                                .iter()
                                .position(|column| column.name == assignment.column.name)
                        })
                        .ok_or_else(|| {
                            ExecError::Plan(format!(
                                "MERGE update column {} does not exist",
                                assignment.column.name
                            ))
                        })?;
                    compiled.push((column, compiler.expr(&match_layout, &assignment.value)?));
                }
                CompiledAction::Update(compiled)
            }
            MergeAction::Insert(entries) => {
                let mut compiled = Vec::with_capacity(entries.len());
                for entry in entries {
                    let column = sink_schema
                        .iter()
                        .position(|column| column.name == entry.name)
                        .ok_or_else(|| {
                            ExecError::Plan(format!(
                                "MERGE insert column {} does not exist",
                                entry.name
                            ))
                        })?;
                    compiled.push((column, compiler.expr(&source_layout, &entry.expr)?));
                }
                CompiledAction::Insert(compiled)
            }
        };
        whens.push(CompiledWhen {
            matched: when.matched,
            condition,
            action,
        });
    }
    let returning_layout = Layout::from_relation(&sink_schema);
    let returning = merge
        .returning
        .iter()
        .map(|entry| compiler.expr(&returning_layout, &entry.expr))
        .collect::<Result<Vec<_>, _>>()?;

    let target_rows = runtime_rows(runtime, &merge.target)?;
    let source_rows = runtime_rows(runtime, &merge.source)?;

    let mut working: Vec<Option<Vec<Datum>>> = target_rows.into_iter().map(Some).collect();
    let mut affected = vec![false; working.len()];
    let mut returned: Vec<Vec<Datum>> = Vec::new();

    for source in &source_rows {
        let mut matched_index = None;
        for (index, target) in working.iter().enumerate() {
            let Some(target) = target else {
                continue;
            };
            let mut combined = target.clone();
            combined.extend(source.iter().cloned());
            if matches!(eval(&on, &combined, &match_types)?, Datum::Bool(true)) {
                matched_index = Some(index);
                break;
            }
        }

        match matched_index {
            Some(index) => {
                let target = working[index].clone().unwrap_or_default();
                let mut combined = target.clone();
                combined.extend(source.iter().cloned());
                for when in &whens {
                    if !when.matched {
                        continue;
                    }
                    if let Some(condition) = &when.condition {
                        if !matches!(eval(condition, &combined, &match_types)?, Datum::Bool(true)) {
                            continue;
                        }
                    }
                    match &when.action {
                        CompiledAction::DoNothing => {}
                        CompiledAction::Update(assignments) => {
                            if affected[index] {
                                return Err(ExecError::CardinalityViolation(
                                    "MERGE command cannot affect row a second time".into(),
                                ));
                            }
                            let mut new = target.clone();
                            for (column, expression) in assignments {
                                new[*column] = eval(expression, &combined, &match_types)?;
                            }
                            let new = cast_row(&new, &sink_schema)?;
                            let stored = sink.borrow_mut().update(&target, new)?;
                            affected[index] = true;
                            working[index] = Some(stored.clone());
                            returned.push(stored);
                        }
                        CompiledAction::Delete => {
                            if affected[index] {
                                return Err(ExecError::CardinalityViolation(
                                    "MERGE command cannot affect row a second time".into(),
                                ));
                            }
                            let deleted = sink.borrow_mut().delete(&target)?;
                            affected[index] = true;
                            working[index] = None;
                            returned.push(deleted);
                        }
                        CompiledAction::Insert(_) => {
                            return Err(ExecError::Plan(
                                "MERGE cannot INSERT a matched row".into(),
                            ));
                        }
                    }
                    break;
                }
            }
            None => {
                for when in &whens {
                    if when.matched {
                        continue;
                    }
                    if let Some(condition) = &when.condition {
                        if !matches!(eval(condition, source, &source_types)?, Datum::Bool(true)) {
                            continue;
                        }
                    }
                    match &when.action {
                        CompiledAction::DoNothing => {}
                        CompiledAction::Insert(entries) => {
                            let mut row = vec![Datum::Null; sink_schema.len()];
                            for (column, expression) in entries {
                                row[*column] = eval(expression, source, &source_types)?;
                            }
                            let row = cast_row(&row, &sink_schema)?;
                            returned.extend(sink.borrow_mut().insert(&[row])?);
                        }
                        CompiledAction::Update(_) | CompiledAction::Delete => {
                            return Err(ExecError::Plan(
                                "MERGE cannot UPDATE or DELETE an unmatched row".into(),
                            ));
                        }
                    }
                    break;
                }
            }
        }
    }

    if returning.is_empty() {
        return Ok(Vec::new());
    }
    let batch_size = runtime.config.batch_size.max(1);
    project_returning(&returning, &returned, &sink_types, batch_size)
}

/// Builds a compiler over a runtime snapshot.
fn runtime_compiler(runtime: &Runtime) -> Compiler<'_> {
    Compiler {
        providers: &runtime.providers,
        sinks: &runtime.sinks,
        indexes: &runtime.indexes,
        registry: Rc::clone(&runtime.registry),
        user_functions: runtime.user_functions.clone(),
        config: &runtime.config,
        params: &runtime.params,
        subqueries: None,
        outer_bindings: &[],
        cancel: runtime.config.cancel.clone(),
        metrics: None,
        cte_cache: Rc::new(RefCell::new(HashMap::new())),
        working_table: None,
    }
}

/// Runs a plan and materializes its rows.
fn runtime_rows(runtime: &Runtime, plan: &Plan) -> Result<Vec<Vec<Datum>>, ExecError> {
    let compiler = runtime_compiler(runtime);
    let mut node = compiler.compile_plan(plan)?;
    let mut rows = Vec::new();
    while let Some(batch) = node.next_batch() {
        rows.extend(batch?.rows());
    }
    Ok(rows)
}

/// Executes a planner `MERGE` node.
pub(crate) fn execute_planner(
    runtime: &Runtime,
    merge: &PlannerMergePlan,
) -> Result<Vec<Batch>, ExecError> {
    let compiler = runtime_compiler(runtime);
    let sink = runtime
        .sinks
        .get(&merge.relation_oid.value())
        .cloned()
        .ok_or_else(|| {
            ExecError::Plan(format!(
                "no table sink registered for relation {}",
                merge.relation_oid
            ))
        })?;
    let sink_schema = sink.borrow().schema();
    let sink_types: Vec<u32> = sink_schema.iter().map(|column| column.type_oid).collect();
    let input_layout = compiler.layout_of(&merge.input)?;
    let input_types: Vec<u32> = merge
        .input
        .schema()
        .iter()
        .map(|column| column.type_oid)
        .collect();
    let on = compiler.expr(&input_layout, &merge.on)?;

    let mut whens = Vec::new();
    for when in &merge.whens {
        let condition = when
            .condition
            .as_ref()
            .map(|condition| compiler.expr(&input_layout, condition))
            .transpose()?;
        let action = match &when.action {
            MergeActionPlan::DoNothing => CompiledAction::DoNothing,
            MergeActionPlan::Delete => CompiledAction::Delete,
            MergeActionPlan::Update(assignments) => {
                let mut compiled = Vec::new();
                for assignment in assignments {
                    compiled.push((
                        resolve_sink_column(
                            &sink_schema,
                            assignment.column.attnum,
                            &assignment.column.name,
                        )?,
                        compiler.expr(&input_layout, &assignment.value)?,
                    ));
                }
                CompiledAction::Update(compiled)
            }
            MergeActionPlan::Insert { columns, values } => {
                let mut compiled = Vec::new();
                for (column, value) in columns.iter().zip(values) {
                    compiled.push((
                        resolve_sink_column(&sink_schema, column.attnum, &column.name)?,
                        compiler.expr(&input_layout, value)?,
                    ));
                }
                CompiledAction::Insert(compiled)
            }
        };
        whens.push(CompiledWhen {
            matched: when.matched,
            condition,
            action,
        });
    }
    let returning_layout = Layout::from_relation(&sink_schema);
    let returning = merge
        .returning
        .iter()
        .map(|entry| compiler.expr(&returning_layout, &entry.expr))
        .collect::<Result<Vec<_>, _>>()?;

    let rows = runtime_rows(runtime, &merge.input)?;
    let target_width = sink_schema.len();
    let mut affected: Vec<Vec<Datum>> = Vec::new();
    let mut returned = Vec::new();
    for row in &rows {
        let target: Vec<Datum> = row.iter().take(target_width).cloned().collect();
        let matched = matches!(eval(&on, row, &input_types)?, Datum::Bool(true));
        for when in &whens {
            if when.matched != matched {
                continue;
            }
            if let Some(condition) = &when.condition {
                if !matches!(eval(condition, row, &input_types)?, Datum::Bool(true)) {
                    continue;
                }
            }
            match &when.action {
                CompiledAction::DoNothing => {}
                CompiledAction::Update(assignments) => {
                    if affected.contains(&target) {
                        return Err(ExecError::CardinalityViolation(
                            "MERGE command cannot affect row a second time".into(),
                        ));
                    }
                    let mut new = target.clone();
                    for (column, expression) in assignments {
                        new[*column] = eval(expression, row, &input_types)?;
                    }
                    let new = cast_row(&new, &sink_schema)?;
                    affected.push(target.clone());
                    returned.push(sink.borrow_mut().update(&target, new)?);
                }
                CompiledAction::Delete => {
                    if affected.contains(&target) {
                        return Err(ExecError::CardinalityViolation(
                            "MERGE command cannot affect row a second time".into(),
                        ));
                    }
                    affected.push(target.clone());
                    returned.push(sink.borrow_mut().delete(&target)?);
                }
                CompiledAction::Insert(entries) => {
                    let mut new = vec![Datum::Null; sink_schema.len()];
                    for (column, expression) in entries {
                        new[*column] = eval(expression, row, &input_types)?;
                    }
                    let new = cast_row(&new, &sink_schema)?;
                    returned.extend(sink.borrow_mut().insert(&[new])?);
                }
            }
            break;
        }
    }
    if returning.is_empty() {
        return Ok(Vec::new());
    }
    project_returning(
        &returning,
        &returned,
        &sink_types,
        runtime.config.batch_size.max(1),
    )
}

/// Resolves a target column by attribute number, then by name.
fn resolve_sink_column(schema: &[PlanColumn], attnum: i16, name: &str) -> Result<usize, ExecError> {
    usize::try_from(attnum)
        .ok()
        .and_then(|attnum| attnum.checked_sub(1))
        .filter(|index| *index < schema.len())
        .or_else(|| schema.iter().position(|column| column.name == name))
        .ok_or_else(|| ExecError::Plan(format!("MERGE target column {name} does not exist")))
}

/// Pull node wrapping planner `MERGE`.
pub(crate) struct MergeNode {
    runtime: Runtime,
    plan: PlannerMergePlan,
    batches: Option<VecDeque<Batch>>,
}

impl ExecNode for MergeNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.plan.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        if self.batches.is_none() {
            match execute_planner(&self.runtime, &self.plan) {
                Ok(batches) => self.batches = Some(batches.into()),
                Err(error) => return Some(Err(error)),
            }
        }
        self.batches.as_mut().and_then(VecDeque::pop_front).map(Ok)
    }
}

/// Compiles a planner `MERGE` node.
pub(crate) fn compile_merge(
    compiler: &Compiler,
    node: &PlannerMergePlan,
) -> Result<Box<dyn ExecNode>, ExecError> {
    Ok(Box::new(MergeNode {
        runtime: compiler.runtime(),
        plan: node.clone(),
        batches: None,
    }))
}
