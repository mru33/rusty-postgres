//! The cost model: constants, selectivity defaults and cardinality estimates.
//!
//! The numbers follow PostgreSQL's `costsize.c` defaults. They are not tuned
//! for this engine; they are the calibration points that benchmarks adjust.
//!
//! ## Relation statistics
//!
//! `rusty_catalog` does not model `pg_class.relpages`/`reltuples`, so
//! [`RelationStats::placeholder`] supplies calibrated placeholders:
//! [`DEFAULT_TABLE_PAGES`] pages of [`DEFAULT_TABLE_TUPLES`] tuples each, with a
//! row width derived from the column type OIDs. When statistics are available
//! in the catalog, only that constructor changes.
//!
//! ## Selectivity defaults
//!
//! | Clause | Constant |
//! | --- | --- |
//! | `col = value` | [`DEFAULT_EQ_SEL`] (`0.005`) |
//! | `col <`, `<=`, `>`, `>=` | [`DEFAULT_INEQ_SEL`] (`1/3`) |
//! | `LIKE`/`ILIKE` | [`DEFAULT_MATCH_SEL`] (`0.005`) |
//! | `IS NULL` | [`DEFAULT_NULL_SEL`] (`0.005`) |
//! | function call | [`DEFAULT_FUNCTION_SEL`] (`1/3`) |
//! | anything else | [`DEFAULT_UNKNOWN_SEL`] (`0.005`) |
//!
//! `AND` multiplies the selectivities, `OR` uses `s1 + s2 - s1*s2`, and `NOT`
//! uses `1 - s`. Every result is clamped to
//! `[`[`MIN_SELECTIVITY`]`, 1]`.
//!
//! ## Join cardinality
//!
//! For an equality join the planner assumes `ndistinct = rows` (no statistics
//! are available) and multiplies `1 / max(ndistinct_left, ndistinct_right)` for
//! each equality pair. Without an equality the join selectivity is
//! [`DEFAULT_INEQ_SEL`], and a cross product is `1.0`.

use rusty_catalog::Relation;

use crate::query::{BoolOp, ConstValue, Expr, OpKind};

/// Default number of pages attributed to a table without statistics.
pub const DEFAULT_TABLE_PAGES: f64 = 10.0;

/// Default number of tuples attributed to a table without statistics.
pub const DEFAULT_TABLE_TUPLES: f64 = 1000.0;

/// Default tuple width in bytes when no column information is available.
pub const DEFAULT_TUPLE_WIDTH: u32 = 32;

/// PostgreSQL's block size, used to derive pages from tuples and width.
pub const BLOCK_SIZE: f64 = 8192.0;

/// Cost of reading one sequential page.
pub const SEQ_PAGE_COST: f64 = 1.0;

/// Cost of reading one random page (index scans, hash bucket probes).
pub const RANDOM_PAGE_COST: f64 = 4.0;

/// CPU cost of processing one tuple.
pub const CPU_TUPLE_COST: f64 = 0.01;

/// CPU cost of evaluating one operator or function.
pub const CPU_OPERATOR_COST: f64 = 0.0025;

/// CPU cost of processing one index tuple.
pub const CPU_INDEX_TUPLE_COST: f64 = 0.005;

/// Selectivity of an equality clause without statistics.
pub const DEFAULT_EQ_SEL: f64 = 0.005;

/// Selectivity of an inequality (range) clause without statistics.
pub const DEFAULT_INEQ_SEL: f64 = 1.0 / 3.0;

/// Selectivity of a `LIKE`/`ILIKE` clause without statistics.
pub const DEFAULT_MATCH_SEL: f64 = 0.005;

/// Selectivity of an `IS NULL` test without statistics.
pub const DEFAULT_NULL_SEL: f64 = 0.005;

/// Selectivity of a function call without statistics.
pub const DEFAULT_FUNCTION_SEL: f64 = 1.0 / 3.0;

/// Selectivity used when nothing more specific is known.
pub const DEFAULT_UNKNOWN_SEL: f64 = 0.005;

/// Assumed fraction of NULLs in a nullable column without statistics.
pub const DEFAULT_NULL_FRACTION: f64 = 0.01;

