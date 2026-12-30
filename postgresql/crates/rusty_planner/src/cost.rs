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

use rusty_catalog::{ColumnStatistics, Relation, RelationStatistics};

use crate::query::{BoolOp, ConstValue, Expr, OpKind, Var};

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

/// One-time cost of starting parallel workers.
pub const PARALLEL_SETUP_COST: f64 = 1000.0;

/// Cost of transferring one tuple from a worker to the leader.
pub const PARALLEL_TUPLE_COST: f64 = 0.1;

/// Minimum relation size, in pages, for a parallel scan (8 MB at 8 kB pages).
pub const MIN_PARALLEL_TABLE_SCAN_SIZE: f64 = 1024.0;

/// PostgreSQL's default `max_parallel_workers_per_gather`.
pub const MAX_PARALLEL_WORKERS_PER_GATHER: usize = 2;

/// Hard upper bound on workers considered by the planner.
pub const MAX_PARALLEL_WORKERS: usize = 8;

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

    /// Derives relation statistics from `ANALYZE` output.
    ///
    /// The tuple count is the collected row count and the page count is
    /// `ceil(row_count * tuple_width / BLOCK_SIZE)`, at least one page.
    #[must_use]
    pub fn from_statistics(relation: &Relation, statistics: &RelationStatistics) -> Self {
        let width = tuple_width(relation);
        let tuples = if relation.reltuples >= 0.0 {
            f64::from(relation.reltuples)
        } else {
            statistics.row_count as f64
        };
        let pages = if relation.relpages > 0 {
            f64::from(relation.relpages)
        } else {
            ((tuples * f64::from(width)) / BLOCK_SIZE).ceil().max(1.0)
        };
        Self::new(pages, tuples, width)
    }

    /// Derives statistics from the relation's `pg_class` estimates alone,
    /// used when `pg_restore_relation_stats` set them without column
    /// statistics.
    #[must_use]
    pub fn from_relation(relation: &Relation) -> Self {
        let width = tuple_width(relation);
        let tuples = f64::from(relation.reltuples.max(0.0));
        let pages = if relation.relpages > 0 {
            f64::from(relation.relpages)
        } else {
            ((tuples * f64::from(width)) / BLOCK_SIZE).ceil().max(1.0)
        };
        Self::new(pages, tuples, width)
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

/// One measured planner cost observation used for calibration.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BenchmarkPoint {
    /// Sequential pages read.
    pub seq_pages: f64,
    /// Random pages read.
    pub random_pages: f64,
    /// Tuples processed.
    pub tuples: f64,
    /// Measured cost of the run.
    pub measured_cost: f64,
}

/// A set of measured cost observations.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BenchmarkPoints {
    /// The observations.
    pub points: Vec<BenchmarkPoint>,
}

impl BenchmarkPoints {
    /// Creates a set from observations.
    #[must_use]
    pub fn new(points: Vec<BenchmarkPoint>) -> Self {
        Self { points }
    }

    /// Collects observations from any source implementing [`CostMetrics`],
    /// such as an executor's measured row/page counters.
    #[must_use]
    pub fn from_metrics(metrics: &[&dyn CostMetrics]) -> Self {
        Self {
            points: metrics
                .iter()
                .map(|metric| BenchmarkPoint {
                    seq_pages: metric.seq_pages(),
                    random_pages: metric.random_pages(),
                    tuples: metric.tuples(),
                    measured_cost: metric.measured_cost(),
                })
                .collect(),
        }
    }
}

/// A source of measured cost counters.
///
/// The server implements this for its executor statistics so
/// [`BenchmarkPoints::from_metrics`] can turn real row/page counts into
/// calibration input.
pub trait CostMetrics {
    /// Sequential pages read.
    fn seq_pages(&self) -> f64;
    /// Random pages read.
    fn random_pages(&self) -> f64;
    /// Tuples processed.
    fn tuples(&self) -> f64;
    /// Measured cost of the run.
    fn measured_cost(&self) -> f64;
}

