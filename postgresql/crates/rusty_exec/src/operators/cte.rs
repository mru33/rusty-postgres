//! CTE operators: materialized scans, working-table scans and recursive unions.
//!
//! [`CteScanNode`] materializes its body once per query and shares the batches
//! through a cache. [`WorkTableScanNode`] reads the current iteration's working
//! rows inside a [`RecursiveUnionNode`], which iterates the recursive term with
//! `UNION` deduplication and a depth guard.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;

use rusty_planner::plan::{CteScanPlan, Plan, PlanColumn, RecursiveUnionPlan, WorkTableScanPlan};
use rusty_types::datum::Datum;

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::HashKey;
use crate::subquery::Runtime;
use crate::vector::Batch;

/// Materializes a CTE body once and replays it.
struct CteScanNode {
    schema: Vec<PlanColumn>,
    cache: Rc<RefCell<HashMap<usize, Vec<Batch>>>>,
    cte_index: usize,
    subplan: Box<dyn ExecNode>,
    batches: Option<VecDeque<Batch>>,
}

impl ExecNode for CteScanNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        if self.batches.is_none() {
            let cached = self.cache.borrow().get(&self.cte_index).cloned();
            let batches = match cached {
                Some(batches) => batches,
                None => {
                    let mut batches = Vec::new();
                    while let Some(batch) = self.subplan.next_batch() {
                        match batch {
                            Ok(batch) => batches.push(batch),
                            Err(error) => return Some(Err(error)),
                        }
                    }
                    self.cache
                        .borrow_mut()
                        .insert(self.cte_index, batches.clone());
                    batches
                }
            };
            self.batches = Some(batches.into());
        }
        self.batches.as_mut().and_then(VecDeque::pop_front).map(Ok)
    }
}

/// Compiles a [`CteScanPlan`].
pub(crate) fn compile_cte_scan(
    compiler: &Compiler,
    node: &CteScanPlan,
) -> Result<Box<dyn ExecNode>, ExecError> {
    let subplan = compiler.compile_plan(&node.subplan)?;
    Ok(Box::new(CteScanNode {
        schema: node.schema.clone(),
        cache: Rc::clone(&compiler.cte_cache),
        cte_index: node.cte_index,
        subplan,
        batches: None,
    }))
}

/// Reads the working table of the enclosing recursive union.
struct WorkTableScanNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    rows: Rc<RefCell<Vec<Vec<Datum>>>>,
    position: usize,
    batch_size: usize,
}

impl ExecNode for WorkTableScanNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        let rows = self.rows.borrow();
        if self.position >= rows.len() {
            return None;
        }
        let end = self
            .position
            .saturating_add(self.batch_size)
            .min(rows.len());
        let chunk = &rows[self.position..end];
        self.position = end;
        Some(Batch::from_rows(chunk, &self.types))
    }
}

/// Compiles a [`WorkTableScanPlan`].
pub(crate) fn compile_work_table_scan(
    compiler: &Compiler,
    node: &WorkTableScanPlan,
) -> Result<Box<dyn ExecNode>, ExecError> {
    let rows = compiler.working_table.clone().ok_or_else(|| {
        ExecError::Plan(format!(
            "working table scan {} is outside a recursive union",
            node.name
        ))
    })?;
    Ok(Box::new(WorkTableScanNode {
        schema: node.schema.clone(),
        types: node.schema.iter().map(|column| column.type_oid).collect(),
        rows,
        position: 0,
        batch_size: compiler.batch_size(),
    }))
}

/// Iterates the recursive term over the working table.
struct RecursiveUnionNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    seed: Box<dyn ExecNode>,
    runtime: Runtime,
    recursive_plan: Plan,
    working: Rc<RefCell<Vec<Vec<Datum>>>>,
    all: bool,
    max_depth: usize,
    batch_size: usize,
    output: Option<Vec<Vec<Datum>>>,
    position: usize,
}

impl RecursiveUnionNode {
    /// Compiles the recursive term with the current working table bound.
    fn compile_recursive(&self) -> Result<Box<dyn ExecNode>, ExecError> {
        let runtime = &self.runtime;
        let compiler = Compiler {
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
            working_table: Some(Rc::clone(&self.working)),
        };
        compiler.compile_plan(&self.recursive_plan)
    }

    /// Runs the seed and every recursive iteration.
    fn fill(&mut self) -> Result<(), ExecError> {
        let mut seen: HashSet<Vec<HashKey>> = HashSet::new();
        let mut result = Vec::new();
        let mut working = Vec::new();
        while let Some(batch) = self.seed.next_batch() {
            for row in batch?.rows() {
                if self.all || seen.insert(HashKey::from_row(&row)) {
                    working.push(row);
                }
            }
        }
        result.extend(working.iter().cloned());

        let mut depth = 0;
        while !working.is_empty() {
            if depth >= self.max_depth {
                return Err(ExecError::Plan(format!(
                    "recursive CTE exceeded maximum depth {}",
                    self.max_depth
                )));
            }
            depth += 1;
            *self.working.borrow_mut() = working.clone();
            let mut node = self.compile_recursive()?;
            let mut next = Vec::new();
            while let Some(batch) = node.next_batch() {
                for row in batch?.rows() {
                    if self.all || seen.insert(HashKey::from_row(&row)) {
                        next.push(row);
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            result.extend(next.iter().cloned());
            if result.len() > 1_000_000 {
                return Err(ExecError::Plan(
                    "recursive CTE exceeded maximum row count 1000000".into(),
                ));
            }
            working = next;
        }
        self.output = Some(result);
        Ok(())
    }
}

impl ExecNode for RecursiveUnionNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        if self.output.is_none() {
            if let Err(error) = self.fill() {
                return Some(Err(error));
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
        Some(Batch::from_rows(chunk, &self.types))
    }
}

/// Compiles a [`RecursiveUnionPlan`].
pub(crate) fn compile_recursive_union(
    compiler: &Compiler,
    node: &RecursiveUnionPlan,
) -> Result<Box<dyn ExecNode>, ExecError> {
    let seed = compiler.compile_plan(&node.seed)?;
    Ok(Box::new(RecursiveUnionNode {
        schema: node.schema.clone(),
        types: node.schema.iter().map(|column| column.type_oid).collect(),
        seed,
        runtime: compiler.runtime(),
        recursive_plan: (*node.recursive_term).clone(),
        working: Rc::new(RefCell::new(Vec::new())),
        all: node.all,
        max_depth: node.max_depth,
        batch_size: compiler.batch_size(),
        output: None,
        position: 0,
    }))
}