/// Lower bound applied to every selectivity so cardinalities never reach zero.
pub const MIN_SELECTIVITY: f64 = 0.0001;

/// A cost pair in arbitrary cost units (PostgreSQL's convention: one
/// sequential page fetch is `1.0`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cost {
    /// Cost paid before the first tuple is returned.
    pub startup: f64,
    /// Cost to return every tuple.
    pub total: f64,
}

impl Cost {
    /// A zero cost.
    pub const ZERO: Self = Self {
        startup: 0.0,
        total: 0.0,
    };

    /// Creates a cost pair.
    #[must_use]
    pub const fn new(startup: f64, total: f64) -> Self {
        Self { startup, total }
    }

    /// Returns the cost of producing only `fraction` of the output.
    ///
    /// The startup cost is always paid; the remainder is interpolated
    /// linearly between startup and total.
    #[must_use]
    pub fn scaled(&self, fraction: f64) -> Self {
        let fraction = fraction.clamp(0.0, 1.0);
        Self {
            startup: self.startup,
            total: self.startup + (self.total - self.startup) * fraction,
        }
    }
}

/// Statistics used to cost one relation scan.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RelationStats {
    /// Number of heap pages.
    pub pages: f64,
    /// Number of live tuples.
    pub tuples: f64,
    /// Average tuple width in bytes.
    pub width: u32,
}

impl RelationStats {
    /// Derives placeholder statistics from a catalog relation.
    ///
    /// Until `pg_class.relpages`/`reltuples` are modeled this always reports
    /// [`DEFAULT_TABLE_PAGES`] pages and [`DEFAULT_TABLE_TUPLES`] tuples; only
    /// the width depends on the relation's columns.
    #[must_use]
    pub fn placeholder(relation: &Relation) -> Self {
        let width = tuple_width(relation);
        Self {
            pages: DEFAULT_TABLE_PAGES,
            tuples: DEFAULT_TABLE_TUPLES,
            width,
        }
    }

    /// Builds explicit statistics, for tests and explicit catalog statistics.
    #[must_use]
    pub const fn new(pages: f64, tuples: f64, width: u32) -> Self {
        Self {
            pages,
            tuples,
            width,
        }
    }
}

/// Estimates the average tuple width of a relation from its column types.
#[must_use]
pub fn tuple_width(relation: &Relation) -> u32 {
    let columns: u32 = relation
        .visible_attributes()
        .map(|attribute| type_width(attribute.type_oid.value()))
        .sum();
    if columns == 0 {
        DEFAULT_TUPLE_WIDTH
    } else {
        // 24-byte tuple header plus the columns' storage.
        (24 + columns).max(1)
    }
}

/// Returns the storage width in bytes for one type OID.
#[must_use]
pub const fn type_width(oid: u32) -> u32 {
    match oid {
        16 => 1,                     // boolean
        18 => 1,                     // "char"
        21 => 2,                     // int2
        23 => 4,                     // int4
        20 | 701 | 700 => 8,         // int8, float8, float4 (stored inline)
        1082 => 4,                   // date
        1083 => 8,                   // time
        1114 | 1184 => 8,            // timestamp, timestamptz
        1186 => 16,                  // interval
        2950 => 16,                  // uuid
        1700 => 16,                  // numeric (average varlena size)
        25 | 1043 | 1042 | 19 => 32, // text family (average varlena size)
        _ => 16,
    }
}

/// The planner's cost constants.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CostModel {
    /// Cost of one sequential page.
    pub seq_page_cost: f64,
    /// Cost of one random page.
    pub random_page_cost: f64,
    /// Cost of one tuple in CPU.
    pub cpu_tuple_cost: f64,
    /// Cost of one operator/function evaluation.
    pub cpu_operator_cost: f64,
    /// Cost of one index tuple.
    pub cpu_index_tuple_cost: f64,
    /// Whether sequential scans may be chosen.
    pub enable_seqscan: bool,
    /// Whether plain index scans may be chosen.
    pub enable_indexscan: bool,
    /// Whether bitmap index scans may be chosen.
    pub enable_bitmapscan: bool,
}

