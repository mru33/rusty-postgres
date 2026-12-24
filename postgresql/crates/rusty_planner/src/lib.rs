//! Query analysis, rewriting and planning for Rusty PostgreSQL.
//!
//! The planner turns the raw syntax tree produced by [`rusty_sql`] into an
//! executable shape:
//!
//! 1. **Analysis** ([`analyze`]) resolves relation names against the
//!    [`rusty_catalog`], binds column references to
//!    `(relation, attnum, type OID)`, expands `*`, validates aliases and
//!    ambiguity, resolves `GROUP BY`/`ORDER BY`, applies basic type coercion
//!    using [`rusty_types`] OIDs and produces PostgreSQL-style errors.
//! 2. **Rewriting** ([`rewrite`]) expands views and rules into the query
//!    tree. It rejects views whose expansion is not available.
//! 3. **Planning** ([`planner`]) builds a [`Plan`] tree: sequential, index,
//!    index-only and bitmap scans with pushed-down filters, joins (nested
//!    loop, hash, semi and anti), aggregation, set operations, sorting,
//!    limits, subplans and the data-modifying nodes.
//! 4. **Explanation** ([`explain`]) renders a plan in PostgreSQL's `EXPLAIN`
//!    text format.
//!
//! The crate is `std`-only, forbids `unsafe` and has no third-party
//! dependencies. The [`cost`] module documents every constant and selectivity
//! default used by the planner.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod analyze;
pub mod cost;
pub mod error;
pub mod explain;
pub mod index;
pub mod plan;
pub mod planner;
pub mod query;
pub mod rewrite;
pub mod types;

pub use analyze::{analyze, analyze_index_expression, analyze_statement};
pub use cost::{
    BenchmarkPoint, BenchmarkPoints, Cost, CostMetrics, CostModel, RelationStats, join_selectivity,
    selectivity,
};
pub use error::{PlannerError, SqlState};
pub use explain::{explain, explain_plan};
pub use index::{IndexColumn, IndexDescriptor, IndexRegistry, PathKey, pathkeys_satisfy};
pub use plan::{
    CreateDomainPlan, CreateIndexPlan, CreateSchemaPlan, CreateSequencePlan, CreateTablePlan,
    CreateTypePlan, CreateViewPlan, DropObjectPlan, GroupingPlan, Plan, PlanColumn, SetOpStrategy,
    TruncatePlan,
};
pub use planner::{Planner, plan_query};
pub use query::{
    AggregateExpr, AnyAllQuantifier, Assignment, Const, ConstValue, CreateColumn, CreateDomainQuery,
    CreateIndexColumn, CreateIndexQuery, CreateSchemaQuery, CreateSequenceQuery, CreateTableQuery,
    CreateTypeQuery, CreateViewQuery, DeleteQuery, DropObjectKind, DropObjectQuery, DropTarget,
    Expr, InsertQuery, InsertSource, JoinNode, JoinTree, JoinType, MergeActionPlan, MergeQuery,
    OnConflictAction, OnConflictPlan, OnConflictTarget, Query, RangeTblEntry, ResolvedColumn,
    SelectQuery, SortGroupClause, TargetEntry, TruncateQuery, TruncateTarget, UpdateQuery, Var,
    WindowFrame, WindowFrameBound, WindowFrameExclusion, WindowFrameMode, WindowFuncExpr,
};
pub use rewrite::{RewriteOutcome, rewrite};
