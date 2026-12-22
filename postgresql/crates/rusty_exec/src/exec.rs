//! The [`ExecNode`] interface, plan compilation and the [`Executor`] entry
//! point.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use rusty_catalog::Oid;
use rusty_funcs::Registry;
use rusty_mvcc::{CommandId, Snapshot, TransactionId};
use rusty_planner::plan::{HashJoin, Plan, PlanColumn};
use rusty_planner::query::Expr;
use rusty_types::datum::Datum;

use crate::error::ExecError;
use crate::expr::{CompiledAggregate, CompiledExpr, ExprCompiler, Layout};
use crate::index::IndexProvider;
use crate::operators;
use crate::operators::aggregate::Aggregator;
use crate::operators::window::WindowExpr;
use crate::provider::{InMemoryTable, TableProvider, TableSink};
use crate::push::{AggregateSink, CollectSink, Pipeline, PushSink, Stage};
use crate::vector::Batch;

/// The default target batch size: 1024 rows.
pub const DEFAULT_BATCH_SIZE: usize = 1024;

/// Returns the placeholder snapshot used when the caller supplies none.
///
/// It treats every ordinary transaction id below `i32::MAX` as finished. Real
/// MVCC visibility comes from the snapshot passed through [`ExecConfig`].
fn default_snapshot() -> Snapshot {
    Snapshot::new(
        TransactionId::INVALID,
        TransactionId::from_u32(i32::MAX as u32),
        Vec::new(),
        CommandId::INVALID,
    )
}

/// Runtime knobs for an [`Executor`].
#[derive(Clone, Debug)]
pub struct ExecConfig {
    /// Target number of rows per batch (`vectorized_batch_size`). `1` is row
    /// mode.
    pub batch_size: usize,
    /// `work_mem`-style byte budget for blocking operators. `None` means
    /// unlimited.
    pub work_mem: Option<usize>,
    /// MVCC snapshot used by index and heap access.
    pub snapshot: Snapshot,
}

impl ExecConfig {
    /// Returns a configuration in row mode (batch size 1).
    #[must_use]
    pub fn row_mode() -> Self {
        Self {
            batch_size: 1,
            work_mem: None,
            snapshot: default_snapshot(),
        }
    }

    /// Returns a configuration with the given batch size.
    #[must_use]
    pub fn with_batch_size(batch_size: usize) -> Self {
        Self {
            batch_size,
            work_mem: None,
            snapshot: default_snapshot(),
        }
    }

    /// Returns a configuration with the given memory budget.
    #[must_use]
    pub fn with_work_mem(mut self, work_mem: usize) -> Self {
        self.work_mem = Some(work_mem);
        self
    }

    /// Returns a configuration using `snapshot` for MVCC visibility.
    #[must_use]
    pub fn with_snapshot(mut self, snapshot: Snapshot) -> Self {
        self.snapshot = snapshot;
        self
    }
}

impl Default for ExecConfig {
    fn default() -> Self {
        Self {
            batch_size: DEFAULT_BATCH_SIZE,
            work_mem: None,
            snapshot: default_snapshot(),
        }
    }
}

/// A pull-based execution node.
///
/// [`next_batch`](ExecNode::next_batch) returns the next batch, `None` when the
/// node is exhausted, or an error. After an error the node is considered
/// finished; callers must not call it again.
///
/// The interface is intentionally minimal: the push-based [`crate::Pipeline`]
/// wraps any node by repeatedly calling `next_batch` and forwarding each batch
/// through its stages to a [`crate::PushSink`]. Blocking nodes (sort, hash
/// join, aggregation) buffer their input internally regardless of which
/// direction the pipeline runs.
pub trait ExecNode {
    /// Returns the schema of the batches this node produces.
    fn schema(&self) -> &[PlanColumn];

    /// Produces the next batch, or `None` when exhausted.
    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>>;
}

/// A compiled and configured query executor.
///
/// Tables are resolved by relation OID: register a [`TableProvider`] for scans
/// and a [`TableSink`] for modifications. The same underlying table can be
/// registered as both (see [`Executor::add_in_memory_table`]).
pub struct Executor {
    providers: HashMap<u32, Rc<dyn TableProvider>>,
    sinks: HashMap<u32, Rc<RefCell<dyn TableSink>>>,
    indexes: HashMap<u32, Rc<RefCell<dyn IndexProvider>>>,
    registry: Rc<Registry>,
    config: ExecConfig,
    params: Vec<Datum>,
}