impl CostModel {
    /// Creates the default model calibrated to PostgreSQL's defaults.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            seq_page_cost: SEQ_PAGE_COST,
            random_page_cost: RANDOM_PAGE_COST,
            cpu_tuple_cost: CPU_TUPLE_COST,
            cpu_operator_cost: CPU_OPERATOR_COST,
            cpu_index_tuple_cost: CPU_INDEX_TUPLE_COST,
            enable_seqscan: true,
            enable_indexscan: true,
            enable_bitmapscan: true,
        }
    }

    /// Enables or disables sequential scans.
    #[must_use]
    pub const fn with_seqscan(mut self, enabled: bool) -> Self {
        self.enable_seqscan = enabled;
        self
    }

    /// Enables or disables index scans.
    #[must_use]
    pub const fn with_indexscan(mut self, enabled: bool) -> Self {
        self.enable_indexscan = enabled;
        self
    }

    /// Enables or disables bitmap scans.
    #[must_use]
    pub const fn with_bitmapscan(mut self, enabled: bool) -> Self {
        self.enable_bitmapscan = enabled;
        self
    }

    /// Costs a sequential scan that returns `tuples * selectivity` rows.
    #[must_use]
    pub fn seq_scan(&self, stats: RelationStats, selectivity: f64) -> Cost {
        let selectivity = clamp_selectivity(selectivity);
        let rows = stats.tuples * selectivity;
        let page_cost = stats.pages * self.seq_page_cost;
        let cpu = stats.tuples * self.cpu_tuple_cost
            + stats.tuples * selectivity * self.cpu_operator_cost;
        Cost::new(page_cost, page_cost + cpu.max(rows * self.cpu_tuple_cost))
    }

    /// Number of index pages touched for a scan with `selectivity`, given the
    /// index's estimated page count.
    #[must_use]
    pub fn index_pages_fetched(&self, index_pages: f64, selectivity: f64) -> f64 {
        (index_pages.max(1.0) * clamp_selectivity(selectivity))
            .ceil()
            .max(1.0)
    }

    /// Number of heap pages touched for a scan with `selectivity`.
    #[must_use]
    pub fn heap_pages(&self, stats: RelationStats, selectivity: f64) -> f64 {
        (stats.pages * clamp_selectivity(selectivity))
            .ceil()
            .max(1.0)
    }

    /// Costs a plain index scan.
    ///
    /// * index access: `index pages fetched * random_page_cost` plus
    ///   `cpu_index_tuple_cost` per fetched index tuple;
    /// * heap access: with correlation `c` the planner pays
    ///   `c * heap_pages * seq_page_cost` for the clustered part and
    ///   `(1 - c) * tuples * random_page_cost` for the scattered part;
    /// * CPU: `cpu_tuple_cost` + `cpu_operator_cost` per tuple.
    #[must_use]
    pub fn index_scan(
        &self,
        stats: RelationStats,
        selectivity: f64,
        correlation: f64,
        index_pages: f64,
        index_tuples: f64,
    ) -> Cost {
        let selectivity = clamp_selectivity(selectivity);
        let tuples = stats.tuples * selectivity;
        let index_tuples = index_tuples.max(0.0) * selectivity;
        let index_pages = self.index_pages_fetched(index_pages, selectivity);
        let index_cost =
            index_pages * self.random_page_cost + index_tuples * self.cpu_index_tuple_cost;
        let correlation = correlation.clamp(0.0, 1.0);
        let heap_pages = self.heap_pages(stats, selectivity);
        let heap_cost = correlation * heap_pages * self.seq_page_cost
            + (1.0 - correlation) * tuples * self.random_page_cost;
        let cpu = tuples * (self.cpu_tuple_cost + self.cpu_operator_cost);
        Cost::new(index_cost, index_cost + heap_cost + cpu)
    }

    /// Costs an index-only scan: no heap page fetches, only heap visibility
    /// checks for tuples not marked all-visible (assumed 10%).
    #[must_use]
    pub fn index_only_scan(
        &self,
        stats: RelationStats,
        selectivity: f64,
        index_pages: f64,
        index_tuples: f64,
    ) -> Cost {
        let selectivity = clamp_selectivity(selectivity);
        let tuples = stats.tuples * selectivity;
        let index_tuples = index_tuples.max(0.0) * selectivity;
        let index_pages = self.index_pages_fetched(index_pages, selectivity);
        let index_cost =
            index_pages * self.random_page_cost + index_tuples * self.cpu_index_tuple_cost;
        let visibility = tuples * 0.1 * self.cpu_tuple_cost;
        let cpu = tuples * (self.cpu_tuple_cost + self.cpu_operator_cost);
        Cost::new(index_cost, index_cost + visibility + cpu)
    }

    /// Costs the index half of a bitmap scan.
    #[must_use]
    pub fn bitmap_index(&self, index_pages: f64, index_tuples: f64, selectivity: f64) -> Cost {
        let selectivity = clamp_selectivity(selectivity);
        let index_tuples = index_tuples.max(0.0) * selectivity;
        let index_pages = self.index_pages_fetched(index_pages, selectivity);
        let total = index_pages * self.random_page_cost
            + index_tuples * self.cpu_index_tuple_cost
            + index_tuples * self.cpu_operator_cost;
        Cost::new(index_pages * self.random_page_cost, total)
    }

    /// Costs the heap half of a bitmap scan.
    ///
    /// Bitmap scans visit each heap page once, so correlation only reduces the
    /// per-page cost from random to sequential; there is no per-tuple random
    /// fetch. Rechecking costs `cpu_operator_cost` per tuple.
    #[must_use]
    pub fn bitmap_heap(
        &self,
        bitmap: Cost,
        stats: RelationStats,
        selectivity: f64,
        correlation: f64,
    ) -> Cost {
        let selectivity = clamp_selectivity(selectivity);
        let tuples = stats.tuples * selectivity;
        let correlation = correlation.clamp(0.0, 1.0);
        let heap_pages = self.heap_pages(stats, selectivity);
        let page_cost = heap_pages
            * (self.random_page_cost - (self.random_page_cost - self.seq_page_cost) * correlation);
        let cpu = tuples * (self.cpu_tuple_cost + self.cpu_operator_cost);
        Cost::new(bitmap.startup, bitmap.total + page_cost + cpu)
    }

    /// Costs sorting `rows` tuples.
    ///
    /// Comparisons are `2 * cpu_operator_cost` each and there are
    /// `rows * log2(rows)` of them; a final tuple pass adds
    /// `cpu_tuple_cost` per row.
    #[must_use]
    pub fn sort(&self, input: Cost, rows: f64, width: u32) -> Cost {
        let rows = rows.max(0.0);
        let comparisons = if rows > 1.0 { rows * rows.log2() } else { 0.0 };
        let cpu = comparisons * 2.0 * self.cpu_operator_cost + rows * self.cpu_tuple_cost;
        let _ = width;
        Cost::new(input.total, input.total + cpu)
    }

    /// Costs a `LIMIT`/`OFFSET` on top of `input`.
    #[must_use]
    pub fn limit(&self, input: Cost, input_rows: f64, output_rows: f64) -> Cost {
        let fraction = if input_rows > 0.0 {
            (output_rows / input_rows).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let scaled = input.scaled(fraction);
        Cost::new(
            input.startup,
            scaled.total + output_rows.max(0.0) * self.cpu_tuple_cost,
        )
    }

    /// Costs a nested-loop join.
    #[must_use]
    pub fn nested_loop(
        &self,
        outer: Cost,
        inner: Cost,
        outer_rows: f64,
        inner_rows: f64,
        selectivity: f64,
        quals: usize,
    ) -> Cost {
        let selectivity = clamp_selectivity(selectivity);
        let rescan = outer_rows.max(0.0) * inner.total;
        let cpu = outer_rows.max(0.0)
            * inner_rows.max(0.0)
            * self.cpu_operator_cost
            * quals.max(1) as f64
            + outer_rows.max(0.0) * inner_rows.max(0.0) * selectivity * self.cpu_tuple_cost;
        let startup = outer.startup + inner.startup;
        Cost::new(startup, outer.total + rescan + cpu)
    }

    /// Costs a hash join, given already-built build and probe costs.
    #[must_use]
    pub fn hash_join(
        &self,
        build: Cost,
        probe: Cost,
        build_rows: f64,
        probe_rows: f64,
        selectivity: f64,
    ) -> Cost {
        let selectivity = clamp_selectivity(selectivity);
        let build_cpu = build_rows.max(0.0) * self.cpu_operator_cost;
        let probe_cpu = probe_rows.max(0.0) * self.cpu_operator_cost;
        let output_cpu =
            probe_rows.max(0.0) * build_rows.max(0.0) * selectivity * self.cpu_tuple_cost;
        let startup = build.total + build_cpu + probe.startup;
        Cost::new(
            startup,
            build.total + build_cpu + probe.total + probe_cpu + output_cpu,
        )
    }

    /// Costs a hash aggregation.
    #[must_use]
    pub fn hash_aggregate(
        &self,
        input: Cost,
        input_rows: f64,
        groups: f64,
        aggregates: usize,
    ) -> Cost {
        let cpu = input_rows.max(0.0) * self.cpu_operator_cost * (aggregates.max(1) as f64)
            + groups.max(0.0) * self.cpu_tuple_cost;
        Cost::new(input.startup, input.total + cpu)
    }

    /// Costs a window aggregation.
    ///
    /// Each input row is charged `cpu_operator_cost` per window function,
    /// scaled by `frame_factor`: a rough measure of how many peer rows a frame
    /// must consider (`ROWS` is cheapest, `RANGE`/`GROUPS` cost more, and an
    /// `EXCLUDE` clause adds to it).
    #[must_use]
    pub fn window_agg(&self, input: Cost, rows: f64, functions: usize, frame_factor: f64) -> Cost {
        let cpu = rows.max(0.0)
            * self.cpu_operator_cost
            * functions.max(1) as f64
            * (1.0 + frame_factor.max(0.0));
        Cost::new(input.startup, input.total + cpu)
    }

    /// Costs writing `rows` tuples into a relation.
    #[must_use]
    pub fn modify_table(&self, input: Cost, rows: f64) -> Cost {
        let cpu = rows.max(0.0) * (self.cpu_tuple_cost + self.cpu_operator_cost);
        Cost::new(input.startup, input.total + cpu)
    }
}

