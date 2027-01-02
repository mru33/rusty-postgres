//! The [`ExecNode`] interface, plan compilation and the [`Executor`] entry
//! point.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rusty_catalog::Oid;
use rusty_funcs::Registry;
use rusty_mvcc::{CommandId, Snapshot, TransactionId};
use rusty_planner::plan::{HashJoin, Plan, PlanColumn};
use rusty_planner::query::{Expr, SortGroupClause, Var};
use rusty_types::datum::Datum;
use rusty_types::oid::OID_BOOL;

use crate::error::ExecError;
use crate::expr::{CompiledAggregate, CompiledExpr, ExprCompiler, Layout};
use crate::index::IndexProvider;
use crate::lock::{InMemoryLockManager, LockManager, LockMode, LockWaitPolicy};
use crate::merge::MergePlan;
use crate::metrics::{AnalyzedPlan, NodeMetrics};
use crate::operators;
use crate::operators::aggregate::{Aggregator, AggregatorConfig};
use crate::operators::window::WindowExpr;
use crate::provider::{InMemoryTable, TableProvider, TableSink};
use crate::push::{
    AggregateSink, BufferedSource, CollectSink, Pipeline, PushSink, Stage, WindowSink,
};
use crate::recursive::RecursiveCte;
use crate::subquery::{Runtime, SubplanEntry, SubqueryScope};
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

/// Evaluates calls to user-defined functions that are not in the built-in
/// registry.
pub trait UserFunctionProvider {
    /// Returns whether `name` is provided for arguments of `arg_types`.
    fn handles(&self, name: &str, arg_types: &[u32]) -> bool;
    /// Calls `name` with the already evaluated `args`.
    fn call(&self, name: &str, args: &[Datum]) -> Result<Datum, ExecError>;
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
    /// Number of parallel workers a parallel sequential scan may start. `0`
    /// or `1` runs the scan serially.
    pub parallel_workers: usize,
    /// Cooperative cancellation flag checked at batch boundaries.
    pub cancel: Option<Arc<AtomicBool>>,
}

impl ExecConfig {
    /// Returns a configuration in row mode (batch size 1).
    #[must_use]
    pub fn row_mode() -> Self {
        Self {
            batch_size: 1,
            work_mem: None,
            snapshot: default_snapshot(),
            parallel_workers: 0,
            cancel: None,
        }
    }