impl CostMetrics for BenchmarkPoint {
    fn seq_pages(&self) -> f64 {
        self.seq_pages
    }

    fn random_pages(&self) -> f64 {
        self.random_pages
    }

    fn tuples(&self) -> f64 {
        self.tuples
    }

    fn measured_cost(&self) -> f64 {
        self.measured_cost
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
    /// Whether hash joins may be chosen.
    pub enable_hashjoin: bool,
    /// Whether merge joins may be chosen.
    pub enable_mergejoin: bool,
    /// Whether nested-loop joins may be chosen.
    pub enable_nestloop: bool,
    /// One-time cost of setting up parallel workers.
    pub parallel_setup_cost: f64,
    /// Cost per tuple transferred from workers to the leader.
    pub parallel_tuple_cost: f64,
    /// Minimum relation size, in pages, before a parallel scan is considered.
    pub min_parallel_table_scan_size: f64,
    /// Maximum number of workers below one `Gather`.
    pub max_parallel_workers_per_gather: usize,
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
            enable_hashjoin: true,
            enable_mergejoin: true,
            enable_nestloop: true,
            parallel_setup_cost: PARALLEL_SETUP_COST,
            parallel_tuple_cost: PARALLEL_TUPLE_COST,
            min_parallel_table_scan_size: MIN_PARALLEL_TABLE_SCAN_SIZE,
            max_parallel_workers_per_gather: MAX_PARALLEL_WORKERS_PER_GATHER,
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
    /// checks for tuples on pages that are not all-visible.
    #[must_use]
    pub fn index_only_scan(
        &self,
        stats: RelationStats,
        selectivity: f64,
        index_pages: f64,
        index_tuples: f64,
        all_visible_fraction: f64,
    ) -> Cost {
        let selectivity = clamp_selectivity(selectivity);
        let tuples = stats.tuples * selectivity;
        let index_tuples = index_tuples.max(0.0) * selectivity;
        let index_pages = self.index_pages_fetched(index_pages, selectivity);
        let index_cost =
            index_pages * self.random_page_cost + index_tuples * self.cpu_index_tuple_cost;
        let visibility =
            tuples * (1.0 - all_visible_fraction.clamp(0.0, 1.0)) * self.cpu_tuple_cost;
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

    /// Estimates the number of parallel workers for a relation of
    /// `pages` pages.
    ///
    /// Returns zero below [`CostModel::min_parallel_table_scan_size`] or when
    /// [`CostModel::max_parallel_workers_per_gather`] is zero. Otherwise the
    /// count grows as `1 + floor(log3(pages / min_size))`, capped by the knob
    /// and [`MAX_PARALLEL_WORKERS`].
    #[must_use]
    pub fn parallel_workers(&self, pages: f64) -> usize {
        if self.max_parallel_workers_per_gather == 0 || pages < self.min_parallel_table_scan_size {
            return 0;
        }
        let ratio = pages / self.min_parallel_table_scan_size.max(1.0);
        let extra = ratio.log(3.0).floor().max(0.0) as usize;
        (1 + extra)
            .min(self.max_parallel_workers_per_gather)
            .min(MAX_PARALLEL_WORKERS)
    }

    /// Costs a `Gather` node: worker work is divided by the worker count and
    /// the leader pays the setup and per-tuple transfer costs.
    #[must_use]
    pub fn gather(&self, input: Cost, rows: f64, workers: usize) -> Cost {
        if workers == 0 {
            return input;
        }
        let workers = workers.max(1) as f64;
        Cost::new(
            input.startup / workers + self.parallel_setup_cost,
            input.total / workers
                + self.parallel_setup_cost
                + rows.max(0.0) * self.parallel_tuple_cost,
        )
    }

    /// Costs a merge join over two sorted inputs.
    #[must_use]
    pub fn merge_join(
        &self,
        left: Cost,
        right: Cost,
        left_rows: f64,
        right_rows: f64,
        selectivity: f64,
        keys: usize,
    ) -> Cost {
        let selectivity = clamp_selectivity(selectivity);
        let output_rows = left_rows.max(0.0) * right_rows.max(0.0) * selectivity;
        let cpu = (left_rows.max(0.0) + right_rows.max(0.0))
            * self.cpu_operator_cost
            * keys.max(1) as f64
            + output_rows * self.cpu_tuple_cost;
        Cost::new(left.startup + right.startup, left.total + right.total + cpu)
    }

    /// Fits [`CostModel::seq_page_cost`], [`CostModel::random_page_cost`] and
    /// [`CostModel::cpu_tuple_cost`] to measured observations by ordinary
    /// least squares.
    ///
    /// The fitted model is
    /// `cost = seq_page_cost * seq_pages + random_page_cost * random_pages +
    /// cpu_tuple_cost * tuples`, with no intercept. The normal equations are
    /// solved by Gaussian elimination with partial pivoting.
    ///
    /// Returns `false` (leaving the model unchanged) when fewer than three
    /// points are supplied, the system is singular, or the solution contains a
    /// negative or non-finite coefficient.
    pub fn calibrate(&mut self, points: &BenchmarkPoints) -> bool {
        if points.points.len() < 3 {
            return false;
        }
        let mut matrix = [[0.0f64; 3]; 3];
        let mut rhs = [0.0f64; 3];
        for point in &points.points {
            let x = [point.seq_pages, point.random_pages, point.tuples];
            for row in 0..3 {
                for column in 0..3 {
                    matrix[row][column] += x[row] * x[column];
                }
                rhs[row] += x[row] * point.measured_cost;
            }
        }
        let Some(solution) = solve_3x3(matrix, rhs) else {
            return false;
        };
        if solution
            .iter()
            .any(|value| !value.is_finite() || *value < 0.0)
        {
            return false;
        }
        self.seq_page_cost = solution[0];
        self.random_page_cost = solution[1];
        self.cpu_tuple_cost = solution[2];
        true
    }

    /// Serializes the model as text.
    ///
    /// The format is one `key = value` per line, with `#` comments:
    ///
    /// ```text
    /// # rusty_planner cost model
    /// seq_page_cost = 1
    /// random_page_cost = 4
    /// cpu_tuple_cost = 0.01
    /// cpu_operator_cost = 0.0025
    /// cpu_index_tuple_cost = 0.005
    /// parallel_setup_cost = 1000
    /// parallel_tuple_cost = 0.1
    /// min_parallel_table_scan_size = 1024
    /// max_parallel_workers_per_gather = 2
    /// enable_seqscan = true
    /// enable_indexscan = true
    /// enable_bitmapscan = true
    /// enable_hashjoin = true
    /// enable_mergejoin = true
    /// enable_nestloop = true
    /// ```
    #[must_use]
    pub fn to_text(&self) -> String {
        format!(
            "# rusty_planner cost model\n\
             seq_page_cost = {}\n\
             random_page_cost = {}\n\
             cpu_tuple_cost = {}\n\
             cpu_operator_cost = {}\n\
             cpu_index_tuple_cost = {}\n\
             parallel_setup_cost = {}\n\
             parallel_tuple_cost = {}\n\
             min_parallel_table_scan_size = {}\n\
             max_parallel_workers_per_gather = {}\n\
             enable_seqscan = {}\n\
             enable_indexscan = {}\n\
             enable_bitmapscan = {}\n\
             enable_hashjoin = {}\n\
             enable_mergejoin = {}\n\
             enable_nestloop = {}\n",
            self.seq_page_cost,
            self.random_page_cost,
            self.cpu_tuple_cost,
            self.cpu_operator_cost,
            self.cpu_index_tuple_cost,
            self.parallel_setup_cost,
            self.parallel_tuple_cost,
            self.min_parallel_table_scan_size,
            self.max_parallel_workers_per_gather,
            self.enable_seqscan,
            self.enable_indexscan,
            self.enable_bitmapscan,
            self.enable_hashjoin,
            self.enable_mergejoin,
            self.enable_nestloop,
        )
    }

    /// Parses a model from [`CostModel::to_text`] output.
    ///
    /// Unknown keys are ignored; a malformed numeric or boolean value returns
    /// `None`. Missing keys keep their defaults.
    #[must_use]
    pub fn from_text(text: &str) -> Option<Self> {
        let mut model = Self::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, value) = line.split_once('=')?;
            let key = key.trim();
            let value = value.trim();
            match key {
                "seq_page_cost" => model.seq_page_cost = value.parse().ok()?,
                "random_page_cost" => model.random_page_cost = value.parse().ok()?,
                "cpu_tuple_cost" => model.cpu_tuple_cost = value.parse().ok()?,
                "cpu_operator_cost" => model.cpu_operator_cost = value.parse().ok()?,
                "cpu_index_tuple_cost" => model.cpu_index_tuple_cost = value.parse().ok()?,
                "parallel_setup_cost" => model.parallel_setup_cost = value.parse().ok()?,
                "parallel_tuple_cost" => model.parallel_tuple_cost = value.parse().ok()?,
                "min_parallel_table_scan_size" => {
                    model.min_parallel_table_scan_size = value.parse().ok()?;
                }
                "max_parallel_workers_per_gather" => {
                    model.max_parallel_workers_per_gather = value.parse().ok()?;
                }
                "enable_seqscan" => model.enable_seqscan = value.parse().ok()?,
                "enable_indexscan" => model.enable_indexscan = value.parse().ok()?,
                "enable_bitmapscan" => model.enable_bitmapscan = value.parse().ok()?,
                "enable_hashjoin" => model.enable_hashjoin = value.parse().ok()?,
                "enable_mergejoin" => model.enable_mergejoin = value.parse().ok()?,
                "enable_nestloop" => model.enable_nestloop = value.parse().ok()?,
                _ => {}
            }
        }
        Some(model)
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

/// Solves a 3x3 linear system by Gaussian elimination with partial pivoting.
fn solve_3x3(mut matrix: [[f64; 3]; 3], mut rhs: [f64; 3]) -> Option<[f64; 3]> {
    const EPSILON: f64 = 1e-12;
    for column in 0..3 {
        let mut pivot = column;
        for row in (column + 1)..3 {
            if matrix[row][column].abs() > matrix[pivot][column].abs() {
                pivot = row;
            }
        }
        if matrix[pivot][column].abs() < EPSILON {
            return None;
        }
        if pivot != column {
            matrix.swap(pivot, column);
            rhs.swap(pivot, column);
        }
        let divisor = matrix[column][column];
        for entry in &mut matrix[column][column..] {
            *entry /= divisor;
        }
        rhs[column] /= divisor;
        for row in 0..3 {
            if row == column {
                continue;
            }
            let factor = matrix[row][column];
            if factor == 0.0 {
                continue;
            }
            for entry in column..3 {
                matrix[row][entry] -= factor * matrix[column][entry];
            }
            rhs[row] -= factor * rhs[column];
        }
    }
    Some(rhs)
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
    selectivity_with_stats(expr, &no_column_statistics)
}

/// Estimates the selectivity of a filter expression using column statistics.
///
/// `lookup` maps a range-table/attribute reference to that column's
/// statistics. When no statistics are returned for a column the corresponding
/// default constant is used, so the result matches [`selectivity`].
#[must_use]
pub fn selectivity_with_stats<'a, F>(expr: &Expr, lookup: &F) -> f64
where
    F: Fn(&Var) -> Option<&'a ColumnStatistics>,
{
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
            OpKind::Eq => match comparison_with_stats(left, right, lookup) {
                Some((stats, value, _)) => equality_from_stats(stats, &value),
                None => {
                    if matches!(**left, Expr::Const(_)) || matches!(**right, Expr::Const(_)) {
                        DEFAULT_EQ_SEL
                    } else {
                        DEFAULT_INEQ_SEL
                    }
                }
            },
            OpKind::NotEq => match comparison_with_stats(left, right, lookup) {
                Some((stats, value, _)) => {
                    let equality = equality_from_stats(stats, &value);
                    (1.0 - stats.null_fraction - equality).max(0.0)
                }
                None => {
                    1.0 - if matches!(**left, Expr::Const(_)) || matches!(**right, Expr::Const(_))
                    {
                        DEFAULT_EQ_SEL
                    } else {
                        DEFAULT_INEQ_SEL
                    }
                }
            },
            OpKind::Lt | OpKind::LtEq | OpKind::Gt | OpKind::GtEq => {
                match comparison_with_stats(left, right, lookup) {
                    Some((stats, value, var_on_left)) => {
                        let oriented = if var_on_left {
                            *op
                        } else {
                            flip_operator(*op)
                        };
                        range_from_stats(stats, oriented, &value).unwrap_or_else(|| {
                            DEFAULT_INEQ_SEL * (1.0 - stats.null_fraction).max(0.0)
                        })
                    }
                    None => DEFAULT_INEQ_SEL,
                }
            }
            OpKind::Add | OpKind::Sub | OpKind::Mul | OpKind::Div | OpKind::Mod | OpKind::Exp => {
                DEFAULT_FUNCTION_SEL
            }
            OpKind::Like
            | OpKind::NotLike
            | OpKind::ILike
            | OpKind::NotILike
            | OpKind::SimilarTo
            | OpKind::NotSimilarTo
            | OpKind::Regex
            | OpKind::IRegex
            | OpKind::NotRegex
            | OpKind::NotIRegex => DEFAULT_MATCH_SEL,
        },
        Expr::Bool { op, args } => match op {
            BoolOp::And => args
                .iter()
                .map(|arg| selectivity_with_stats(arg, lookup))
                .product(),
            BoolOp::Or => {
                let complement: f64 = args
                    .iter()
                    .map(|arg| 1.0 - selectivity_with_stats(arg, lookup))
                    .product();
                1.0 - complement
            }
        },
        Expr::Not(inner) => 1.0 - selectivity_with_stats(inner, lookup),
        Expr::IsNull {
            expr: inner,
            negated,
        } => match column_stats_for_expr(inner, lookup) {
            Some(stats) => {
                if *negated {
                    1.0 - stats.null_fraction
                } else {
                    stats.null_fraction
                }
            }
            None => DEFAULT_NULL_SEL,
        },
        Expr::IsBool { value, .. } => match value {
            Some(true) => 0.5,
            Some(false) => 0.5,
            None => DEFAULT_NULL_SEL,
        },
        Expr::IsDistinctFrom { .. } => 0.5,
        Expr::Between { .. } => DEFAULT_INEQ_SEL,
        Expr::InList {
            expr: inner,
            list,
            negated,
        } => match column_stats_for_expr(inner, lookup) {
            Some(stats) => {
                let total = list
                    .iter()
                    .filter_map(constant_text)
                    .map(|value| equality_from_stats(stats, &value))
                    .sum::<f64>()
                    .min(1.0);
                if *negated { 1.0 - total } else { total }
            }
            None => (list.len() as f64 * DEFAULT_EQ_SEL).min(1.0),
        },
        Expr::Like { .. } => DEFAULT_MATCH_SEL,
        Expr::Cast { expr, .. } => selectivity_with_stats(expr, lookup),
        Expr::Func { .. }
        | Expr::Aggregate(_)
        | Expr::JsonFunction { .. }
        | Expr::JsonRecord { .. } => DEFAULT_FUNCTION_SEL,
        Expr::Case { .. }
        | Expr::Coalesce { .. }
        | Expr::NullIf { .. }
        | Expr::Greatest { .. }
        | Expr::Least { .. } => DEFAULT_FUNCTION_SEL,
        Expr::Var(_) | Expr::Param(_) => DEFAULT_UNKNOWN_SEL,
        Expr::ScalarSubquery(_) | Expr::ArraySubquery(_) | Expr::Exists(_) => DEFAULT_UNKNOWN_SEL,
        Expr::InSubquery { .. } => DEFAULT_EQ_SEL,
        Expr::AnyAllSubquery { .. } | Expr::AnyAllArray { .. } => DEFAULT_EQ_SEL,
        Expr::Unary { .. } => DEFAULT_UNKNOWN_SEL,
        Expr::Row(_)
        | Expr::Composite { .. }
        | Expr::FieldAccess { .. }
        | Expr::Array { .. }
        | Expr::Subscript { .. } => DEFAULT_UNKNOWN_SEL,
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
    join_selectivity_with_stats(quals, left_rows, right_rows, &no_column_statistics)
}

/// Estimates the selectivity of a join condition using column statistics.
///
/// For cross-side equalities where both operands are columns with a known
/// distinct count, the PostgreSQL formula `1 / max(ndistinct_left,
/// ndistinct_right)` is used. Otherwise the fallback is
/// `1 / max(left_rows, right_rows)` for equalities and [`DEFAULT_INEQ_SEL`]
/// for other conditions.
#[must_use]
pub fn join_selectivity_with_stats<'a, F>(
    quals: &[Expr],
    left_rows: f64,
    right_rows: f64,
    lookup: &F,
) -> f64
where
    F: Fn(&Var) -> Option<&'a ColumnStatistics>,
{
    if quals.is_empty() {
        return 1.0;
    }
    let left = left_rows.max(1.0);
    let right = right_rows.max(1.0);
    let mut result = 1.0;
    for qual in quals {
        result *= join_qual_selectivity(qual, left, right, lookup);
    }
    clamp_selectivity(result)
}