impl Default for CostModel {
    fn default() -> Self {
        Self::new()
    }
}

/// Clamps a selectivity into `[MIN_SELECTIVITY, 1.0]`.
#[must_use]
pub fn clamp_selectivity(selectivity: f64) -> f64 {
    if selectivity.is_nan() {
        return DEFAULT_UNKNOWN_SEL;
    }
    selectivity.clamp(MIN_SELECTIVITY, 1.0)
}

/// Estimates the selectivity of a filter expression.
#[must_use]
pub fn selectivity(expr: &Expr) -> f64 {
    let result = match expr {
        Expr::WindowFunc(_) => 1.0,
        Expr::Grouping { .. } => DEFAULT_UNKNOWN_SEL,
        Expr::Const(constant) => match &constant.value {
            ConstValue::Boolean(true) => 1.0,
            ConstValue::Boolean(false) => 0.0,
            ConstValue::Null => DEFAULT_UNKNOWN_SEL,
            _ => DEFAULT_EQ_SEL,
        },
        Expr::Op {
            op, left, right, ..
        } => match op {
            OpKind::Eq => {
                if matches!(**left, Expr::Const(_)) || matches!(**right, Expr::Const(_)) {
                    DEFAULT_EQ_SEL
                } else {
                    DEFAULT_INEQ_SEL
                }
            }
            OpKind::NotEq => {
                1.0 - if matches!(**left, Expr::Const(_)) || matches!(**right, Expr::Const(_)) {
                    DEFAULT_EQ_SEL
                } else {
                    DEFAULT_INEQ_SEL
                }
            }
            OpKind::Lt | OpKind::LtEq | OpKind::Gt | OpKind::GtEq => DEFAULT_INEQ_SEL,
            OpKind::Add | OpKind::Sub | OpKind::Mul | OpKind::Div | OpKind::Mod | OpKind::Exp => {
                DEFAULT_FUNCTION_SEL
            }
        },
        Expr::Bool { op, args } => match op {
            BoolOp::And => args.iter().map(selectivity).product(),
            BoolOp::Or => {
                let complement: f64 = args.iter().map(|arg| 1.0 - selectivity(arg)).product();
                1.0 - complement
            }
        },
        Expr::Not(inner) => 1.0 - selectivity(inner),
        Expr::IsNull { .. } => DEFAULT_NULL_SEL,
        Expr::IsBool { value, .. } => match value {
            Some(true) => 0.5,
            Some(false) => 0.5,
            None => DEFAULT_NULL_SEL,
        },
        Expr::IsDistinctFrom { .. } => 0.5,
        Expr::Between { .. } => DEFAULT_INEQ_SEL,
        Expr::InList { list, .. } => (list.len() as f64 * DEFAULT_EQ_SEL).min(1.0),
        Expr::Like { .. } => DEFAULT_MATCH_SEL,
        Expr::Cast { expr, .. } => selectivity(expr),
        Expr::Func { .. } | Expr::Aggregate(_) => DEFAULT_FUNCTION_SEL,
        Expr::Case { .. }
        | Expr::Coalesce { .. }
        | Expr::NullIf { .. }
        | Expr::Greatest { .. }
        | Expr::Least { .. } => DEFAULT_FUNCTION_SEL,
        Expr::Var(_) | Expr::Param(_) => DEFAULT_UNKNOWN_SEL,
        Expr::ScalarSubquery(_) | Expr::Exists(_) => DEFAULT_UNKNOWN_SEL,
        Expr::InSubquery { .. } => DEFAULT_EQ_SEL,
        Expr::AnyAllSubquery { .. } | Expr::AnyAllArray { .. } => DEFAULT_EQ_SEL,
        Expr::Unary { .. } => DEFAULT_UNKNOWN_SEL,
        Expr::Row(_) | Expr::Array { .. } => DEFAULT_UNKNOWN_SEL,
        Expr::Default => 1.0,
    };
    clamp_selectivity(result)
}