impl Executor {
    /// Creates an executor with the built-in function registry and default
    /// configuration.
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(ExecConfig::default())
    }

    /// Creates an executor with an explicit configuration.
    #[must_use]
    pub fn with_config(config: ExecConfig) -> Self {
        Self {
            providers: HashMap::new(),
            sinks: HashMap::new(),
            indexes: HashMap::new(),
            registry: Rc::new(Registry::bootstrap()),
            config,
            params: Vec::new(),
        }
    }

    /// Returns the current configuration.
    #[must_use]
    pub fn config(&self) -> &ExecConfig {
        &self.config
    }

    /// Replaces the configuration.
    pub fn set_config(&mut self, config: ExecConfig) {
        self.config = config;
    }

    /// Returns the function registry.
    #[must_use]
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// Replaces the function registry.
    pub fn set_registry(&mut self, registry: Registry) {
        self.registry = Rc::new(registry);
    }

    /// Sets the values bound to `$1`, `$2`, ... (in order).
    pub fn set_params(&mut self, params: Vec<Datum>) {
        self.params = params;
    }

    /// Registers a scan source for a relation OID.
    pub fn register_provider(&mut self, oid: Oid, provider: impl TableProvider + 'static) {
        self.providers.insert(oid.value(), Rc::new(provider));
    }

    /// Registers a modification target for a relation OID.
    pub fn register_sink(&mut self, oid: Oid, sink: impl TableSink + 'static) {
        self.sinks.insert(oid.value(), Rc::new(RefCell::new(sink)));
    }

    /// Registers an index provider for an index OID.
    pub fn register_index(&mut self, oid: Oid, index: impl IndexProvider + 'static) {
        self.indexes
            .insert(oid.value(), Rc::new(RefCell::new(index)));
    }

    /// Registers an [`InMemoryTable`] as both scan source and modification
    /// target.
    pub fn add_in_memory_table(&mut self, oid: Oid, table: InMemoryTable) {
        self.register_provider(oid, table.clone());
        self.register_sink(oid, table);
    }

    /// Compiles a plan into an execution tree.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when a relation is not registered, an expression
    /// cannot be resolved, or the plan is otherwise malformed.
    pub fn compile(&self, plan: &Plan) -> Result<Box<dyn ExecNode>, ExecError> {
        self.compiler().compile_plan(plan)
    }

    /// Builds the compilation context for this executor's configuration.
    fn compiler(&self) -> Compiler<'_> {
        Compiler {
            providers: &self.providers,
            sinks: &self.sinks,
            indexes: &self.indexes,
            registry: Rc::clone(&self.registry),
            config: &self.config,
            params: &self.params,
        }
    }

    /// Compiles and drains `plan`, collecting every output batch.
    ///
    /// # Errors
    ///
    /// Returns the first [`ExecError`] raised while compiling or running the
    /// plan.
    pub fn execute(&self, plan: &Plan) -> Result<Vec<Batch>, ExecError> {
        let mut node = self.compile(plan)?;
        let mut batches = Vec::new();
        while let Some(batch) = node.next_batch() {
            batches.push(batch?);
        }
        Ok(batches)
    }

    /// Compiles `plan` into a push-based [`Pipeline`] ending at `sink`.
    ///
    /// Streaming nodes at the top of the plan (`Filter`, `Project`) become
    /// pipeline stages. A `HashAggregate` becomes an aggregate breaker: the
    /// part of the plan below it runs as a pull source, and its finalized rows
    /// are pushed into `sink`. Every other node runs as a pull source whose
    /// output is pushed into `sink`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when the plan cannot be compiled.
    pub fn pipeline(&self, plan: &Plan, sink: Box<dyn PushSink>) -> Result<Pipeline, ExecError> {
        let compiler = self.compiler();
        let mut stages = Vec::new();
        let mut current = plan;
        loop {
            match current {
                Plan::Filter(node) => {
                    let layout = compiler.layout_of(&node.input)?;
                    stages.push(Stage::Filter(compiler.expr(&layout, &node.predicate)?));
                    current = &node.input;
                }
                Plan::Project(node) => {
                    let layout = compiler.layout_of(&node.input)?;
                    let expressions = node
                        .target_list
                        .iter()
                        .map(|target| compiler.expr(&layout, &target.expr))
                        .collect::<Result<Vec<_>, _>>()?;
                    stages.push(Stage::Project(expressions));
                    current = &node.input;
                }
                _ => break,
            }
        }
        stages.reverse();
        let (source, sink): (Box<dyn ExecNode>, Box<dyn PushSink>) = match current {
            Plan::HashAggregate(node) => {
                let source = compiler.compile_plan(&node.input)?;
                let layout = compiler.layout_of(&node.input)?;
                let group_expressions = node
                    .group_by
                    .iter()
                    .map(|expression| compiler.expr(&layout, expression))
                    .collect::<Result<Vec<_>, _>>()?;
                let aggregates = compiler.aggregates(&node.aggregates, &layout)?;
                let aggregator = Aggregator::new(
                    group_expressions,
                    aggregates,
                    node.group_by.is_empty(),
                    crate::memory::MemoryAccount::new("hash aggregate (push)", compiler.work_mem()),
                );
                let types = node.schema.iter().map(|column| column.type_oid).collect();
                (
                    source,
                    Box::new(AggregateSink::new(
                        aggregator,
                        sink,
                        types,
                        compiler.batch_size(),
                    )),
                )
            }
            other => (compiler.compile_plan(other)?, sink),
        };
        Ok(Pipeline::new(source, stages, sink))
    }

    /// Runs `plan` through the push pipeline and collects its output.
    ///
    /// # Errors
    ///
    /// Returns the first [`ExecError`] raised while compiling or running the
    /// pipeline.
    pub fn execute_push(&self, plan: &Plan) -> Result<Vec<Batch>, ExecError> {
        let collector = CollectSink::new();
        let mut pipeline = self.pipeline(plan, Box::new(collector.clone()))?;
        pipeline.run()?;
        Ok(collector.batches())
    }

    /// Compiles a [`WindowExpr`] list over `input`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when the input plan or a window expression cannot
    /// be compiled.
    pub fn window(
        &self,
        input: &Plan,
        windows: &[WindowExpr],
    ) -> Result<Box<dyn ExecNode>, ExecError> {
        self.compiler().compile_window(input, windows)
    }

    /// Runs window expressions over `input` and collects the output.
    ///
    /// # Errors
    ///
    /// Returns the first [`ExecError`] raised while compiling or running the
    /// window operator.
    pub fn execute_window(
        &self,
        input: &Plan,
        windows: &[WindowExpr],
    ) -> Result<Vec<Batch>, ExecError> {
        let mut node = self.window(input, windows)?;
        let mut batches = Vec::new();
        while let Some(batch) = node.next_batch() {
            batches.push(batch?);
        }
        Ok(batches)
    }
}

