//! The physical plan tree.
//!
//! [`Plan`] is the executor-facing output of the planner. Every node exposes
//! its output schema ([`Plan::schema`]), estimated row count
//! ([`Plan::rows`]) and cost ([`Plan::startup_cost`]/[`Plan::total_cost`]).
//! Costs use PostgreSQL's units: one sequential page fetch is `1.0`.

use rusty_catalog::Oid;

use crate::cost::Cost;
use crate::query::{Assignment, Expr, JoinType, SortGroupClause, TargetEntry};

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
    /// Output schema (all visible columns).
    pub schema: Vec<PlanColumn>,
    /// Cost and cardinality.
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

/// A planned query tree node.
#[derive(Debug, Clone, PartialEq)]
pub enum Plan {
    /// Sequential scan.
    SeqScan(SeqScan),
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
    /// Hash aggregation.
    HashAggregate(HashAggregate),
    /// One-row result.
    Result(ResultPlan),
    /// Values scan.
    Values(ValuesPlan),
    /// Insert.
    Insert(InsertPlan),
    /// Update.
    Update(UpdatePlan),
    /// Delete.
    Delete(DeletePlan),
}

impl Plan {
    /// Returns the node's output schema.
    #[must_use]
    pub fn schema(&self) -> &[PlanColumn] {
        match self {
            Self::SeqScan(node) => &node.schema,
            Self::Filter(node) => &node.schema,
            Self::Project(node) => &node.schema,
            Self::Sort(node) => &node.schema,
            Self::Limit(node) => &node.schema,
            Self::NestedLoopJoin(node) => &node.schema,
            Self::HashJoin(node) => &node.schema,
            Self::HashAggregate(node) => &node.schema,
            Self::Result(node) => &node.schema,
            Self::Values(node) => &node.schema,
            Self::Insert(node) => &node.columns,
            Self::Update(node) => node.input.schema(),
            Self::Delete(node) => node.input.schema(),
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
            Self::Filter(node) => node.stats,
            Self::Project(node) => node.stats,
            Self::Sort(node) => node.stats,
            Self::Limit(node) => node.stats,
            Self::NestedLoopJoin(node) => node.stats,
            Self::HashJoin(node) => node.stats,
            Self::HashAggregate(node) => node.stats,
            Self::Result(node) => node.stats,
            Self::Values(node) => node.stats,
            Self::Insert(node) => node.stats,
            Self::Update(node) => node.stats,
            Self::Delete(node) => node.stats,
        }
    }

    /// Returns the node's `EXPLAIN` label without relation decoration.
    #[must_use]
    pub const fn node_name(&self) -> &'static str {
        match self {
            Self::SeqScan(_) => "Seq Scan",
            Self::Filter(_) => "Filter",
            Self::Project(_) => "Project",
            Self::Sort(_) => "Sort",
            Self::Limit(_) => "Limit",
            Self::NestedLoopJoin(_) => "Nested Loop",
            Self::HashJoin(_) => "Hash Join",
            Self::HashAggregate(_) => "HashAggregate",
            Self::Result(_) => "Result",
            Self::Values(_) => "Values Scan",
            Self::Insert(_) => "Insert",
            Self::Update(_) => "Update",
            Self::Delete(_) => "Delete",
        }
    }

    /// Returns the plan's direct children in `EXPLAIN` order.
    #[must_use]
    pub fn children(&self) -> Vec<&Plan> {
        match self {
            Self::SeqScan(_) | Self::Result(_) | Self::Values(_) | Self::Insert(_) => match self {
                Self::Insert(node) => vec![&node.source],
                _ => Vec::new(),
            },
            Self::Filter(node) => vec![&node.input],
            Self::Project(node) => vec![&node.input],
            Self::Sort(node) => vec![&node.input],
            Self::Limit(node) => vec![&node.input],
            Self::NestedLoopJoin(node) => vec![&node.left, &node.right],
            Self::HashJoin(node) => vec![&node.probe, &node.build],
            Self::HashAggregate(node) => vec![&node.input],
            Self::Update(node) => vec![&node.input],
            Self::Delete(node) => vec![&node.input],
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
}