/// Estimates the selectivity of a join condition given both input sizes.
///
/// Equality conditions between the two sides use
/// `1 / max(ndistinct_left, ndistinct_right)` with `ndistinct = rows`
/// (placeholder statistics). Non-equality conditions use
/// [`DEFAULT_INEQ_SEL`], multiple conditions multiply, and a join without any
/// condition is a cross product (`1.0`).
#[must_use]
pub fn join_selectivity(quals: &[Expr], left_rows: f64, right_rows: f64) -> f64 {
    if quals.is_empty() {
        return 1.0;
    }
    let left = left_rows.max(1.0);
    let right = right_rows.max(1.0);
    let mut result = 1.0;
    for qual in quals {
        result *= match qual {
            Expr::Op {
                op: OpKind::Eq,
                left: expr_left,
                right: expr_right,
                ..
            } if is_cross_equality(expr_left, expr_right) => 1.0 / left.max(right),
            _ => DEFAULT_INEQ_SEL,
        };
    }
    clamp_selectivity(result)
}

/// Returns `true` when an equality compares expressions from different sides.
fn is_cross_equality(left: &Expr, right: &Expr) -> bool {
    let left_sides = left.referenced_rtes();
    let right_sides = right.referenced_rtes();
    !left_sides.is_empty() && !right_sides.is_empty() && left_sides != right_sides
}

