//! The physical plan tree.
//!
//! [`Plan`] is the executor-facing output of the planner. Every node exposes
//! its output schema ([`Plan::schema`]), estimated row count
//! ([`Plan::rows`]) and cost ([`Plan::startup_cost`]/[`Plan::total_cost`]).
//! Costs use PostgreSQL's units: one sequential page fetch is `1.0`.

use rusty_catalog::Oid;

use crate::cost::Cost;
use crate::index::PathKey;
use crate::query::{Assignment, Expr, JoinType, JsonRecordCall, SortGroupClause, TargetEntry};

/// One column of a plan node's output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanColumn {
    /// Column name.
    pub name: String,
    /// Column type OID.
    pub type_oid: u32,
}

impl PlanColumn {
    /// Creates a plan column.
    #[must_use]
    pub fn new(name: impl Into<String>, type_oid: u32) -> Self {
        Self {
            name: name.into(),
            type_oid,
        }
    }
}

/// Estimated cost, cardinality and width of one plan node.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NodeStats {
    /// Startup and total cost.
    pub cost: Cost,
    /// Estimated output rows.
    pub rows: f64,
    /// Estimated average row width in bytes.
    pub width: u32,
}

impl NodeStats {
    /// Creates node statistics.
    #[must_use]
    pub const fn new(cost: Cost, rows: f64, width: u32) -> Self {
        Self { cost, rows, width }
    }
}