impl Default for Executor {
    fn default() -> Self {
        Self::new()
    }
}

/// State shared by every operator while a plan is compiled.
pub(crate) struct Compiler<'a> {
    providers: &'a HashMap<u32, Rc<dyn TableProvider>>,
    sinks: &'a HashMap<u32, Rc<RefCell<dyn TableSink>>>,
    indexes: &'a HashMap<u32, Rc<RefCell<dyn IndexProvider>>>,
    registry: Rc<Registry>,
    config: &'a ExecConfig,
    params: &'a [Datum],
}

impl Compiler<'_> {
    /// Compiles one plan node.
    pub fn compile_plan(&self, plan: &Plan) -> Result<Box<dyn ExecNode>, ExecError> {
        match plan {
            Plan::SeqScan(node) => operators::scan::compile(self, node),
            Plan::IndexScan(node) => operators::index::compile_index_scan(self, node),
            Plan::IndexOnlyScan(node) => operators::index::compile_index_only_scan(self, node),
            Plan::BitmapIndexScan(node) => operators::index::compile_bitmap_index_scan(self, node),
            Plan::BitmapHeapScan(node) => operators::index::compile_bitmap_heap_scan(self, node),
            Plan::Filter(node) => operators::filter::compile(self, node),
            Plan::Project(node) => operators::project::compile(self, node),
            Plan::Sort(node) => operators::sort::compile(self, node),
            Plan::Limit(node) => operators::limit::compile(self, node),
            Plan::NestedLoopJoin(node) => operators::join::compile_nested_loop(self, node),
            Plan::HashJoin(node) => operators::join::compile_hash(self, node),
            Plan::HashAggregate(node) => operators::aggregate::compile(self, node),
            Plan::Result(node) => operators::result::compile(self, node),
            Plan::Values(node) => operators::values::compile(self, node),
            Plan::Insert(node) => operators::dml::compile_insert(self, node),
            Plan::Update(node) => operators::dml::compile_update(self, node),
            Plan::Delete(node) => operators::dml::compile_delete(self, node),
            other => Err(ExecError::Unsupported(format!(
                "plan node {} is not executable",
                other.node_name()
            ))),
        }
    }

    /// Compiles an expression against a layout.
    pub fn expr(&self, layout: &Layout, expr: &Expr) -> Result<CompiledExpr, ExecError> {
        ExprCompiler::new(layout, Rc::clone(&self.registry), self.params).compile(expr)
    }

    /// Compiles an aggregate call against a layout.
    pub fn aggregate(
        &self,
        layout: &Layout,
        aggregate: &rusty_planner::query::AggregateExpr,
    ) -> Result<CompiledAggregate, ExecError> {
        ExprCompiler::new(layout, Rc::clone(&self.registry), self.params)
            .compile_aggregate(aggregate)
    }

    /// Compiles a list of aggregate expressions against a layout.
    pub fn aggregates(
        &self,
        aggregates: &[Expr],
        layout: &Layout,
    ) -> Result<Vec<CompiledAggregate>, ExecError> {
        aggregates
            .iter()
            .map(|aggregate| match aggregate {
                Expr::Aggregate(aggregate) => self.aggregate(layout, aggregate),
                other => Err(ExecError::Plan(format!(
                    "expected an aggregate expression, got type {}",
                    other.expr_type()
                ))),
            })
            .collect()
    }

    /// Compiles a window aggregate over `input`.
    pub fn compile_window(
        &self,
        input: &Plan,
        windows: &[WindowExpr],
    ) -> Result<Box<dyn ExecNode>, ExecError> {
        operators::window::compile(self, input, windows)
    }

    /// Returns the configured batch size, at least 1.
    pub fn batch_size(&self) -> usize {
        self.config.batch_size.max(1)
    }

    /// Returns the configured memory budget.
    pub fn work_mem(&self) -> Option<usize> {
        self.config.work_mem
    }

    /// Returns the function registry shared with compiled expressions.
    pub fn registry(&self) -> Rc<Registry> {
        Rc::clone(&self.registry)
    }

    /// Looks up a registered scan source.
    pub fn provider(&self, oid: Oid) -> Result<Rc<dyn TableProvider>, ExecError> {
        self.providers.get(&oid.value()).cloned().ok_or_else(|| {
            ExecError::Plan(format!("no table provider registered for relation {oid}"))
        })
    }

    /// Looks up a registered modification target.
    pub fn sink(&self, oid: Oid) -> Result<Rc<RefCell<dyn TableSink>>, ExecError> {
        self.sinks
            .get(&oid.value())
            .cloned()
            .ok_or_else(|| ExecError::Plan(format!("no table sink registered for relation {oid}")))
    }

    /// Looks up a registered index provider.
    pub fn index(&self, oid: Oid) -> Result<Rc<RefCell<dyn IndexProvider>>, ExecError> {
        self.indexes
            .get(&oid.value())
            .cloned()
            .ok_or_else(|| ExecError::Plan(format!("no index provider registered for index {oid}")))
    }

    /// Returns the MVCC snapshot from the configuration.
    pub fn snapshot(&self) -> &Snapshot {
        &self.config.snapshot
    }

    /// Computes the layout a plan node's output exposes to its parent.
    pub fn layout_of(&self, plan: &Plan) -> Result<Layout, ExecError> {
        match plan {
            Plan::SeqScan(node) => Ok(Layout::from_scan(node.rte_index, &node.schema)),
            Plan::IndexScan(node) => Ok(Layout::from_scan(node.rte_index, &node.schema)),
            Plan::IndexOnlyScan(node) => Ok(Layout::from_scan(node.rte_index, &node.schema)),
            Plan::BitmapIndexScan(_) => Ok(Layout::empty()),
            Plan::BitmapHeapScan(node) => Ok(Layout::from_scan(1, &node.schema)),
            Plan::Filter(node) => self.layout_of(&node.input),
            Plan::Project(node) => Ok(Layout::from_project(&node.schema, &node.target_list)),
            Plan::Sort(node) => self.layout_of(&node.input),
            Plan::Limit(node) => self.layout_of(&node.input),
            Plan::NestedLoopJoin(node) => Ok(Layout::concat(
                &self.layout_of(&node.left)?,
                &self.layout_of(&node.right)?,
            )),
            Plan::HashJoin(node) => {
                let (build_first, _) = self.hash_join_order(node)?;
                let build = self.layout_of(&node.build)?;
                let probe = self.layout_of(&node.probe)?;
                Ok(if build_first {
                    Layout::concat(&build, &probe)
                } else {
                    Layout::concat(&probe, &build)
                })
            }
            Plan::HashAggregate(node) => Ok(Layout::from_aggregate(
                &node.schema,
                &node.group_by,
                &node.aggregates,
            )),
            Plan::Result(_) => Ok(Layout::empty()),
            Plan::Values(_) => Ok(Layout::empty()),
            Plan::Insert(node) => Ok(Layout::from_columns(&node.columns)),
            Plan::Update(node) => self.layout_of(&node.input),
            Plan::Delete(node) => self.layout_of(&node.input),
            other => Err(ExecError::Unsupported(format!(
                "plan node {} is not executable",
                other.node_name()
            ))),
        }
    }

    /// Determines the output column order of a hash join from its schema.
    ///
    /// Returns `(build_first, output_layout)`. The planner may swap build and
    /// probe for cost reasons while the output schema keeps the syntactic
    /// left-then-right order, so the executor matches the schema against both
    /// orders.
    pub fn hash_join_order(&self, node: &HashJoin) -> Result<(bool, Layout), ExecError> {
        let build = self.layout_of(&node.build)?;
        let probe = self.layout_of(&node.probe)?;
        if schema_matches(
            &self.schema_of_layout(&build),
            &self.schema_of_layout(&probe),
            &node.schema,
        ) {
            Ok((true, Layout::concat(&build, &probe)))
        } else if schema_matches(
            &self.schema_of_layout(&probe),
            &self.schema_of_layout(&build),
            &node.schema,
        ) {
            Ok((false, Layout::concat(&probe, &build)))
        } else {
            Err(ExecError::Plan(
                "hash join schema does not match either build/probe order".into(),
            ))
        }
    }

    /// Renders a layout as plan columns (names and types only).
    fn schema_of_layout(&self, layout: &Layout) -> Vec<PlanColumn> {
        layout.as_plan_columns()
    }
}

