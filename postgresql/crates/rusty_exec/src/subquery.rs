//! Runtime support for `InitPlan` and `SubPlan` execution.
//!
//! A [`SubqueryScope`] carries the subplans attached to a parent plan plus a
//! [`Runtime`] snapshot of the executor's tables and configuration. Uncorrelated
//! subplans execute once and cache their rows; correlated ones execute per
//! outer row with the outer column values bound as [`Compiler::outer_bindings`].

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use rusty_funcs::Registry;
use rusty_planner::plan::Plan;
use rusty_planner::query::{SubPlanKind, Var};
use rusty_types::datum::Datum;

use crate::error::ExecError;
use crate::exec::{Compiler, ExecConfig};
use crate::index::IndexProvider;
use crate::provider::{TableProvider, TableSink};

/// An owned snapshot of everything needed to compile and run a nested plan.
#[derive(Clone)]
pub(crate) struct Runtime {
    pub providers: HashMap<u32, Rc<dyn TableProvider>>,
    pub sinks: HashMap<u32, Rc<RefCell<dyn TableSink>>>,
    pub indexes: HashMap<u32, Rc<RefCell<dyn IndexProvider>>>,
    pub registry: Rc<Registry>,
    pub user_functions: Option<Rc<dyn crate::exec::UserFunctionProvider>>,
    pub config: ExecConfig,
    pub params: Vec<Datum>,
}

impl Runtime {
    /// Runs a nested plan with `outer` bindings and returns its rows.
    pub fn execute(
        &self,
        plan: &Plan,
        outer: &[(Var, Datum)],
    ) -> Result<Vec<Vec<Datum>>, ExecError> {
        let compiler = Compiler {
            providers: &self.providers,
            sinks: &self.sinks,
            indexes: &self.indexes,
            registry: Rc::clone(&self.registry),
            user_functions: self.user_functions.clone(),
            config: &self.config,
            params: &self.params,
            subqueries: None,
            outer_bindings: outer,
            cancel: self.config.cancel.clone(),
            metrics: None,
            cte_cache: Rc::new(RefCell::new(HashMap::new())),
            working_table: None,
        };
        let mut node = compiler.compile_plan(plan)?;
        let mut rows = Vec::new();
        while let Some(batch) = node.next_batch() {
            rows.extend(batch?.rows());
        }
        Ok(rows)
    }
}

/// One `InitPlan` or `SubPlan` attached to a parent plan.
#[derive(Clone, Debug)]
pub(crate) struct SubplanEntry {
    pub id: usize,
    pub kind: SubPlanKind,
    pub plan: Plan,
    pub params: Vec<Var>,
}

/// The subplans visible to a parent plan's expressions.
pub(crate) struct SubqueryScope {
    entries: Vec<SubplanEntry>,
    runtime: Runtime,
    used: RefCell<HashSet<usize>>,
    cache: RefCell<HashMap<usize, Vec<Vec<Datum>>>>,
}

impl SubqueryScope {
    /// Builds a scope, ordering entries by id.
    pub fn new(mut entries: Vec<SubplanEntry>, runtime: Runtime) -> Self {
        entries.sort_by_key(|entry| entry.id);
        Self {
            entries,
            runtime,
            used: RefCell::new(HashSet::new()),
            cache: RefCell::new(HashMap::new()),
        }
    }

    /// Claims the first unused entry whose kind is in `kinds`.
    pub fn take(&self, kinds: &[SubPlanKind]) -> Option<usize> {
        let mut used = self.used.borrow_mut();
        for (index, entry) in self.entries.iter().enumerate() {
            if !used.contains(&index) && kinds.contains(&entry.kind) {
                used.insert(index);
                return Some(index);
            }
        }
        None
    }

    /// Returns the entry at `index`.
    pub fn entry(&self, index: usize) -> &SubplanEntry {
        &self.entries[index]
    }

    /// Runs one entry, caching uncorrelated results.
    pub fn execute(
        &self,
        index: usize,
        outer: &[(Var, Datum)],
    ) -> Result<Vec<Vec<Datum>>, ExecError> {
        let entry = &self.entries[index];
        if entry.params.is_empty() {
            if let Some(cached) = self.cache.borrow().get(&index) {
                return Ok(cached.clone());
            }
            let rows = self.runtime.execute(&entry.plan, &[])?;
            self.cache.borrow_mut().insert(index, rows.clone());
            Ok(rows)
        } else {
            self.runtime.execute(&entry.plan, outer)
        }
    }
}

impl std::fmt::Debug for SubqueryScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubqueryScope")
            .field("entries", &self.entries.len())
            .finish_non_exhaustive()
    }
}