/// Estimates the number of distinct groups for a hash aggregate.
///
/// Without column statistics the planner assumes each group key keeps 10% of
/// the input rows distinct, with at least one group when there is any input.
#[must_use]
pub fn estimate_groups(input_rows: f64, group_keys: usize) -> f64 {
    if input_rows <= 0.0 {
        return 0.0;
    }
    if group_keys == 0 {
        return 1.0;
    }
    let factor = 0.1_f64.powi(group_keys.min(6) as i32);
    (input_rows * factor).max(1.0).min(input_rows)
}

#[cfg(test)]
mod tests {
    use super::{
        Cost, CostModel, DEFAULT_EQ_SEL, DEFAULT_INEQ_SEL, RelationStats, clamp_selectivity,
        estimate_groups, join_selectivity, selectivity,
    };
    use crate::query::{BoolOp, Const, ConstValue, Expr, OpKind, Var};
    use rusty_types::oid::{OID_INT4, OID_TEXT};

    fn var(index: usize) -> Expr {
        Expr::Var(Var {
            varno: index,
            varattno: 1,
            relation: "t".to_owned(),
            name: "x".to_owned(),
            var_type: OID_INT4,
            varlevelsup: 0,
        })
    }

    fn int(value: &str) -> Expr {
        Expr::Const(Const {
            value: ConstValue::Number(value.to_owned()),
            const_type: OID_INT4,
        })
    }