/// A sequential heap scan, optionally with a pushed-down filter.
#[derive(Debug, Clone, PartialEq)]
pub struct SeqScan {
    /// 1-based range-table index of the scanned relation.
    pub rte_index: usize,
    /// Effective alias shown by `EXPLAIN`.
    pub alias: String,
    /// Catalog relation name.
    pub relation_name: String,
    /// Relation OID.
    pub relation_oid: Oid,
    /// Filter pushed into the scan.
    pub filter: Option<Expr>,
    /// Whether the scan is parallel-aware (executed under a `Gather`).
    pub parallel_aware: bool,
    /// Output schema (all visible columns).
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// An index scan over one relation.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexScan {
    /// 1-based range-table index.
    pub rte_index: usize,
    /// Effective alias.
    pub alias: String,
    /// Catalog relation name.
    pub relation_name: String,
    /// Relation OID.
    pub relation_oid: Oid,
    /// Index name.
    pub index_name: String,
    /// Index OID.
    pub index_oid: Oid,
    /// Conditions evaluated by the index.
    pub index_cond: Vec<Expr>,
    /// Residual filter evaluated after the index fetch.
    pub filter: Option<Expr>,
    /// Ordering produced by the index.
    pub pathkeys: Vec<PathKey>,
    /// Output schema.
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// An index-only scan: every referenced column comes from the index.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexOnlyScan {
    /// 1-based range-table index.
    pub rte_index: usize,
    /// Effective alias.
    pub alias: String,
    /// Catalog relation name.
    pub relation_name: String,
    /// Relation OID.
    pub relation_oid: Oid,
    /// Index name.
    pub index_name: String,
    /// Index OID.
    pub index_oid: Oid,
    /// Conditions evaluated by the index.
    pub index_cond: Vec<Expr>,
    /// Residual filter.
    pub filter: Option<Expr>,
    /// Ordering produced by the index.
    pub pathkeys: Vec<PathKey>,
    /// Estimated heap fetches for tuple visibility.
    pub heap_fetches: f64,
    /// Output schema.
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// The index half of a bitmap scan.
#[derive(Debug, Clone, PartialEq)]
pub struct BitmapIndexScan {
    /// Index name.
    pub index_name: String,
    /// Index OID.
    pub index_oid: Oid,
    /// Conditions evaluated by the index.
    pub index_cond: Vec<Expr>,
    /// Cost and cardinality of the produced bitmap entries.
    pub stats: NodeStats,
}

/// The heap half of a bitmap scan.
#[derive(Debug, Clone, PartialEq)]
pub struct BitmapHeapScan {
    /// The bitmap index scan producing tuple locations.
    pub input: Box<Plan>,
    /// Effective alias.
    pub alias: String,
    /// Catalog relation name.
    pub relation_name: String,
    /// Relation OID.
    pub relation_oid: Oid,
    /// Conditions rechecked against the heap tuple.
    pub recheck_cond: Option<Expr>,
    /// Residual filter.
    pub filter: Option<Expr>,
    /// Output schema.
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A scan over a subquery in `FROM`.
#[derive(Debug, Clone, PartialEq)]
pub struct SubqueryScan {
    /// 1-based range-table index of the subquery entry.
    pub rte_index: usize,
    /// Effective alias.
    pub alias: String,
    /// The subquery's plan.
    pub subplan: Box<Plan>,
    /// Predicate applied to the subquery output.
    pub filter: Option<Expr>,
    /// Whether the subquery references an enclosing query.
    pub correlated: bool,
    /// Outer variables the subquery needs, when correlated.
    pub params: Vec<crate::query::Var>,
    /// Output schema.
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A deduplication node used by `DISTINCT ON`.
#[derive(Debug, Clone, PartialEq)]
pub struct Unique {
    /// Input plan, expected to be sorted on `keys`.
    pub input: Box<Plan>,
    /// Deduplication keys.
    pub keys: Vec<SortGroupClause>,
    /// Output schema.
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// The strategy chosen for a set operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOpStrategy {
    /// Hash the inputs and combine with a hash table.
    Hash,
    /// Sort both inputs and merge them.
    Sorted,
}

/// A set operation node (`UNION`/`INTERSECT`/`EXCEPT`, with or without `ALL`).
#[derive(Debug, Clone, PartialEq)]
pub struct SetOpPlan {
    /// Which set operation.
    pub op: crate::query::SetOperationKind,
    /// Whether duplicates are kept.
    pub all: bool,
    /// Which physical strategy was chosen.
    pub strategy: SetOpStrategy,
    /// Ordering produced by the node (non-empty for the sorted strategy).
    pub pathkeys: Vec<PathKey>,
    /// Left input.
    pub left: Box<Plan>,
    /// Right input.
    pub right: Box<Plan>,
    /// Output schema.
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// An append node used for `UNION ALL`.
#[derive(Debug, Clone, PartialEq)]
pub struct AppendPlan {
    /// Input plans in order.
    pub inputs: Vec<Plan>,
    /// Output schema.
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A correlated subplan attached to a parent plan.
#[derive(Debug, Clone, PartialEq)]
pub struct SubPlan {
    /// 1-based subplan number.
    pub id: usize,
    /// What the subplan computes.
    pub kind: crate::query::SubPlanKind,
    /// The subquery plan.
    pub subplan: Box<Plan>,
    /// Outer variables passed into the subplan.
    pub params: Vec<crate::query::Var>,
    /// The plan that uses the subplan's result.
    pub parent: Box<Plan>,
    /// Cost and cardinality (that of the parent).
    pub stats: NodeStats,
}

/// An uncorrelated subplan evaluated once before its parent.
#[derive(Debug, Clone, PartialEq)]
pub struct InitPlan {
    /// 1-based subplan number.
    pub id: usize,
    /// What the subplan computes.
    pub kind: crate::query::SubPlanKind,
    /// The subquery plan.
    pub subplan: Box<Plan>,
    /// The plan that uses the subplan's result.
    pub parent: Box<Plan>,
    /// Cost and cardinality (that of the parent).
    pub stats: NodeStats,
}

/// A filter node that could not be pushed into a scan or join.
#[derive(Debug, Clone, PartialEq)]
pub struct Filter {
    /// Input plan.
    pub input: Box<Plan>,
    /// Predicate to evaluate.
    pub predicate: Expr,
    /// Output schema (same as the input).
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A projection of the target list.
#[derive(Debug, Clone, PartialEq)]
pub struct Project {
    /// Input plan.
    pub input: Box<Plan>,
    /// Expressions to compute.
    pub target_list: Vec<TargetEntry>,
    /// Output schema.
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A sort node.
#[derive(Debug, Clone, PartialEq)]
pub struct Sort {
    /// Input plan.
    pub input: Box<Plan>,
    /// Sort keys.
    pub sort_keys: Vec<SortGroupClause>,
    /// Output schema (same as the input).
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A `LIMIT`/`OFFSET` node.
#[derive(Debug, Clone, PartialEq)]
pub struct Limit {
    /// Input plan.
    pub input: Box<Plan>,
    /// Maximum number of rows, if any.
    pub limit: Option<i64>,
    /// Number of rows to skip.
    pub offset: i64,
    /// Output schema (same as the input).
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A nested-loop join.
#[derive(Debug, Clone, PartialEq)]
pub struct NestedLoopJoin {
    /// Outer (left) input.
    pub left: Box<Plan>,
    /// Inner (right) input, rescanned for every outer row.
    pub right: Box<Plan>,
    /// The join type.
    pub join_type: JoinType,
    /// Optional join condition.
    pub condition: Option<Expr>,
    /// Output schema.
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A hash join with a designated build and probe side.
#[derive(Debug, Clone, PartialEq)]
pub struct HashJoin {
    /// The side hashed into the hash table.
    pub build: Box<Plan>,
    /// The side streamed against the hash table.
    pub probe: Box<Plan>,
    /// The join type.
    pub join_type: JoinType,
    /// Equality pairs `(probe expr, build expr)`.
    pub hash_condition: Vec<(Expr, Expr)>,
    /// Conditions evaluated after the hash match.
    pub join_filter: Option<Expr>,
    /// Whether this anti join implements the null-aware `NOT IN` test: drop
    /// outer rows with a NULL key and return nothing when the inner side has
    /// a NULL key.
    pub null_aware: bool,
    /// Whether the join is parallel-aware (executed under a `Gather`).
    pub parallel_aware: bool,
    /// Output schema.
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A merge join over two sorted inputs.
#[derive(Debug, Clone, PartialEq)]
pub struct MergeJoin {
    /// Left (outer) input.
    pub left: Box<Plan>,
    /// Right (inner) input.
    pub right: Box<Plan>,
    /// The join type.
    pub join_type: JoinType,
    /// Merge keys as `(left expression, right expression)` pairs.
    pub merge_clauses: Vec<(Expr, Expr)>,
    /// Conditions evaluated after the merge match.
    pub join_filter: Option<Expr>,
    /// Whether an anti join implements the null-aware `NOT IN` test.
    pub null_aware: bool,
    /// Output schema.
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A gather node collecting rows from parallel workers.
#[derive(Debug, Clone, PartialEq)]
pub struct Gather {
    /// The parallel-aware input plan.
    pub input: Box<Plan>,
    /// Number of workers planned.
    pub workers: usize,
    /// Whether only one worker produces rows (order preserving).
    pub single_copy: bool,
    /// Output schema (same as the input).
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A node that materializes `GROUPING()` bitmasks for grouping-set output.
#[derive(Debug, Clone, PartialEq)]
pub struct GroupingPlan {
    /// Input plan (the per-set aggregate or append).
    pub input: Box<Plan>,
    /// Grouping expressions, in output order (the mask bit order).
    pub group_by: Vec<Expr>,
    /// One mask per input branch: bit `len - 1 - i` is set when
    /// `group_by[i]` was aggregated away in that grouping set.
    pub set_masks: Vec<u32>,
    /// Aggregate expressions carried by each branch.
    pub aggregates: Vec<Expr>,
    /// Output schema: input columns plus a `grouping` integer column.
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A `MERGE` node.
#[derive(Debug, Clone, PartialEq)]
pub struct MergePlan {
    /// Target relation name.
    pub relation_name: String,
    /// Target relation OID.
    pub relation_oid: Oid,
    /// Plan of the target/source join.
    pub input: Box<Plan>,
    /// The `ON` condition.
    pub on: Expr,
    /// Resolved `WHEN` clauses.
    pub whens: Vec<crate::query::MergeWhenPlan>,
    /// `RETURNING` expressions.
    pub returning: Vec<TargetEntry>,
    /// Output schema.
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// Default recursion guard for recursive CTEs.
pub const DEFAULT_RECURSION_DEPTH: usize = 100;

/// A scan of a materialized common table expression.
#[derive(Debug, Clone, PartialEq)]
pub struct CteScanPlan {
    /// Position of the CTE in its query's CTE list.
    pub cte_index: usize,
    /// CTE name.
    pub name: String,
    /// Plan of the CTE body (computed once per materialized CTE).
    pub subplan: Box<Plan>,
    /// Output schema.
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A scan of the working table inside a recursive CTE.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkTableScanPlan {
    /// Position of the CTE in its query's CTE list.
    pub cte_index: usize,
    /// CTE name.
    pub name: String,
    /// Output schema.
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A recursive union of a seed term and a recursive term.
#[derive(Debug, Clone, PartialEq)]
pub struct RecursiveUnionPlan {
    /// Non-recursive seed term.
    pub seed: Box<Plan>,
    /// Scan of the working table inside the recursive term.
    pub working_table: Box<Plan>,
    /// Recursive term.
    pub recursive_term: Box<Plan>,
    /// Whether the union keeps duplicate rows (`UNION ALL`) instead of
    /// deduplicating (`UNION`).
    pub all: bool,
    /// Maximum number of iterations before the union stops.
    pub max_depth: usize,
    /// Output schema.
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A hash aggregation.
#[derive(Debug, Clone, PartialEq)]
pub struct HashAggregate {
    /// Input plan.
    pub input: Box<Plan>,
    /// Grouping expressions (empty for a scalar aggregate).
    pub group_by: Vec<Expr>,
    /// Aggregate expressions computed.
    pub aggregates: Vec<Expr>,
    /// Output schema: group columns followed by aggregate columns.
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A result node: one row, optionally filtered, for `SELECT` without `FROM`.
#[derive(Debug, Clone, PartialEq)]
pub struct ResultPlan {
    /// Whether the node produces exactly one row before filtering.
    pub one_row: bool,
    /// Optional filter.
    pub filter: Option<Expr>,
    /// Target list computed by the node.
    pub target_list: Vec<TargetEntry>,
    /// Output schema.
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A `VALUES` scan.
#[derive(Debug, Clone, PartialEq)]
pub struct ValuesPlan {
    /// One expression list per row.
    pub rows: Vec<Vec<Expr>>,
    /// Output schema.
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// One set-returning function call evaluated by a [`FunctionScanPlan`].
#[derive(Debug, Clone, PartialEq)]
pub struct FunctionCallPlan {
    /// Function name.
    pub name: String,
    /// Argument expressions, already analyzed (outer references keep their
    /// `varlevelsup`).
    pub args: Vec<Expr>,
    /// JSON record conversion when this call is one of the record functions.
    pub record: Option<JsonRecordCall>,
}

/// A scan of set-returning functions in `FROM`, evaluated when the node runs.
///
/// The node is re-executed per outer row when it is correlated.
#[derive(Debug, Clone, PartialEq)]
pub struct FunctionScanPlan {
    /// 1-based range-table index.
    pub rte_index: usize,
    /// Effective alias shown by `EXPLAIN`.
    pub alias: String,
    /// Function calls, in `ROWS FROM` order.
    pub functions: Vec<FunctionCallPlan>,
    /// Whether `WITH ORDINALITY` was written.
    pub with_ordinality: bool,
    /// Outer variables the scan needs, when correlated.
    pub params: Vec<crate::query::Var>,
    /// Output schema.
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// One window function computed by a [`WindowAggPlan`].
#[derive(Debug, Clone, PartialEq)]
pub struct WindowFuncPlan {
    /// Function name.
    pub name: String,
    /// Argument expressions.
    pub args: Vec<Expr>,
    /// Optional `FILTER (WHERE ...)` expression.
    pub filter: Option<Box<Expr>>,
    /// Whether the argument was `*`.
    pub star: bool,
    /// The function's frame.
    pub frame: crate::query::WindowFrame,
    /// Executor-facing frame operators.
    pub frame_descriptor: crate::query::FrameDescriptor,
    /// Result type OID.
    pub result_type: u32,
}

/// A window aggregation node.
///
/// Functions that share partition keys, order keys and frame are computed by
/// one node; different specifications chain additional `WindowAgg` nodes.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowAggPlan {
    /// Input plan.
    pub input: Box<Plan>,
    /// `PARTITION BY` expressions.
    pub partition_by: Vec<Expr>,
    /// `ORDER BY` keys inside the window.
    pub order_by: Vec<SortGroupClause>,
    /// Window functions computed here.
    pub functions: Vec<WindowFuncPlan>,
    /// Output schema: input columns followed by one column per function.
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A `CREATE TABLE` utility node.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTablePlan {
    /// Relation name.
    pub relation_name: String,
    /// Target schema name.
    pub namespace_name: String,
    /// Access method (`heap` by default).
    pub access_method: String,
    /// Column names and types.
    pub columns: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// An `INSERT` node.
#[derive(Debug, Clone, PartialEq)]
pub struct InsertPlan {
    /// Target relation name.
    pub relation_name: String,
    /// Target relation OID.
    pub relation_oid: Oid,
    /// Target columns.
    pub columns: Vec<PlanColumn>,
    /// Plan producing the rows to insert.
    pub source: Box<Plan>,
    /// Optional `ON CONFLICT` clause.
    pub on_conflict: Option<crate::query::OnConflictPlan>,
    /// `RETURNING` expressions.
    pub returning: Vec<TargetEntry>,
    /// Cost and cardinality (rows inserted).
    pub stats: NodeStats,
}

/// An `UPDATE` node.
#[derive(Debug, Clone, PartialEq)]
pub struct UpdatePlan {
    /// Target relation name.
    pub relation_name: String,
    /// Target relation OID.
    pub relation_oid: Oid,
    /// Assignments to apply.
    pub assignments: Vec<Assignment>,
    /// Plan producing the rows to update.
    pub input: Box<Plan>,
    /// `RETURNING` expressions.
    pub returning: Vec<TargetEntry>,
    /// Cost and cardinality (rows updated).
    pub stats: NodeStats,
}

/// A `DELETE` node.
#[derive(Debug, Clone, PartialEq)]
pub struct DeletePlan {
    /// Target relation name.
    pub relation_name: String,
    /// Target relation OID.
    pub relation_oid: Oid,
    /// Plan producing the rows to delete.
    pub input: Box<Plan>,
    /// `RETURNING` expressions.
    pub returning: Vec<TargetEntry>,
    /// Cost and cardinality (rows deleted).
    pub stats: NodeStats,
}

/// A `CREATE SCHEMA` utility node.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateSchemaPlan {
    /// Schema name.
    pub name: String,
    /// Whether `IF NOT EXISTS` was written.
    pub if_not_exists: bool,
    /// Optional authorization role.
    pub authorization: Option<String>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A `CREATE VIEW` utility node.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateViewPlan {
    /// View name.
    pub name: String,
    /// Target schema name.
    pub namespace_name: String,
    /// Whether `OR REPLACE` was written.
    pub or_replace: bool,
    /// The analyzed view query.
    pub query: Box<crate::query::SelectQuery>,
    /// Output columns.
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A `CREATE INDEX` utility node.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateIndexPlan {
    /// Index name.
    pub name: String,
    /// Relation name.
    pub relation_name: String,
    /// Relation OID.
    pub relation_oid: Oid,
    /// Whether the index is unique.
    pub unique: bool,
    /// Whether `CONCURRENTLY` was written.
    pub concurrent: bool,
    /// Whether `IF NOT EXISTS` was written.
    pub if_not_exists: bool,
    /// Access method.
    pub access_method: String,
    /// Indexed column/expression names.
    pub columns: Vec<String>,
    /// Whether a predicate was supplied.
    pub has_predicate: bool,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A `CREATE SEQUENCE` utility node.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateSequencePlan {
    /// Sequence name.
    pub name: String,
    /// Target schema name.
    pub namespace_name: String,
    /// Whether `IF NOT EXISTS` was written.
    pub if_not_exists: bool,
    /// Whether the sequence is temporary.
    pub temporary: bool,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A `CREATE TYPE` utility node.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTypePlan {
    /// Type name.
    pub name: String,
    /// Target schema name.
    pub namespace_name: String,
    /// Enum labels.
    pub labels: Vec<String>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A `CREATE DOMAIN` utility node.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateDomainPlan {
    /// Domain name.
    pub name: String,
    /// Target schema name.
    pub namespace_name: String,
    /// Base type OID.
    pub base_type_oid: u32,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A `DROP` utility node.
#[derive(Debug, Clone, PartialEq)]
pub struct DropObjectPlan {
    /// Object kind.
    pub kind: crate::query::DropObjectKind,
    /// Whether `IF EXISTS` was written.
    pub if_exists: bool,
    /// Target names.
    pub names: Vec<String>,
    /// Whether `CASCADE` was written.
    pub cascade: bool,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A `TRUNCATE` utility node.
#[derive(Debug, Clone, PartialEq)]
pub struct TruncatePlan {
    /// Target relation names.
    pub relation_names: Vec<String>,
    /// Target relation OIDs.
    pub relation_oids: Vec<Oid>,
    /// Whether `CASCADE` was written.
    pub cascade: bool,
    /// `RESTART IDENTITY` / `CONTINUE IDENTITY` choice.
    pub restart_identity: Option<bool>,
    /// Cost and cardinality.
    pub stats: NodeStats,
}

/// A planned query tree node.
#[derive(Debug, Clone, PartialEq)]
pub enum Plan {
    /// Sequential scan.
    SeqScan(SeqScan),
    /// Index scan.
    IndexScan(IndexScan),
    /// Index-only scan.
    IndexOnlyScan(IndexOnlyScan),
    /// Bitmap index scan.
    BitmapIndexScan(BitmapIndexScan),
    /// Bitmap heap scan.
    BitmapHeapScan(BitmapHeapScan),
    /// Scan over a subquery in `FROM`.
    SubqueryScan(SubqueryScan),
    /// `DISTINCT ON` deduplication.
    Unique(Unique),
    /// Set operation.
    SetOp(SetOpPlan),
    /// Append (`UNION ALL`).
    Append(AppendPlan),
    /// Correlated subplan.
    SubPlan(SubPlan),
    /// Uncorrelated subplan.
    InitPlan(InitPlan),
    /// Standalone filter.
    Filter(Filter),
    /// Projection.
    Project(Project),
    /// Sort.
    Sort(Sort),
    /// Limit/offset.
    Limit(Limit),
    /// Nested-loop join.
    NestedLoopJoin(NestedLoopJoin),
    /// Hash join.
    HashJoin(HashJoin),
    /// Merge join.
    MergeJoin(MergeJoin),
    /// Gather from parallel workers.
    Gather(Gather),
    /// Hash aggregation.
    HashAggregate(HashAggregate),
    /// `GROUPING()` bitmask materialization.
    Grouping(GroupingPlan),
    /// Scan of a materialized CTE.
    CteScan(CteScanPlan),
    /// Scan of a recursive CTE's working table.
    WorkTableScan(WorkTableScanPlan),
    /// Recursive union for a recursive CTE.
    RecursiveUnion(RecursiveUnionPlan),
    /// One-row result.
    Result(ResultPlan),
    /// Values scan.
    Values(ValuesPlan),
    /// Set-returning function scan.
    FunctionScan(FunctionScanPlan),
    /// Window aggregation.
    WindowAgg(WindowAggPlan),
    /// Create table.
    CreateTable(CreateTablePlan),
    /// Create schema.
    CreateSchema(CreateSchemaPlan),
    /// Create view.
    CreateView(CreateViewPlan),
    /// Create index.
    CreateIndex(CreateIndexPlan),
    /// Create sequence.
    CreateSequence(CreateSequencePlan),
    /// Create type.
    CreateType(CreateTypePlan),
    /// Create domain.
    CreateDomain(CreateDomainPlan),
    /// Drop object.
    DropObject(DropObjectPlan),
    /// Truncate.
    Truncate(TruncatePlan),
    /// Insert.
    Insert(InsertPlan),
    /// Update.
    Update(UpdatePlan),
    /// Delete.
    Delete(DeletePlan),
    /// Merge.
    Merge(MergePlan),
}

impl Plan {
    /// Returns the node's output schema.
    #[must_use]
    pub fn schema(&self) -> &[PlanColumn] {
        match self {
            Self::SeqScan(node) => &node.schema,
            Self::IndexScan(node) => &node.schema,
            Self::IndexOnlyScan(node) => &node.schema,
            Self::BitmapIndexScan(_) => &[],
            Self::BitmapHeapScan(node) => &node.schema,
            Self::SubqueryScan(node) => &node.schema,
            Self::Unique(node) => &node.schema,
            Self::SetOp(node) => &node.schema,
            Self::Append(node) => &node.schema,
            Self::SubPlan(node) => node.parent.schema(),
            Self::InitPlan(node) => node.parent.schema(),
            Self::Filter(node) => &node.schema,
            Self::Project(node) => &node.schema,
            Self::Sort(node) => &node.schema,
            Self::Limit(node) => &node.schema,
            Self::NestedLoopJoin(node) => &node.schema,
            Self::HashJoin(node) => &node.schema,
            Self::MergeJoin(node) => &node.schema,
            Self::Gather(node) => &node.schema,
            Self::HashAggregate(node) => &node.schema,
            Self::Grouping(node) => &node.schema,
            Self::CteScan(node) => &node.schema,
            Self::WorkTableScan(node) => &node.schema,
            Self::RecursiveUnion(node) => &node.schema,
            Self::Result(node) => &node.schema,
            Self::Values(node) => &node.schema,
            Self::FunctionScan(node) => &node.schema,
            Self::WindowAgg(node) => &node.schema,
            Self::CreateTable(node) => &node.columns,
            Self::CreateSchema(_)
            | Self::CreateIndex(_)
            | Self::CreateSequence(_)
            | Self::CreateType(_)
            | Self::CreateDomain(_)
            | Self::DropObject(_)
            | Self::Truncate(_) => &[],
            Self::CreateView(node) => &node.schema,
            Self::Insert(node) => &node.columns,
            Self::Update(node) => node.input.schema(),
            Self::Delete(node) => node.input.schema(),
            Self::Merge(node) => &node.schema,
        }
    }

    /// Returns the node's estimated output rows.
    #[must_use]
    pub fn rows(&self) -> f64 {
        self.stats().rows
    }

    /// Returns the node's estimated average row width.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.stats().width
    }

    /// Returns the node's startup cost.
    #[must_use]
    pub fn startup_cost(&self) -> f64 {
        self.stats().cost.startup
    }

    /// Returns the node's total cost.
    #[must_use]
    pub fn total_cost(&self) -> f64 {
        self.stats().cost.total
    }

    /// Returns the node's cost pair.
    #[must_use]
    pub fn cost(&self) -> Cost {
        self.stats().cost
    }

    /// Returns the node's statistics.
    #[must_use]
    pub fn stats(&self) -> NodeStats {
        match self {
            Self::SeqScan(node) => node.stats,
            Self::IndexScan(node) => node.stats,
            Self::IndexOnlyScan(node) => node.stats,
            Self::BitmapIndexScan(node) => node.stats,
            Self::BitmapHeapScan(node) => node.stats,
            Self::SubqueryScan(node) => node.stats,
            Self::Unique(node) => node.stats,
            Self::SetOp(node) => node.stats,
            Self::Append(node) => node.stats,
            Self::SubPlan(node) => node.stats,
            Self::InitPlan(node) => node.stats,
            Self::Filter(node) => node.stats,
            Self::Project(node) => node.stats,
            Self::Sort(node) => node.stats,
            Self::Limit(node) => node.stats,
            Self::NestedLoopJoin(node) => node.stats,
            Self::HashJoin(node) => node.stats,
            Self::MergeJoin(node) => node.stats,
            Self::Gather(node) => node.stats,
            Self::HashAggregate(node) => node.stats,
            Self::Grouping(node) => node.stats,
            Self::CteScan(node) => node.stats,
            Self::WorkTableScan(node) => node.stats,
            Self::RecursiveUnion(node) => node.stats,
            Self::Result(node) => node.stats,
            Self::Values(node) => node.stats,
            Self::FunctionScan(node) => node.stats,
            Self::WindowAgg(node) => node.stats,
            Self::CreateTable(node) => node.stats,
            Self::CreateSchema(node) => node.stats,
            Self::CreateView(node) => node.stats,
            Self::CreateIndex(node) => node.stats,
            Self::CreateSequence(node) => node.stats,
            Self::CreateType(node) => node.stats,
            Self::CreateDomain(node) => node.stats,
            Self::DropObject(node) => node.stats,
            Self::Truncate(node) => node.stats,
            Self::Insert(node) => node.stats,
            Self::Update(node) => node.stats,
            Self::Delete(node) => node.stats,
            Self::Merge(node) => node.stats,
        }
    }

    /// Returns the node's `EXPLAIN` label without relation decoration.
    #[must_use]
    pub const fn node_name(&self) -> &'static str {
        match self {
            Self::SeqScan(_) => "Seq Scan",
            Self::IndexScan(_) => "Index Scan",
            Self::IndexOnlyScan(_) => "Index Only Scan",
            Self::BitmapIndexScan(_) => "Bitmap Index Scan",
            Self::BitmapHeapScan(_) => "Bitmap Heap Scan",
            Self::SubqueryScan(_) => "Subquery Scan",
            Self::Unique(_) => "Unique",
            Self::SetOp(_) => "SetOp",
            Self::Append(_) => "Append",
            Self::SubPlan(_) => "SubPlan",
            Self::InitPlan(_) => "InitPlan",
            Self::Filter(_) => "Filter",
            Self::Project(_) => "Project",
            Self::Sort(_) => "Sort",
            Self::Limit(_) => "Limit",
            Self::NestedLoopJoin(_) => "Nested Loop",
            Self::HashJoin(_) => "Hash Join",
            Self::MergeJoin(_) => "Merge Join",
            Self::Gather(_) => "Gather",
            Self::HashAggregate(_) => "HashAggregate",
            Self::Grouping(_) => "Grouping",
            Self::CteScan(_) => "CTE Scan",
            Self::WorkTableScan(_) => "WorkTable Scan",
            Self::RecursiveUnion(_) => "Recursive Union",
            Self::Result(_) => "Result",
            Self::Values(_) => "Values Scan",
            Self::FunctionScan(_) => "Function Scan",
            Self::WindowAgg(_) => "WindowAgg",
            Self::CreateTable(_) => "Create Table",
            Self::CreateSchema(_) => "Create Schema",
            Self::CreateView(_) => "Create View",
            Self::CreateIndex(_) => "Create Index",
            Self::CreateSequence(_) => "Create Sequence",
            Self::CreateType(_) => "Create Type",
            Self::CreateDomain(_) => "Create Domain",
            Self::DropObject(_) => "Drop",
            Self::Truncate(_) => "Truncate",
            Self::Insert(_) => "Insert",
            Self::Update(_) => "Update",
            Self::Delete(_) => "Delete",
            Self::Merge(_) => "Merge",
        }
    }

    /// Returns the plan's direct children in `EXPLAIN` order.
    #[must_use]
    pub fn children(&self) -> Vec<&Plan> {
        match self {
            Self::SeqScan(_)
            | Self::IndexScan(_)
            | Self::IndexOnlyScan(_)
            | Self::BitmapIndexScan(_)
            | Self::Result(_)
            | Self::Values(_)
            | Self::FunctionScan(_) => Vec::new(),
            Self::WindowAgg(node) => vec![&node.input],
            Self::CreateTable(_)
            | Self::CreateSchema(_)
            | Self::CreateIndex(_)
            | Self::CreateSequence(_)
            | Self::CreateType(_)
            | Self::CreateDomain(_)
            | Self::DropObject(_)
            | Self::Truncate(_) => Vec::new(),
            Self::CreateView(_) => Vec::new(),
            Self::BitmapHeapScan(node) => vec![&node.input],
            Self::SubqueryScan(node) => vec![&node.subplan],
            Self::Unique(node) => vec![&node.input],
            Self::SetOp(node) => vec![&node.left, &node.right],
            Self::Append(node) => node.inputs.iter().collect(),
            Self::SubPlan(node) => vec![&node.subplan, &node.parent],
            Self::InitPlan(node) => vec![&node.subplan, &node.parent],
            Self::Insert(node) => vec![&node.source],
            Self::Filter(node) => vec![&node.input],
            Self::Project(node) => vec![&node.input],
            Self::Sort(node) => vec![&node.input],
            Self::Limit(node) => vec![&node.input],
            Self::NestedLoopJoin(node) => vec![&node.left, &node.right],
            Self::HashJoin(node) => vec![&node.probe, &node.build],
            Self::MergeJoin(node) => vec![&node.left, &node.right],
            Self::Gather(node) => vec![&node.input],
            Self::HashAggregate(node) => vec![&node.input],
            Self::Grouping(node) => vec![&node.input],
            Self::CteScan(node) => vec![&node.subplan],
            Self::WorkTableScan(_) => Vec::new(),
            Self::RecursiveUnion(node) => {
                vec![&node.seed, &node.working_table, &node.recursive_term]
            }
            Self::Update(node) => vec![&node.input],
            Self::Delete(node) => vec![&node.input],
            Self::Merge(node) => vec![&node.input],
        }
    }

    /// Returns the ordering this plan node produces, if any.
    #[must_use]
    pub fn pathkeys(&self) -> Vec<PathKey> {
        match self {
            Self::IndexScan(node) => node.pathkeys.clone(),
            Self::IndexOnlyScan(node) => node.pathkeys.clone(),
            Self::Sort(node) => node
                .sort_keys
                .iter()
                .map(PathKey::from_sort_clause)
                .collect(),
            Self::Unique(node) => node.keys.iter().map(PathKey::from_sort_clause).collect(),
            Self::MergeJoin(node) => node
                .merge_clauses
                .iter()
                .map(|(left, _)| PathKey::ascending(left.clone()))
                .collect(),
            Self::Gather(node) if node.single_copy => node.input.pathkeys(),
            Self::Append(node) => common_pathkeys(&node.inputs),
            Self::SetOp(node) => node.pathkeys.clone(),
            Self::HashAggregate(node) => node
                .group_by
                .iter()
                .map(|expr| PathKey::ascending(expr.clone()))
                .collect(),
            Self::WindowAgg(node) => {
                let mut keys: Vec<PathKey> = node
                    .partition_by
                    .iter()
                    .map(|expr| PathKey::ascending(expr.clone()))
                    .collect();
                keys.extend(node.order_by.iter().map(PathKey::from_sort_clause));
                keys
            }
            Self::Filter(node) => node.input.pathkeys(),
            Self::Limit(node) => node.input.pathkeys(),
            Self::Grouping(node) => node.input.pathkeys(),
            Self::Project(node)
                if node
                    .target_list
                    .iter()
                    .all(|entry| matches!(entry.expr, Expr::Var(_) | Expr::Const(_))) =>
            {
                node.input.pathkeys()
            }
            _ => Vec::new(),
        }
    }
}

/// Concatenates two schemas.
#[must_use]
pub fn concat_schema(left: &[PlanColumn], right: &[PlanColumn]) -> Vec<PlanColumn> {
    let mut schema = Vec::with_capacity(left.len() + right.len());
    schema.extend_from_slice(left);
    schema.extend_from_slice(right);
    schema
}

/// Longest common ordering prefix of several inputs.
///
/// Set-operation branches produce the same output columns at the same
/// positions, so orderings are compared by direction and NULL placement
/// rather than by the underlying expressions; the returned keys carry the
/// first input's expressions.
#[must_use]
pub fn common_pathkeys(inputs: &[Plan]) -> Vec<PathKey> {
    let Some(first) = inputs.first() else {
        return Vec::new();
    };
    let first_keys = first.pathkeys();
    let rest: Vec<Vec<PathKey>> = inputs[1..].iter().map(Plan::pathkeys).collect();
    let mut common = Vec::new();
    for (position, key) in first_keys.iter().enumerate() {
        let matches = rest.iter().all(|keys| {
            keys.get(position).is_some_and(|other| {
                other.ascending == key.ascending && other.nulls_first == key.nulls_first
            })
        });
        if !matches {
            break;
        }
        common.push(key.clone());
    }
    common
}

/// Returns the total width of a schema in bytes.
#[must_use]
pub fn schema_width(schema: &[PlanColumn]) -> u32 {
    schema
        .iter()
        .map(|column| crate::cost::type_width(column.type_oid))
        .sum()
}

#[cfg(test)]
mod tests {
    use super::{NodeStats, Plan, PlanColumn, SeqScan, concat_schema, schema_width};
    use crate::cost::Cost;
    use rusty_catalog::Oid;

    fn scan(rows: f64) -> Plan {
        Plan::SeqScan(SeqScan {
            rte_index: 1,
            alias: "t".to_owned(),
            relation_name: "t".to_owned(),
            relation_oid: Oid::new(16_384),
            filter: None,
            parallel_aware: false,
            schema: vec![PlanColumn::new("id", 23)],
            stats: NodeStats::new(Cost::new(0.0, rows), rows, 4),
        })
    }

    #[test]
    fn accessors_expose_stats() {
        let plan = scan(10.0);
        assert_eq!(plan.rows(), 10.0);
        assert_eq!(plan.startup_cost(), 0.0);
        assert_eq!(plan.total_cost(), 10.0);
        assert_eq!(plan.node_name(), "Seq Scan");
        assert_eq!(plan.schema().len(), 1);
    }

    #[test]
    fn schema_helpers() {
        let left = vec![PlanColumn::new("a", 23)];
        let right = vec![PlanColumn::new("b", 25)];
        let joined = concat_schema(&left, &right);
        assert_eq!(joined.len(), 2);
        assert!(schema_width(&joined) >= 4);
    }

    #[test]
    fn window_agg_stub_exposes_its_schema() {
        let plan = Plan::WindowAgg(super::WindowAggPlan {
            input: Box::new(scan(10.0)),
            partition_by: Vec::new(),
            order_by: Vec::new(),
            functions: Vec::new(),
            schema: vec![PlanColumn::new("count", 20)],
            stats: NodeStats::new(Cost::new(0.0, 1.0), 10.0, 8),
        });
        assert_eq!(plan.node_name(), "WindowAgg");
        assert_eq!(plan.schema().len(), 1);
        assert_eq!(plan.children().len(), 1);
    }
}