/// Reference-slice form of [`join_selectivity_with_stats`], allowing callers
/// that hold borrowed predicates to avoid cloning them.
pub fn join_selectivity_refs<'a, F>(
    quals: &[&Expr],
    left_rows: f64,
    right_rows: f64,
    lookup: &F,
) -> f64
where
    F: Fn(&Var) -> Option<&'a ColumnStatistics>,
{
    if quals.is_empty() {
        return 1.0;
    }
    let left = left_rows.max(1.0);
    let right = right_rows.max(1.0);
    let mut result = 1.0;
    for qual in quals {
        result *= join_qual_selectivity(qual, left, right, lookup);
    }
    clamp_selectivity(result)
}

/// Selectivity of one join condition, shared by the owned and borrowed entry
/// points.
fn join_qual_selectivity<'a, F>(
    qual: &Expr,
    left: f64,
    right: f64,
    lookup: &F,
) -> f64
where
    F: Fn(&Var) -> Option<&'a ColumnStatistics>,
{
    match qual {
        Expr::Op {
            op: OpKind::Eq,
            left: expr_left,
            right: expr_right,
            ..
        } if is_cross_equality(expr_left, expr_right) => {
            let left_stats = column_stats_for_expr(expr_left, lookup);
            let right_stats = column_stats_for_expr(expr_right, lookup);
            match (left_stats, right_stats) {
                (Some(left_stats), Some(right_stats))
                    if left_stats.distinct_count > 0.0 && right_stats.distinct_count > 0.0 =>
                {
                    let ndistinct = left_stats
                        .distinct_count
                        .max(right_stats.distinct_count)
                        .max(1.0);
                    1.0 / ndistinct
                }
                _ => 1.0 / left.max(right),
            }
        }
        _ => DEFAULT_INEQ_SEL,
    }
}