    #[test]
    fn equality_uses_the_default_selectivity() {
        let expr = Expr::Op {
            op: OpKind::Eq,
            left: Box::new(var(1)),
            right: Box::new(int("5")),
            result_type: 16,
        };
        assert_eq!(selectivity(&expr), DEFAULT_EQ_SEL);
    }

    #[test]
    fn range_uses_inequality_selectivity() {
        let expr = Expr::Op {
            op: OpKind::Lt,
            left: Box::new(var(1)),
            right: Box::new(int("5")),
            result_type: 16,
        };
        assert_eq!(selectivity(&expr), DEFAULT_INEQ_SEL);
    }

    #[test]
    fn and_multiplies_or_combines() {
        let and = Expr::Bool {
            op: BoolOp::And,
            args: vec![
                Expr::Op {
                    op: OpKind::Eq,
                    left: Box::new(var(1)),
                    right: Box::new(int("1")),
                    result_type: 16,
                },
                Expr::Op {
                    op: OpKind::Eq,
                    left: Box::new(var(1)),
                    right: Box::new(int("2")),
                    result_type: 16,
                },
            ],
        };
        assert!((selectivity(&and) - super::MIN_SELECTIVITY).abs() < 1e-12);

        let or = Expr::Bool {
            op: BoolOp::Or,
            args: vec![Expr::Const(Const {
                value: ConstValue::Boolean(true),
                const_type: 16,
            })],
        };
        assert_eq!(selectivity(&or), 1.0);
    }

    #[test]
    fn selectivity_is_clamped() {
        assert_eq!(clamp_selectivity(0.0), super::MIN_SELECTIVITY);
        assert_eq!(clamp_selectivity(2.0), 1.0);
        assert!(clamp_selectivity(f64::NAN) > 0.0);
    }

    #[test]
    fn join_selectivity_prefers_equality() {
        let equality = Expr::Op {
            op: OpKind::Eq,
            left: Box::new(var(1)),
            right: Box::new(var(2)),
            result_type: 16,
        };
        let selectivity = join_selectivity(&[equality], 100.0, 10.0);
        assert!((selectivity - 0.01).abs() < 1e-12);
        assert_eq!(join_selectivity(&[], 100.0, 10.0), 1.0);
    }

    #[test]
    fn group_estimate_shrinks_with_keys() {
        assert_eq!(estimate_groups(0.0, 1), 0.0);
        assert_eq!(estimate_groups(1000.0, 0), 1.0);
        assert_eq!(estimate_groups(1000.0, 1), 100.0);
        assert!((estimate_groups(1000.0, 3) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn sort_and_limit_costs_are_monotonic() {
        let model = CostModel::new();
        let input = Cost::new(0.0, 10.0);
        let small = model.sort(input, 10.0, 8);
        let large = model.sort(input, 1000.0, 8);
        assert!(large.total > small.total);
        let limited = model.limit(large, 1000.0, 10.0);
        assert!(limited.total < large.total);
        assert_eq!(limited.startup, large.startup);
    }

    #[test]
    fn seq_scan_cost_grows_with_pages() {
        let model = CostModel::new();
        let small = model.seq_scan(RelationStats::new(1.0, 100.0, 8), 1.0);
        let large = model.seq_scan(RelationStats::new(100.0, 100.0, 8), 1.0);
        assert!(large.total > small.total);
        let filtered = model.seq_scan(RelationStats::new(100.0, 100.0, 8), 0.01);
        assert!(filtered.total < large.total);
    }

    #[test]
    fn text_width_is_larger_than_integer_width() {
        assert!(super::type_width(OID_TEXT) > super::type_width(OID_INT4));
    }
}