    /// Returns a configuration with the given batch size.
    #[must_use]
    pub fn with_batch_size(batch_size: usize) -> Self {
        Self {
            batch_size,
            work_mem: None,
            snapshot: default_snapshot(),
            parallel_workers: 0,
            cancel: None,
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

    /// Returns a configuration with `workers` parallel scan workers.
    #[must_use]
    pub fn with_parallel_workers(mut self, workers: usize) -> Self {
        self.parallel_workers = workers;
        self
    }

    /// Returns a configuration sharing `cancel` with the executor.
    #[must_use]
    pub fn with_cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = Some(cancel);
        self
    }
}

impl Default for ExecConfig {
    fn default() -> Self {
        Self {
            batch_size: DEFAULT_BATCH_SIZE,
            work_mem: None,
            snapshot: default_snapshot(),
            parallel_workers: 0,
            cancel: None,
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

/// Checks a cancellation flag before pulling from its input.
struct CancelNode {
    input: Box<dyn ExecNode>,
    flag: Arc<AtomicBool>,
}

impl ExecNode for CancelNode {
    fn schema(&self) -> &[PlanColumn] {
        self.input.schema()
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        if self.flag.load(std::sync::atomic::Ordering::Relaxed) {
            return Some(Err(ExecError::Cancelled));
        }
        self.input.next_batch()
    }
}

/// Records rows, batches and wall time for one node.
struct InstrumentedNode {
    input: Box<dyn ExecNode>,
    metrics: Rc<RefCell<NodeMetrics>>,
}

impl ExecNode for InstrumentedNode {
    fn schema(&self) -> &[PlanColumn] {
        self.input.schema()
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        let start = std::time::Instant::now();
        let result = self.input.next_batch();
        let elapsed = start.elapsed();
        let mut metrics = self.metrics.borrow_mut();
        metrics.time = metrics.time.saturating_add(elapsed);
        if let Some(Ok(batch)) = &result {
            metrics.rows = metrics.rows.saturating_add(batch.len() as u64);
            metrics.batches = metrics.batches.saturating_add(1);
        }
        drop(metrics);
        result
    }
}

thread_local! {
    static SHARED_REGISTRY: Rc<Registry> = Rc::new(Registry::bootstrap());
}

/// Returns the immutable built-in function registry shared by every executor
/// on the current thread. The registry contains only built-in definitions;
/// session functions use [`UserFunctionProvider`].
#[must_use]
pub fn shared_registry() -> Rc<Registry> {
    SHARED_REGISTRY.with(Rc::clone)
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
    user_functions: Option<Rc<dyn UserFunctionProvider>>,
    config: ExecConfig,
    params: Vec<Datum>,
    lock_manager: Rc<RefCell<dyn LockManager>>,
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
            registry: shared_registry(),
            user_functions: None,
            config,
            params: Vec::new(),
            lock_manager: Rc::new(RefCell::new(InMemoryLockManager::new())),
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

    /// Installs the callback used to evaluate user-defined function calls.
    pub fn set_user_function_provider(&mut self, provider: Rc<dyn UserFunctionProvider>) {
        self.user_functions = Some(provider);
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

    /// Registers an already shared modification target for a relation OID.
    pub fn register_shared_sink(&mut self, oid: Oid, sink: Rc<RefCell<dyn TableSink>>) {
        self.sinks.insert(oid.value(), sink);
    }

    /// Registers an index provider for an index OID.
    pub fn register_index(&mut self, oid: Oid, index: impl IndexProvider + 'static) {
        self.indexes
            .insert(oid.value(), Rc::new(RefCell::new(index)));
    }

    /// Returns a compilation context over this executor's tables.
    pub(crate) fn context(&self) -> Compiler<'_> {
        self.compiler()
    }

    /// Clones this executor with one extra table provider.
    pub(crate) fn fork_with_provider(
        &self,
        oid: Oid,
        provider: impl TableProvider + 'static,
    ) -> Self {
        let mut providers = self.providers.clone();
        providers.insert(oid.value(), Rc::new(provider));
        Self {
            providers,
            sinks: self.sinks.clone(),
            indexes: self.indexes.clone(),
            registry: Rc::clone(&self.registry),
            user_functions: self.user_functions.clone(),
            config: self.config.clone(),
            params: self.params.clone(),
            lock_manager: Rc::clone(&self.lock_manager),
        }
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
        let projected = self.projected_plan(plan);
        self.compiler().compile_plan(projected.as_ref().unwrap_or(plan))
    }

    fn projected_plan(&self, plan: &Plan) -> Option<Plan> {
        if self.config.work_mem.is_some() {
            return None;
        }
        crate::projection::prune(plan, |scan| {
            self.providers
                .get(&scan.relation_oid.value())
                .is_some_and(|provider| {
                    provider.guarantees_typed_batches() && provider.schema() == scan.schema
                })
        })
    }

    /// Builds the compilation context for this executor's configuration.
    fn compiler(&self) -> Compiler<'_> {
        self.compiler_with_metrics(None)
    }

    /// Builds a compilation context, optionally collecting metrics.
    fn compiler_with_metrics(
        &self,
        metrics: Option<Rc<crate::metrics::MetricsCollector>>,
    ) -> Compiler<'_> {
        Compiler {
            providers: &self.providers,
            sinks: &self.sinks,
            indexes: &self.indexes,
            registry: Rc::clone(&self.registry),
            user_functions: self.user_functions.clone(),
            config: &self.config,
            params: &self.params,
            subqueries: None,
            outer_bindings: &[],
            cancel: self.config.cancel.clone(),
            metrics,
            cte_cache: Rc::new(RefCell::new(HashMap::new())),
            working_table: None,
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

    /// Runs `plan` with per-node instrumentation.
    ///
    /// Returns the output batches and an [`AnalyzedPlan`] whose [`AnalyzedPlan::render`]
    /// produces PostgreSQL-style `(actual time=... rows=... loops=...)` lines
    /// plus planning/execution time and memory totals.
    ///
    /// # Errors
    ///
    /// Returns the first [`ExecError`] raised while compiling or running.
    pub fn execute_analyzed(&self, plan: &Plan) -> Result<(Vec<Batch>, AnalyzedPlan), ExecError> {
        let collector = Rc::new(crate::metrics::MetricsCollector::new());
        let compiler = self.compiler_with_metrics(Some(Rc::clone(&collector)));

        let planning_start = std::time::Instant::now();
        let projected = self.projected_plan(plan);
        let mut node = compiler.compile_plan(projected.as_ref().unwrap_or(plan))?;
        let planning_time = planning_start.elapsed();

        let execution_start = std::time::Instant::now();
        let mut batches = Vec::new();
        while let Some(batch) = node.next_batch() {
            batches.push(batch?);
        }
        let execution_time = execution_start.elapsed();
        Ok((
            batches,
            AnalyzedPlan::new(collector.snapshot(), planning_time, execution_time),
        ))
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
                Plan::WindowAgg(node) => {
                    stages.reverse();
                    let source = compiler.compile_plan(&node.input)?;
                    let buffer = Rc::new(RefCell::new(std::collections::VecDeque::new()));
                    let buffered = Box::new(BufferedSource::new(
                        Rc::clone(&buffer),
                        node.input.schema().to_vec(),
                    ));
                    let layout = compiler.layout_of(&node.input)?;
                    let windows = operators::window::planner_windows(&compiler, node)?;
                    let window_node = operators::window::compile_with_input(
                        &compiler, buffered, &layout, &windows,
                    )?;
                    let sink: Box<dyn PushSink> =
                        Box::new(WindowSink::new(window_node, buffer, stages, sink));
                    return Ok(Pipeline::new(source, Vec::new(), sink));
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
                let input_types = node
                    .input
                    .schema()
                    .iter()
                    .map(|column| column.type_oid)
                    .collect();
                let work_mem = compiler.work_mem();
                let aggregator = Aggregator::new(
                    group_expressions,
                    aggregates,
                    AggregatorConfig {
                        no_group: node.group_by.is_empty(),
                        input_types,
                        work_mem,
                        batch_size: compiler.batch_size(),
                        memory: compiler.memory_account("hash aggregate (push)", work_mem),
                        cancel: compiler.cancel_flag(),
                        registry: compiler.registry(),
                    },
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

    /// Builds `LIMIT n WITH TIES` over a sorted input.
    ///
    /// The first `n` rows are kept plus every row whose sort key peers with
    /// the last kept row. The input must already be ordered by `keys`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when `input` or a key expression cannot be
    /// compiled.
    pub fn limit_with_ties(
        &self,
        input: &Plan,
        limit: usize,
        keys: &[SortGroupClause],
    ) -> Result<Box<dyn ExecNode>, ExecError> {
        self.compiler().compile_limit_with_ties(input, limit, keys)
    }

    /// Runs [`Executor::limit_with_ties`] and collects its batches.
    ///
    /// # Errors
    ///
    /// Returns the first [`ExecError`] raised.
    pub fn execute_limit_with_ties(
        &self,
        input: &Plan,
        limit: usize,
        keys: &[SortGroupClause],
    ) -> Result<Vec<Batch>, ExecError> {
        let mut node = self.limit_with_ties(input, limit, keys)?;
        let mut batches = Vec::new();
        while let Some(batch) = node.next_batch() {
            batches.push(batch?);
        }
        Ok(batches)
    }

    /// Builds a gather node that runs `inputs` sequentially over their batches.
    ///
    /// The output schema is the first input's schema.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when an input plan cannot be compiled.
    pub fn gather(&self, inputs: &[Plan]) -> Result<Box<dyn ExecNode>, ExecError> {
        let compiler = self.compiler();
        let compiled = inputs
            .iter()
            .map(|input| compiler.compile_plan(input))
            .collect::<Result<Vec<_>, _>>()?;
        let schema = compiled
            .first()
            .map_or_else(Vec::new, |node| node.schema().to_vec());
        Ok(operators::misc::gather(schema, compiled))
    }

    /// Runs [`Executor::gather`] and collects its batches.
    ///
    /// # Errors
    ///
    /// Returns the first [`ExecError`] raised while compiling or running.
    pub fn execute_gather(&self, inputs: &[Plan]) -> Result<Vec<Batch>, ExecError> {
        let mut node = self.gather(inputs)?;
        let mut batches = Vec::new();
        while let Some(batch) = node.next_batch() {
            batches.push(batch?);
        }
        Ok(batches)
    }

    /// Registers the lock manager used by [`Executor::lock_rows_with`].
    pub fn register_lock_manager(&mut self, manager: impl LockManager + 'static) {
        self.lock_manager = Rc::new(RefCell::new(manager));
    }

    /// Builds a `FOR UPDATE NOWAIT` lock-rows operator.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when `input` cannot be compiled.
    pub fn lock_rows(&self, input: &Plan) -> Result<Box<dyn ExecNode>, ExecError> {
        self.lock_rows_with(input, LockMode::Update, LockWaitPolicy::NoWait, 1)
    }

    /// Builds a lock-rows operator with an explicit mode, wait policy and
    /// transaction id.
    ///
    /// Rows are locked in input order, each identified by its ordinal tuple
    /// id. `SKIP LOCKED` drops rows whose lock is held; `NOWAIT` reports
    /// [`ExecError::LockNotAvailable`]; `Block` waits until the holder
    /// releases the lock.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when `input` cannot be compiled.
    pub fn lock_rows_with(
        &self,
        input: &Plan,
        mode: LockMode,
        wait: LockWaitPolicy,
        xid: u32,
    ) -> Result<Box<dyn ExecNode>, ExecError> {
        let schema = input.schema().to_vec();
        let compiled = self.compiler().compile_plan(input)?;
        Ok(Box::new(operators::lock::LockRowsNode::new(
            schema,
            compiled,
            Rc::clone(&self.lock_manager),
            mode,
            wait,
            xid,
        )))
    }

    /// Runs [`Executor::lock_rows_with`] and collects its batches.
    ///
    /// # Errors
    ///
    /// Returns the first [`ExecError`] raised.
    pub fn execute_lock_rows_with(
        &self,
        input: &Plan,
        mode: LockMode,
        wait: LockWaitPolicy,
        xid: u32,
    ) -> Result<Vec<Batch>, ExecError> {
        let mut node = self.lock_rows_with(input, mode, wait, xid)?;
        let mut batches = Vec::new();
        while let Some(batch) = node.next_batch() {
            batches.push(batch?);
        }
        Ok(batches)
    }

    /// Executes a `MERGE` and returns its `RETURNING` rows.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when the target/source plans cannot run, a clause
    /// has an invalid action for its match kind, or the sink fails.
    pub fn execute_merge(&self, merge: &MergePlan) -> Result<Vec<Batch>, ExecError> {
        let runtime = self.context().runtime();
        crate::merge::execute(&runtime, merge)
    }

    /// Executes a recursive CTE.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when a term cannot run or a depth/row-count guard
    /// is exceeded.
    pub fn execute_recursive_cte(&self, cte: &RecursiveCte) -> Result<Vec<Batch>, ExecError> {
        crate::recursive::execute(self, cte)
    }
}

impl Default for Executor {
    fn default() -> Self {
        Self::new()
    }
}

/// State shared by every operator while a plan is compiled.
pub(crate) struct Compiler<'a> {
    pub providers: &'a HashMap<u32, Rc<dyn TableProvider>>,
    pub sinks: &'a HashMap<u32, Rc<RefCell<dyn TableSink>>>,
    pub indexes: &'a HashMap<u32, Rc<RefCell<dyn IndexProvider>>>,
    pub registry: Rc<Registry>,
    pub user_functions: Option<Rc<dyn UserFunctionProvider>>,
    pub config: &'a ExecConfig,
    pub params: &'a [Datum],
    pub subqueries: Option<Rc<SubqueryScope>>,
    pub outer_bindings: &'a [(Var, Datum)],
    pub cancel: Option<Arc<AtomicBool>>,
    pub metrics: Option<Rc<crate::metrics::MetricsCollector>>,
    pub cte_cache: Rc<RefCell<HashMap<usize, Vec<Batch>>>>,
    pub working_table: Option<Rc<RefCell<Vec<Vec<Datum>>>>>,
}

/// Returns [`ExecError::Cancelled`] when the flag is set.
pub(crate) fn check_cancelled(cancel: &Option<Arc<AtomicBool>>) -> Result<(), ExecError> {
    match cancel {
        Some(flag) if flag.load(std::sync::atomic::Ordering::Relaxed) => Err(ExecError::Cancelled),
        _ => Ok(()),
    }
}

impl Compiler<'_> {
    /// Returns the metric entry of the node being compiled, when metrics are
    /// collected.
    pub(crate) fn current_metric(&self) -> Option<Rc<RefCell<NodeMetrics>>> {
        self.metrics
            .as_ref()
            .and_then(|collector| collector.current())
    }

    /// Compiles one plan node, wrapping it in a cancellation check and, when
    /// metrics collection is enabled, in an instrumentation node.
    pub fn compile_plan(&self, plan: &Plan) -> Result<Box<dyn ExecNode>, ExecError> {
        self.check_cancel()?;
        let metric = match &self.metrics {
            Some(collector) => {
                let metric = collector.begin(plan.node_name());
                {
                    let mut entry = metric.borrow_mut();
                    entry.estimated_rows = plan.rows();
                    entry.estimated_width = plan.width();
                    entry.startup_cost = plan.startup_cost();
                    entry.total_cost = plan.total_cost();
                }
                Some(metric)
            }
            None => None,
        };
        let result = self.compile_plan_inner(plan);
        if let Some(collector) = &self.metrics {
            collector.end();
        }
        let node = result?;
        let node: Box<dyn ExecNode> = match &self.cancel {
            Some(flag) => Box::new(CancelNode {
                input: node,
                flag: Arc::clone(flag),
            }),
            None => node,
        };
        Ok(match metric {
            Some(metrics) => Box::new(InstrumentedNode {
                input: node,
                metrics,
            }),
            None => node,
        })
    }

    /// Compiles one plan node without the cancellation wrapper.
    fn compile_plan_inner(&self, plan: &Plan) -> Result<Box<dyn ExecNode>, ExecError> {
        match plan {
            Plan::SeqScan(node) => operators::scan::compile(self, node),
            Plan::IndexScan(node) => operators::index::compile_index_scan(self, node),
            Plan::IndexOnlyScan(node) => operators::index::compile_index_only_scan(self, node),
            Plan::BitmapIndexScan(node) => operators::index::compile_bitmap_index_scan(self, node),
            Plan::BitmapHeapScan(node) => operators::index::compile_bitmap_heap_scan(self, node),
            Plan::MergeJoin(node) => {
                if matches!(
                    node.join_type,
                    rusty_planner::query::JoinType::Semi | rusty_planner::query::JoinType::Anti
                ) {
                    let hash = HashJoin {
                        build: node.right.clone(),
                        probe: node.left.clone(),
                        join_type: node.join_type,
                        hash_condition: node.merge_clauses.clone(),
                        join_filter: node.join_filter.clone(),
                        null_aware: node.null_aware,
                        parallel_aware: false,
                        schema: node.schema.clone(),
                        stats: node.stats,
                    };
                    return operators::join::compile_hash(self, &hash);
                }
                let mut arguments: Vec<Expr> = node
                    .merge_clauses
                    .iter()
                    .map(|(left, right)| Expr::Op {
                        op: rusty_planner::query::OpKind::Eq,
                        left: Box::new(left.clone()),
                        right: Box::new(right.clone()),
                        result_type: OID_BOOL,
                    })
                    .collect();
                if let Some(filter) = &node.join_filter {
                    arguments.push(filter.clone());
                }
                let condition = match arguments.len() {
                    0 => None,
                    1 => arguments.pop(),
                    _ => Some(Expr::Bool {
                        op: rusty_planner::query::BoolOp::And,
                        args: arguments,
                    }),
                };
                let nested = rusty_planner::plan::NestedLoopJoin {
                    left: node.left.clone(),
                    right: node.right.clone(),
                    join_type: node.join_type,
                    condition,
                    schema: node.schema.clone(),
                    stats: node.stats,
                };
                operators::join::compile_nested_loop(self, &nested)
            }
            Plan::Gather(node) => {
                let config = ExecConfig {
                    parallel_workers: node.workers.max(self.config.parallel_workers),
                    ..self.config.clone()
                };
                let child = Compiler {
                    providers: self.providers,
                    sinks: self.sinks,
                    indexes: self.indexes,
                    registry: Rc::clone(&self.registry),
                    user_functions: self.user_functions.clone(),
                    config: &config,
                    params: self.params,
                    subqueries: None,
                    outer_bindings: self.outer_bindings,
                    cancel: self.cancel.clone(),
                    metrics: self.metrics.clone(),
                    cte_cache: Rc::clone(&self.cte_cache),
                    working_table: self.working_table.clone(),
                };
                child.compile_plan(&node.input)
            }
            Plan::SubqueryScan(node) => operators::misc::compile_subquery_scan(self, node),
            Plan::Unique(node) => operators::misc::compile_unique(self, node),
            Plan::SetOp(node) => operators::misc::compile_setop(self, node),
            Plan::Append(node) => operators::misc::compile_append(self, node),
            Plan::CteScan(node) => operators::cte::compile_cte_scan(self, node),
            Plan::WorkTableScan(node) => operators::cte::compile_work_table_scan(self, node),
            Plan::RecursiveUnion(node) => operators::cte::compile_recursive_union(self, node),
            Plan::SubPlan(_) | Plan::InitPlan(_) => self.compile_subplan(plan),
            Plan::Filter(node) => operators::filter::compile(self, node),
            Plan::Project(node) => operators::project::compile(self, node),
            Plan::Sort(node) => operators::sort::compile(self, node),
            Plan::Limit(node) => operators::limit::compile(self, node),
            Plan::NestedLoopJoin(node) => operators::join::compile_nested_loop(self, node),
            Plan::HashJoin(node) => operators::join::compile_hash(self, node),
            Plan::HashAggregate(node) => operators::aggregate::compile(self, node),
            Plan::Grouping(node) => operators::grouping::compile(self, node),
            Plan::Result(node) => operators::result::compile(self, node),
            Plan::Values(node) => operators::values::compile(self, node),
            Plan::FunctionScan(node) => operators::function_scan::compile(self, node),
            Plan::WindowAgg(node) => operators::misc::compile_window_agg(self, node),
            Plan::CreateTable(node) => operators::misc::compile_create_table(self, node),
            Plan::Insert(node) => operators::dml::compile_insert(self, node),
            Plan::Update(node) => operators::dml::compile_update(self, node),
            Plan::Delete(node) => operators::dml::compile_delete(self, node),
            Plan::Merge(node) => crate::merge::compile_merge(self, node),
            #[allow(unreachable_patterns)]
            other => Err(ExecError::Unsupported(format!(
                "plan node {} is not executable",
                other.node_name()
            ))),
        }
    }

    /// Returns the configured cancellation flag.
    pub fn cancel_flag(&self) -> Option<Arc<AtomicBool>> {
        self.cancel.clone()
    }

    /// Creates a memory account wired to the current node's metrics, when
    /// metrics collection is enabled.
    pub fn memory_account(&self, name: &str, limit: Option<usize>) -> crate::memory::MemoryAccount {
        match self
            .metrics
            .as_ref()
            .and_then(|collector| collector.current())
        {
            Some(metrics) => crate::memory::MemoryAccount::with_metrics(name, limit, metrics),
            None => crate::memory::MemoryAccount::new(name, limit),
        }
    }

    /// Fails with [`ExecError::Cancelled`] when the flag is set.
    pub fn check_cancel(&self) -> Result<(), ExecError> {
        check_cancelled(&self.cancel)
    }

    /// Compiles an `InitPlan`/`SubPlan` chain by registering every attached
    /// subplan and compiling the parent with that scope.
    pub fn compile_subplan(&self, plan: &Plan) -> Result<Box<dyn ExecNode>, ExecError> {
        let mut entries = Vec::new();
        let mut current = plan;
        loop {
            match current {
                Plan::InitPlan(node) => {
                    entries.push(SubplanEntry {
                        id: node.id,
                        kind: node.kind,
                        plan: (*node.subplan).clone(),
                        params: Vec::new(),
                    });
                    current = &node.parent;
                }
                Plan::SubPlan(node) => {
                    entries.push(SubplanEntry {
                        id: node.id,
                        kind: node.kind,
                        plan: (*node.subplan).clone(),
                        params: node.params.clone(),
                    });
                    current = &node.parent;
                }
                _ => break,
            }
        }
        let scope = Rc::new(SubqueryScope::new(entries, self.runtime()));
        let inner = Compiler {
            providers: self.providers,
            sinks: self.sinks,
            indexes: self.indexes,
            registry: Rc::clone(&self.registry),
            user_functions: self.user_functions.clone(),
            config: self.config,
            params: self.params,
            subqueries: Some(scope),
            outer_bindings: self.outer_bindings,
            cancel: self.cancel.clone(),
            metrics: self.metrics.clone(),
            cte_cache: Rc::clone(&self.cte_cache),
            working_table: self.working_table.clone(),
        };
        inner.compile_plan(current)
    }

    /// Snapshots the executor context for nested plan execution.
    pub fn runtime(&self) -> Runtime {
        Runtime {
            providers: self.providers.clone(),
            sinks: self.sinks.clone(),
            indexes: self.indexes.clone(),
            registry: Rc::clone(&self.registry),
            user_functions: self.user_functions.clone(),
            config: self.config.clone(),
            params: self.params.to_vec(),
        }
    }

    /// Compiles an expression against a layout.
    pub fn expr(&self, layout: &Layout, expr: &Expr) -> Result<CompiledExpr, ExecError> {
        ExprCompiler::new(layout, Rc::clone(&self.registry), self.params)
            .with_user_functions(self.user_functions.clone())
            .with_context(self.subqueries.clone(), self.outer_bindings)
            .compile(expr)
    }

    /// Compiles an aggregate call against a layout.
    pub fn aggregate(
        &self,
        layout: &Layout,
        aggregate: &rusty_planner::query::AggregateExpr,
    ) -> Result<CompiledAggregate, ExecError> {
        ExprCompiler::new(layout, Rc::clone(&self.registry), self.params)
            .with_user_functions(self.user_functions.clone())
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

    /// Compiles `LIMIT n WITH TIES` over a sorted input.
    pub fn compile_limit_with_ties(
        &self,
        input: &Plan,
        limit: usize,
        keys: &[SortGroupClause],
    ) -> Result<Box<dyn ExecNode>, ExecError> {
        operators::limit::compile_with_ties(self, input, limit, keys)
    }

    /// Returns the configured batch size, at least 1.
    pub fn batch_size(&self) -> usize {
        self.config.batch_size.max(1)
    }

    /// Returns the configured memory budget.
    pub fn work_mem(&self) -> Option<usize> {
        self.config.work_mem
    }

    /// Returns the configured number of parallel scan workers.
    pub fn parallel_workers(&self) -> usize {
        self.config.parallel_workers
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
            Plan::MergeJoin(node) => match node.join_type {
                rusty_planner::query::JoinType::Semi | rusty_planner::query::JoinType::Anti => {
                    self.layout_of(&node.left)
                }
                _ => Ok(Layout::concat(
                    &self.layout_of(&node.left)?,
                    &self.layout_of(&node.right)?,
                )),
            },
            Plan::Gather(node) => self.layout_of(&node.input),
            Plan::SubqueryScan(node) => Ok(Layout::from_scan(node.rte_index, &node.schema)),
            Plan::Unique(node) => self.layout_of(&node.input),
            Plan::SetOp(node) => Ok(Layout::from_columns(&node.schema)),
            Plan::Append(node) => Ok(Layout::from_columns(&node.schema)),
            Plan::CteScan(node) => Ok(Layout::from_scan(1, &node.schema)),
            Plan::WorkTableScan(node) => Ok(Layout::from_scan(1, &node.schema)),
            Plan::RecursiveUnion(node) => Ok(Layout::from_columns(&node.schema)),
            Plan::SubPlan(node) => self.layout_of(&node.parent),
            Plan::InitPlan(node) => self.layout_of(&node.parent),
            Plan::Filter(node) => self.layout_of(&node.input),
            Plan::Project(node) => Ok(Layout::from_project(&node.schema, &node.target_list)),
            Plan::Sort(node) => self.layout_of(&node.input),
            Plan::Limit(node) => self.layout_of(&node.input),
            Plan::NestedLoopJoin(node) => Ok(Layout::concat(
                &self.layout_of(&node.left)?,
                &self.layout_of(&node.right)?,
            )),
            Plan::HashJoin(node) => {
                let build = self.layout_of(&node.build)?;
                let probe = self.layout_of(&node.probe)?;
                if matches!(
                    node.join_type,
                    rusty_planner::query::JoinType::Semi | rusty_planner::query::JoinType::Anti
                ) {
                    return Ok(probe);
                }
                let (build_first, _) = self.hash_join_order(node)?;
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
            Plan::Grouping(node) => Ok(Layout::from_grouping(node)),
            Plan::Result(_) => Ok(Layout::empty()),
            Plan::Values(node) => Ok(Layout::from_columns(&node.schema)),
            Plan::FunctionScan(node) => Ok(Layout::from_scan(node.rte_index, &node.schema)),
            Plan::WindowAgg(node) => {
                let input = self.layout_of(&node.input)?;
                Ok(Layout::from_window_agg(&input, node))
            }
            Plan::CreateTable(node) => Ok(Layout::from_columns(&node.columns)),
            Plan::Insert(node) => Ok(Layout::from_columns(&node.columns)),
            Plan::Update(node) => self.layout_of(&node.input),
            Plan::Delete(node) => self.layout_of(&node.input),
            Plan::Merge(node) => Ok(Layout::from_columns(&node.schema)),
            #[allow(unreachable_patterns)]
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
        if matches!(
            node.join_type,
            rusty_planner::query::JoinType::Semi | rusty_planner::query::JoinType::Anti
        ) {
            if schema_matches(&self.schema_of_layout(&probe), &[], &node.schema) {
                return Ok((true, Layout::concat(&build, &probe)));
            }
            return Err(ExecError::Plan(
                "hash join schema does not match either build/probe order".into(),
            ));
        }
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