/// Returns `true` when `first ++ second` equals `expected` column by column.
fn schema_matches(first: &[PlanColumn], second: &[PlanColumn], expected: &[PlanColumn]) -> bool {
    first.len() + second.len() == expected.len()
        && first
            .iter()
            .chain(second)
            .zip(expected)
            .all(|(actual, expected)| {
                actual.name == expected.name && actual.type_oid == expected.type_oid
            })
}

#[cfg(test)]
mod tests {
    use super::{ExecConfig, Executor, schema_matches};
    use rusty_planner::plan::PlanColumn;
    use rusty_types::oid::{OID_INT4, OID_TEXT};

    #[test]
    fn config_defaults_and_row_mode() {
        assert_eq!(ExecConfig::default().batch_size, super::DEFAULT_BATCH_SIZE);
        assert_eq!(ExecConfig::row_mode().batch_size, 1);
        assert_eq!(
            ExecConfig::with_batch_size(64).with_work_mem(1024).work_mem,
            Some(1024)
        );
    }

    #[test]
    fn executor_has_a_bootstrap_registry() {
        let executor = Executor::new();
        assert!(!executor.registry().is_empty());
        assert!(executor.config().work_mem.is_none());
    }

    #[test]
    fn schema_matching_is_order_sensitive() {
        let left = [PlanColumn::new("a", OID_INT4)];
        let right = [PlanColumn::new("b", OID_TEXT)];
        let expected = [
            PlanColumn::new("a", OID_INT4),
            PlanColumn::new("b", OID_TEXT),
        ];
        assert!(schema_matches(&left, &right, &expected));
        assert!(!schema_matches(&right, &left, &expected));
    }
}