fn no_column_statistics<'a>(_var: &Var) -> Option<&'a ColumnStatistics> {
    None
}

/// Strips casts around an expression.
fn strip_casts(mut expr: &Expr) -> &Expr {
    while let Expr::Cast { expr: inner, .. } = expr {
        expr = inner;
    }
    expr
}

/// Returns a constant's text form, matching `Datum`'s text rendering.
fn constant_text(expr: &Expr) -> Option<String> {
    match strip_casts(expr) {
        Expr::Const(constant) => match &constant.value {
            ConstValue::String(value) | ConstValue::Number(value) => Some(value.clone()),
            ConstValue::Boolean(value) => Some(if *value { "t" } else { "f" }.to_owned()),
            ConstValue::Null => None,
        },
        _ => None,
    }
}

fn column_stats_for_expr<'a, F>(expr: &Expr, lookup: &F) -> Option<&'a ColumnStatistics>
where
    F: Fn(&Var) -> Option<&'a ColumnStatistics>,
{
    match strip_casts(expr) {
        Expr::Var(var) if var.varlevelsup == 0 => lookup(var),
        _ => None,
    }
}

fn comparison_with_stats<'a, F>(
    left: &Expr,
    right: &Expr,
    lookup: &F,
) -> Option<(&'a ColumnStatistics, String, bool)>
where
    F: Fn(&Var) -> Option<&'a ColumnStatistics>,
{
    if let (Some(stats), Some(value)) = (
        column_stats_for_expr(left, lookup),
        constant_text(right),
    ) {
        return Some((stats, value, true));
    }
    if let (Some(value), Some(stats)) = (
        constant_text(left),
        column_stats_for_expr(right, lookup),
    ) {
        return Some((stats, value, false));
    }
    None
}

fn equality_from_stats(stats: &ColumnStatistics, value: &str) -> f64 {
    if let Some((_, frequency)) = stats
        .common_values
        .iter()
        .find(|(candidate, _)| candidate == value)
    {
        return frequency.clamp(0.0, 1.0);
    }
    let mcv_total: f64 = stats.common_values.iter().map(|(_, freq)| *freq).sum();
    let remaining = (1.0 - stats.null_fraction - mcv_total).max(0.0);
    let remaining_distinct =
        (stats.distinct_count - stats.common_values.len() as f64).max(1.0);
    remaining / remaining_distinct
}

const fn flip_operator(op: OpKind) -> OpKind {
    match op {
        OpKind::Lt => OpKind::Gt,
        OpKind::LtEq => OpKind::GtEq,
        OpKind::Gt => OpKind::Lt,
        OpKind::GtEq => OpKind::LtEq,
        other => other,
    }
}

fn range_from_stats(
    stats: &ColumnStatistics,
    op: OpKind,
    value: &str,
) -> Option<f64> {
    let min = stats.min.as_deref()?.parse::<f64>().ok()?;
    let max = stats.max.as_deref()?.parse::<f64>().ok()?;
    let value = value.parse::<f64>().ok()?;
    if !min.is_finite() || !max.is_finite() || !value.is_finite() {
        return None;
    }
    let non_null = (1.0 - stats.null_fraction).max(0.0);
    let fraction = if (max - min).abs() < f64::EPSILON {
        match op {
            OpKind::Lt => {
                if value > min {
                    1.0
                } else {
                    0.0
                }
            }
            OpKind::LtEq => {
                if value >= min {
                    1.0
                } else {
                    0.0
                }
            }
            OpKind::Gt => {
                if value < min {
                    1.0
                } else {
                    0.0
                }
            }
            OpKind::GtEq => {
                if value <= min {
                    1.0
                } else {
                    0.0
                }
            }
            _ => 0.0,
        }
    } else {
        match op {
            OpKind::Lt | OpKind::LtEq => (value - min) / (max - min),
            OpKind::Gt | OpKind::GtEq => (max - value) / (max - min),
            _ => 0.0,
        }
        .clamp(0.0, 1.0)
    };
    Some(fraction * non_null)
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

    #[test]
    fn calibration_recovers_known_coefficients() {
        let mut model = CostModel::new();
        let points = super::BenchmarkPoints::new(vec![
            super::BenchmarkPoint {
                seq_pages: 10.0,
                random_pages: 1.0,
                tuples: 100.0,
                measured_cost: 10.0 + 4.0 + 2.0,
            },
            super::BenchmarkPoint {
                seq_pages: 1.0,
                random_pages: 10.0,
                tuples: 100.0,
                measured_cost: 1.0 + 40.0 + 2.0,
            },
            super::BenchmarkPoint {
                seq_pages: 5.0,
                random_pages: 5.0,
                tuples: 300.0,
                measured_cost: 5.0 + 20.0 + 6.0,
            },
            super::BenchmarkPoint {
                seq_pages: 20.0,
                random_pages: 2.0,
                tuples: 50.0,
                measured_cost: 20.0 + 8.0 + 1.0,
            },
        ]);
        assert!(model.calibrate(&points));
        assert!((model.seq_page_cost - 1.0).abs() < 1e-9);
        assert!((model.random_page_cost - 4.0).abs() < 1e-9);
        assert!((model.cpu_tuple_cost - 0.02).abs() < 1e-9);
    }

    #[test]
    fn calibration_rejects_singular_or_short_input() {
        let mut model = CostModel::new();
        assert!(!model.calibrate(&super::BenchmarkPoints::default()));
        let collinear = super::BenchmarkPoints::new(vec![
            super::BenchmarkPoint {
                seq_pages: 1.0,
                random_pages: 2.0,
                tuples: 3.0,
                measured_cost: 1.0,
            },
            super::BenchmarkPoint {
                seq_pages: 2.0,
                random_pages: 4.0,
                tuples: 6.0,
                measured_cost: 2.0,
            },
            super::BenchmarkPoint {
                seq_pages: 3.0,
                random_pages: 6.0,
                tuples: 9.0,
                measured_cost: 3.0,
            },
        ]);
        assert!(!model.calibrate(&collinear));
    }

    #[test]
    fn index_only_cost_drops_as_pages_become_all_visible() {
        let model = CostModel::new();
        let stats = RelationStats::new(10.0, 1000.0, 32);
        let invisible = model.index_only_scan(stats, 0.01, 1.0, 1000.0, 0.0);
        let visible = model.index_only_scan(stats, 0.01, 1.0, 1000.0, 1.0);
        assert!(visible.total < invisible.total);
    }

    #[test]
    fn calibration_rejects_a_negative_coefficient() {
        let mut model = CostModel::new();
        let points = super::BenchmarkPoints::new(vec![
            super::BenchmarkPoint {
                seq_pages: 1.0,
                random_pages: 0.0,
                tuples: 0.0,
                measured_cost: -1.0,
            },
            super::BenchmarkPoint {
                seq_pages: 0.0,
                random_pages: 1.0,
                tuples: 0.0,
                measured_cost: 1.0,
            },
            super::BenchmarkPoint {
                seq_pages: 0.0,
                random_pages: 0.0,
                tuples: 1.0,
                measured_cost: 1.0,
            },
        ]);
        assert!(!model.calibrate(&points));
    }

    #[test]
    fn parallel_worker_estimation_respects_knobs() {
        let mut model = CostModel::new();
        assert_eq!(model.parallel_workers(10.0), 0);
        model.min_parallel_table_scan_size = 1.0;
        model.max_parallel_workers_per_gather = 4;
        assert_eq!(model.parallel_workers(1.0), 1);
        assert!(model.parallel_workers(100.0) >= 2);
        assert!(model.parallel_workers(100.0) <= 4);
        model.max_parallel_workers_per_gather = 0;
        assert_eq!(model.parallel_workers(100.0), 0);
    }
}
