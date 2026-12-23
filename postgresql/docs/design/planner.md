# The planner

This chapter documents `rusty_planner`: query analysis, rewrite, the plan node
inventory, path generation, join search, the cost model, merge joins, window
and grouping-set planning, subquery planning, index paths and pathkeys, and
EXPLAIN.

The pipeline is `rusty_sql` AST → `analyze` → `rewrite` → `planner` → `Plan` →
`explain` (`rusty_planner/src/lib.rs`). The crate is `#![forbid(unsafe_code)]`
with no third-party dependencies.

## 1. Analysis

Entry points (`rusty_planner/src/analyze.rs`):

- `analyze(catalog, statement) -> Query` dispatches on
  `Statement::{Select,Insert,Update,Delete,CreateTable}`, unwraps `Explain`,
  rejects `Empty` with `Syntax("empty statement")` and everything else with
  `Unsupported("planning {} statements")`, then calls `rewrite`.
- `analyze_statement` parses one SQL string, rejects zero or multiple
  statements, and turns a parse error near `LATERAL` into
  `Unsupported("LATERAL subqueries ...")`.
- `analyze_index_expression` re-parses text as `SELECT <text>` for index
  expression columns and partial-index predicates.

### 1.1 Range table

Each `FROM`/`USING` item becomes a `RangeTblEntry` with 1-based
`rte_index`, an alias defaulting to the relation name, visible attributes as
`ResolvedColumn { name, attnum, type_oid, not_null, hidden_from_star }`, and
the namespace from the catalog (`analyze_from_relation`, `base_rte`). Scanning
an index relation is rejected. Comma-separated `FROM` items become left-deep
`JoinType::Cross` nodes (`analyze_from_items`).

`ON` quals become conjuncts; `USING` generates `Expr::Op{Eq}` equalities and
marks the right column `hidden_from_star` (the left for `RIGHT JOIN`)
(`hide_column`). Duplicate aliases are rejected with `AmbiguousAlias`
(`push_rte`). Column alias lists must match the column count.

### 1.2 Name resolution

Relations resolve through the catalog search path: one-part names via
`Catalog::relation`, two-part via namespace + relation, more parts are a
syntax error (`resolve_relation`).

Column references support one, two or three parts (column / table.column /
schema.table.column). `resolve_column_ref` searches each enclosing range-table
level innermost-first and records `varlevelsup = level`. Zero matches map to
`UndefinedColumn` or `UndefinedTable` depending on the part count. `*`
expansion walks the range table, honours `hidden_from_star` and builds `Var`s
in attribute order (`expand_star`). A target that is not a `Var`, `Func`,
`Aggregate` or `Cast` is named `?column?` (`output_name`).

### 1.3 Aggregates and windows

Aggregates are limited to `count`, `sum`, `avg`, `min`, `max`
(`is_aggregate_name`); result types come from `aggregate_result_type`
(`count` → `int8`, `sum(int4)` → `int8`, `avg` → `numeric`/`float8`).

Aggregate placement is enforced by an `allow_aggregates` flag: `WHERE`, `ON`,
`GROUP BY` and aggregate arguments are analyzed with `false`, producing
`PlannerError::Grouping`.

Window calls go through `analyze_window_function`: named windows are resolved
and merged with base windows (depth limit 16, `merge_window_spec`); frames
default to `RANGE UNBOUNDED PRECEDING .. CURRENT ROW` when ordered, else the
whole partition (`WindowFrame::default_for`); arity and types are validated and
result types computed. Window functions are forbidden in `WHERE`, `HAVING` and
`GROUP BY` (`PlannerError::Window`).

### 1.4 Subqueries

`FROM` subqueries require an alias; their output columns become the range-table
entry's columns with `relkind: Table` and `relation_oid: Oid::INVALID`.
Correlated `LATERAL` subqueries are rejected after analysis
(`query_has_outer_refs`). Scalar, `EXISTS`, `IN`, `ANY` and `ALL` subqueries are
analyzed with the enclosing levels; single-column cardinality is enforced; the
resulting `Expr` variants carry the analyzed `SelectQuery`.

### 1.5 Type checking

`common_type` (`rusty_planner/src/types.rs`) promotes numerics by rank
`int2 < int4 < int8 < numeric < float4 < float8`, lets `unknown` adopt the other
side, collapses string types to `text`, and allows date/timestamp/timestamptz
combinations. `coerce_to` assigns a type to `unknown` constants without a cast
node and otherwise inserts `Expr::Cast` when `can_coerce_implicit` holds, else
`TypeMismatch`. Explicit `::` casts are accepted unchecked. Boolean contexts
(`WHERE`, `ON`, `HAVING`, `NOT`, `CASE/WHEN`) require `bool` or `unknown`.

### 1.6 Rejections

`PlannerError` covers: empty statements; unsupported statement kinds (`MERGE`,
`CREATE INDEX`, `DROP`, ...); index relations as scans; empty `IN` lists;
`LIKE ... ESCAPE`; `ARRAY(subquery)`, array subscripts, composite field access,
JSON functions, `JSON_TABLE`; unknown function names (there is no catalog
function lookup); `DISTINCT`/`FILTER` in scalar or window functions; `ORDER BY`
inside a function; aggregates in `WHERE`/`GROUP BY`; window functions in
`WHERE`/`HAVING`/`GROUP BY`; bad window arity; invalid frame bounds; window
definition cycles; `GROUPING()` with `*`/`DISTINCT`/`FILTER`; unknown or array
type names; non-constant or negative `LIMIT`/`OFFSET`; set-operation column
count or type mismatches; ungrouped columns; `DISTINCT ON` not matching the
`ORDER BY` prefix; `INSERT` count mismatches, duplicate target columns,
`ON CONFLICT`; `PARTITION BY` in `CREATE TABLE`; nested
`GROUPING SETS/ROLLUP/CUBE` inside `ROLLUP`/`CUBE`.

## 2. Rewrite

`rewrite(query) -> RewriteOutcome { query, rewritten }`
(`rusty_planner/src/rewrite.rs`) is 104 lines including tests. It scans the
range table and returns `Unsupported` (`0A000`) for any entry whose `relkind`
is `View` or `MaterializedView`; otherwise it returns the query unchanged with
`rewritten: false`.

It does **not** expand views, apply `_RETURN` or user rules, or handle
`INSTEAD` rules. Views are rejected rather than silently planned against empty
storage.

## 3. Plan nodes

`Plan` has 29 variants (`rusty_planner/src/plan.rs`):

```
SeqScan IndexScan IndexOnlyScan BitmapIndexScan BitmapHeapScan
SubqueryScan Unique SetOp Append SubPlan InitPlan Filter Project Sort Limit
NestedLoopJoin HashJoin MergeJoin Gather HashAggregate Grouping Result Values
WindowAgg CreateTable Insert Update Delete
```

Notable payloads:

- `IndexScan { index_cond, filter, pathkeys }`;
- `IndexOnlyScan` adds `heap_fetches`;
- `BitmapIndexScan`/`BitmapHeapScan` carry `recheck_cond`;
- `SubqueryScan { correlated, params }`;
- `SetOpPlan { op, all, strategy: SetOpStrategy::{Hash,Sorted}, pathkeys }`;
- `SubPlan`/`InitPlan { id, kind: SubPlanKind, subplan, params, parent }`;
- `HashJoin { build, probe, hash_condition, join_filter, null_aware,
  parallel_aware }`;
- `MergeJoin { merge_clauses, join_filter, null_aware }`;
- `Gather { workers, single_copy }`;
- `GroupingPlan { set_masks: Vec<u32> }`;
- `WindowAggPlan`, `ValuesPlan` and the DML nodes.

Every node exposes `stats: NodeStats { cost, rows, width }`. `Plan::node_name`
gives the EXPLAIN label and `Plan::pathkeys` derives ordering from sorts, index
scans, merge joins, aggregates, windows, `Append` (`common_pathkeys`), `SetOp`,
`Filter`, `Limit`, `Grouping` and pass-through `Project`s.

## 4. Scan paths

`best_scan` builds one plan per range-table entry and keeps the cheapest by
effective cost (cost plus any sort still needed for `required_sort`)
(`rusty_planner/src/planner.rs`).

- **Sequential scan** with pushed single-relation filters. With
  `enable_seqscan` off, `DISABLE_PATH_COST = 1.0e10` is added. A parallel scan
  under `Gather` is considered only when `parallel_workers(pages) > 0`; with
  the placeholder 10-page relations this never triggers by default.
- **Index scan / index-only scan** for every index from the registry or
  catalog (`indexes_for`). Expression columns and partial predicates are
  resolved through `analyze_index_expression`; an index whose analysis fails
  is skipped (`resolve_index`).
  - Partial indexes are used only when `conjuncts_imply` proves the filters
    imply the predicate. That check is conservative and syntactic: `AND`
    piecewise, `OR` branch-wise, `=` implies `IS NOT NULL`, `>` implies `>=`,
    `<` implies `<=`; no arithmetic or transitivity.
  - `match_index` consumes equality conditions first, then exact expression
    matches, then `IN` lists (`count * 0.005`), then at most one range
    condition, stopping at the first unmatched column.
  - If no filter matches, `match_order_only` may still use the index to
    satisfy the required sort (a full index scan).
  - Pathkeys come from the index columns after the equality prefix
    (`resolved_pathkeys`).
- **Bitmap** `BitmapIndexScan` + `BitmapHeapScan` with `recheck_cond` and a
  residual filter, when cheaper and `enable_bitmapscan` is on.

There are **no parameterised paths**: an index scan cannot be driven by an
outer relation's values. There is no index-skip scan. Nested-loop paths carry
no pathkeys.

## 5. Join search

- If the join tree contains any outer join, no reordering happens:
  `plan_direct_tree` follows the syntactic tree
  (`plan_from_where`, `has_outer_join`).
- Otherwise `plan_inner_joins` uses exhaustive **bushy dynamic programming**
  for at most **8** relations and a **greedy** heuristic above 8
  (`rusty_planner/src/planner.rs:plan_inner_joins`). The module docs say "up to
  four relations", which contradicts the code.

DP state:

```
mask over the relation list
best[mask] = Vec<DpEntry> { cost, rows, width, pathkeys, tree }
singletons seeded from each scan
for each mask with >= 2 bits:
    left_mask enumerates submasks containing the lowest bit
    cross best[left] x best[right]
```

Pruning: `prune_entries` keeps only the cheapest entry per distinct `pathkeys`
vector, sorts by total cost then rows, and truncates to
`MAX_DP_ENTRIES_PER_SET = 4`. The final tree is the minimum-cost entry of the
full mask, ties broken by rows.

For each candidate split, `join_candidate` costs a hash join (build side =
smaller, optionally wrapped in `Gather` with `max_parallel_workers_per_gather`),
a merge join (only if cross-side equality merge pairs exist, sorting inputs
whose pathkeys do not match) and a nested loop, keeping the cheapest enabled
alternative (`consider`, threshold `1e-9`). Output rows are
`left.rows * right.rows * join_selectivity`, floored at 1 when both inputs are
non-empty.

A predicate is offered to a split only when all its relations are covered and
it is not already fully inside one side (`available_predicates`).

Greedy: start from the cheapest scan, then repeatedly add the relation whose
`join_candidate` is best (lower cost, then fewer rows), for O(n²) candidates
overall (`greedy_join`).

Join selectivity (`rusty_planner/src/cost.rs` module docs): because there are
no statistics, an equality join assumes `ndistinct = rows` and multiplies
`1 / max(ndistinct_left, ndistinct_right)` per equality pair; without an
equality it uses `DEFAULT_INEQ_SEL`, and a cross product is 1.0.

## 6. Cost model

Constants (`rusty_planner/src/cost.rs`):

```
SEQ_PAGE_COST                   1.0
RANDOM_PAGE_COST                4.0
CPU_TUPLE_COST                 0.01
CPU_OPERATOR_COST             0.0025
CPU_INDEX_TUPLE_COST          0.005
PARALLEL_SETUP_COST        1000.0
PARALLEL_TUPLE_COST           0.1
MIN_PARALLEL_TABLE_SCAN_SIZE 1024.0
MAX_PARALLEL_WORKERS_PER_GATHER  2
MAX_PARALLEL_WORKERS            8
BLOCK_SIZE                 8192.0
DEFAULT_TABLE_PAGES          10.0
DEFAULT_TABLE_TUPLES       1000.0
DEFAULT_TUPLE_WIDTH          32
```

Selectivity defaults:

```
DEFAULT_EQ_SEL        0.005
DEFAULT_INEQ_SEL      1/3
DEFAULT_MATCH_SEL     0.005
DEFAULT_NULL_SEL      0.005
DEFAULT_FUNCTION_SEL  1/3
DEFAULT_UNKNOWN_SEL   0.005
DEFAULT_NULL_FRACTION 0.01
MIN_SELECTIVITY       0.0001
```

`selectivity(expr)`: constants (`TRUE` → 1, `FALSE` → 0, `NULL` → unknown);
equality with a constant → `DEFAULT_EQ_SEL`; equality without → 
`DEFAULT_INEQ_SEL`; ranges → `DEFAULT_INEQ_SEL`; `AND` multiplies; `OR` is
`1 - ∏(1 - s)`; `NOT` is `1 - s`; `IS NULL` → `DEFAULT_NULL_SEL`; an `IN` list
→ `len * 0.005` capped at 1; `LIKE` → `DEFAULT_MATCH_SEL`; `IN`/`ANY`/`ALL`
subqueries → `DEFAULT_EQ_SEL`; window functions → 1.

Relation statistics are placeholders: always 10 pages, 1000 tuples, width
`24 + Σ type_width` (minimum 1), with a fixed per-type width table
(`RelationStats::placeholder`, `tuple_width`, `type_width`).

Formulas (`CostModel`):

- `seq_scan`: rows = tuples·sel; startup = pages·seq_page_cost; total =
  startup + max(tuples·cpu_tuple_cost + tuples·sel·cpu_operator_cost,
  rows·cpu_tuple_cost).
- `index_scan`: index pages `ceil(max(index_pages,1)·sel)`, heap pages
  `ceil(pages·sel)`; index cost = index_pages·random + index_tuples·sel·cpu_index;
  heap = c·heap_pages·seq + (1-c)·tuples·random; CPU =
  tuples·(cpu_tuple + cpu_operator); startup = index, total = index + heap + CPU.
- `index_only_scan`: no heap pages; visibility =
  tuples·(1 - all_visible)·cpu_tuple.
- `bitmap_index`: index_pages·random + index_tuples·(cpu_index + cpu_operator);
  `bitmap_heap` charges heap pages at
  `random - (random - seq)·correlation` plus tuple CPU.
- `sort`: comparisons = rows·log2(rows); CPU =
  comparisons·2·cpu_operator + rows·cpu_tuple; startup = input.total; total =
  input.total + CPU (width ignored).
- `hash_join`: startup = build.total + build_rows·cpu_operator +
  probe.startup; total adds probe.total + probe_rows·cpu_operator +
  probe_rows·build_rows·sel·cpu_tuple.
- `merge_join`: startup = left.startup + right.startup; total =
  left.total + right.total + (left_rows + right_rows)·cpu_operator·keys +
  output_rows·cpu_tuple.
- `nested_loop`: rescan = outer_rows·inner.total; CPU =
  outer·inner·cpu_operator·max(quals,1) + outer·inner·sel·cpu_tuple; startup =
  outer.startup + inner.startup; total = outer.total + rescan + CPU.
- `hash_aggregate`: input_rows·cpu_operator·max(aggregates,1) +
  groups·cpu_tuple.
- `window_agg`: rows·cpu_operator·functions·(1 + frame_factor), where
  `frame_cost_factor` is `ROWS 1.0`, `RANGE 2.0`, `GROUPS 2.5`, plus 0.5 for any
  `EXCLUDE`.
- `limit`: scales input cost linearly by `output/input`, keeps startup, adds
  output·cpu_tuple.
- `gather`: divides worker cost by workers, adds `parallel_setup_cost` and
  rows·parallel_tuple_cost; `parallel_workers(pages)` is 0 below the minimum
  size, else `1 + floor(log3(pages/min_size))` capped.
- `estimate_groups(rows, keys)` = `max(rows·0.1^min(keys,6), 1).min(rows)`.
- `calibrate` fits `seq_page_cost`, `random_page_cost`, `cpu_tuple_cost` by
  least squares (3x3 normal equations, Gaussian elimination), refusing fewer
  than 3 points or a non-finite/negative solution.

## 7. Merge joins, window, grouping sets, DISTINCT, ORDER BY, set ops

- **Merge joins** are generated: in the DP when cross-side equality merge
  pairs exist (`merge_pair`), in the outer-join path only if the outer side is
  already sorted, and in semi-join planning. Inputs get a `Sort` when pathkeys
  do not match; non-key quals become `join_filter` (`is_merge_key`).
- **Window planning** (`plan_windows`) groups functions with identical
  `partition_by`, `order_by` and `frame`, sorts once on partition + order keys
  if pathkeys do not satisfy them, and emits one `WindowAgg` per group,
  chaining groups.
- **Grouping sets** (`plan_grouping_sets`) plans one `HashAggregate` per set
  over a clone of the input, combines them with `Append` when there is more than
  one, then adds a `Grouping` node carrying `set_masks` (the first `GROUP BY`
  expression is the most significant bit; `grouping_mask`). Plain aggregation
  plus `HAVING` is `HashAggregate` followed by `Filter` (`plan_aggregation`).
  There is no sort-based aggregate.
- **DISTINCT** is a `HashAggregate` over the target list (`plan_distinct`).
  **DISTINCT ON** sorts on the `ORDER BY` (or the `DISTINCT ON` expressions)
  and applies `Unique` on the first keys (`plan_unique`, `distinct_sort_keys`).
- **ORDER BY** adds `Sort` only if `pathkeys_satisfy` fails. **LIMIT/OFFSET**
  adds `Limit` with `rows = min(input - offset, limit)` and a scaled cost
  (`plan_sort`, `plan_limit`).
- **Set operations**: `UNION ALL` is `Append`; other combinations choose
  `SetOpStrategy::Sorted` when sorted cost <= hash cost + 1e-9, else `Hash`.
  Row estimates: `estimate_groups` for `UNION`,
  `min(left,right)·0.5` (or `min` for `ALL`) for `INTERSECT`,
  `left·0.5` / `max(left-right,0)` for `EXCEPT` (`plan_set_operation`).

## 8. Subquery planning

- **FROM subqueries** become `SubqueryScan` with the subquery planned
  recursively. Predicates are pushed into the subquery only if it is a plain
  `SELECT` (no set op, grouping, `HAVING`, `DISTINCT`, `LIMIT`, `OFFSET`), has
  no aggregate targets, and each predicate is a comparison or `IS NULL` on one
  output column (`subquery_scan`, `pushdown_into_subquery`,
  `pushdown_simple_filter`, `var_replacement`).
  `correlated`/`params` come from `subquery_correlation` (`varlevelsup > 0`;
  params are level-1 vars deduplicated by `(varno, varattno)`).
- **Expression subqueries** are collected from targets, `WHERE`, `HAVING`,
  `ORDER BY` and `DISTINCT ON` (`collect_subqueries`) and wrapped around the
  finished plan in reverse order as `InitPlan` (uncorrelated) or `SubPlan`
  (correlated), numbered from 1 (`wrap_subplans`). A correlated subplan's total
  cost is multiplied by the parent row count.
- **IN / NOT IN / = ANY / <> ALL** become hash semi/anti joins when the
  subquery is `semi_joinable` (no set op, grouping, `HAVING`, `DISTINCT`,
  limit/offset; at most one range-table entry; a single non-aggregate target)
  and uncorrelated (`extract_semi_joins`). `NOT IN` becomes a null-aware anti
  join; a statically `NULL` inner key becomes `Filter(false)`; the row estimate
  is `0.9801` of the anti-join estimate. A merge alternative is considered if
  `enable_mergejoin` and it is cheaper.
- **EXISTS is not decorrelated**: it stays a `SubPlan`.

## 9. EXPLAIN

`explain(plan) -> String` renders PostgreSQL-style **text only**; `explain_plan`
is an alias (`rusty_planner/src/explain.rs`). There are no options: no
`ANALYZE`, `VERBOSE`, `COSTS`, `BUFFERS` or `FORMAT JSON/XML/YAML`. `analyze`
discards `EXPLAIN` options entirely and plans the inner statement
(`rusty_planner/src/analyze.rs:analyze`).

Layout: the root has no arrow; children are prefixed `->  ` and indented six
spaces per level; details are indented two spaces under the node. Each node
prints

```
Label  (cost=startup..total rows=N width=W)
```

with two decimals and rows rounded to an integer, at least 1 for non-zero
estimates (`format_rows`). Details include `Filter`, `Index Cond`,
`Recheck Cond`, `Heap Fetches`, `Hash Cond`, `Merge Cond`, `Join Filter`, a
`Hash` child node, `Group Key`, `Grouping Key`, `Grouping Masks`, `Sort Key`,
`Output`, `Partition Key`, `Order Key`, `Frame`, `Window Functions`,
`Workers Planned`, `Access Method`, `One-Time Filter`, `Set:` and
`Returning:`. `InitPlan N (returns $0)` and `SubPlan N` print their subplan
then the parent (`node_label`, `node_details`, `render`). Expressions render in
PostgreSQL notation (`LIKE` as `~~`/`!~~`/`~~*`/`!~~*`, casts as `(expr)::type`,
subqueries as `(SubPlan)`).

## 10. Error taxonomy

`PlannerError` (`rusty_planner/src/error.rs`):

| variant | SQLSTATE |
|---|---|
| `UndefinedTable` | 42P01 |
| `UndefinedColumn` | 42703 |
| `AmbiguousAlias` | 42P09 |
| `AmbiguousColumn` | 42702 |
| `DuplicateAlias` | 42712 |
| `DuplicateColumn` | 42701 |
| `TypeMismatch` | 42804 |
| `Grouping` | 42803 |
| `InvalidColumnReference` | 42P10 |
| `Window` | 42P20 |
| `UndefinedObject` | 42704 |
| `Unsupported` | 0A000 |
| `Syntax` | 42601 |

Each variant stores an optional 1-based source position; `sqlstate()`,
`code()`, `position()` and `with_position()` expose it. `Display` prints
PostgreSQL-style messages followed by ` at character N` when a position is
known.

## 11. Concurrency and security

The planner is a pure function over the AST and catalog: no shared mutable
state, no I/O, no `unsafe`. It runs per query. All name resolution is against
catalog lookups; identifier lengths are enforced by the catalog's name type,
and the planner never interpolates user text into file paths or commands.

## 12. Complexity notes

- **Analysis**: column resolution is O(depth · rtes · cols) per reference
  (`resolve_column_ref`); star expansion is O(cols). Grouping-set expansion is
  a cross product (`CUBE` yields `2^n`, `ROLLUP` `n+1`) with linear
  de-duplication, O(sets² · exprs) (`analyze_group_by`,
  `expand_grouping_item`).
- **Join DP**: for `n <= 8`, total candidates `Σ_S 2^{|S|-1} · E²` =
  `O(3^n · E²)` with `E <= 4`; pruning is O(k²) per subset. Above 8 relations,
  greedy is O(n²) join-candidate evaluations.
- **Index matching**: O(index columns · filters) per index (`match_index`);
  partial-index implication recurses over the predicate tree.
- **Subquery planning** is recursive per `SelectQuery`; correlated subplans
  add subplan cost times parent rows.

## 13. Known gaps

- **View and rule rewriting is a stub**: views and materialized views are
  rejected with `0A000`, never expanded (`rusty_planner/src/rewrite.rs`).
- **No statistics**: relations are always 10 pages / 1000 tuples
  (`rusty_planner/src/cost.rs:RelationStats::placeholder`); indexes default to
  correlation 0.0, all-visible fraction 0.9, pages 10% of the heap, tuples =
  heap tuples (`rusty_planner/src/index.rs`).
- **Doc/code mismatch**: the module doc says DP "for up to four relations" but
  `plan_inner_joins` uses `relations.len() <= 8`
  (`rusty_planner/src/planner.rs`).
- **No parameterised paths / no index nested loop**: each relation is planned
  independently (`Planner::build_scans`).
- **No subquery pull-up**: `FROM` subqueries always stay `SubqueryScan` plus
  pushdown (`Planner::subquery_scan`).
- **`EXISTS` is not decorrelated**; only `IN`/`ANY`/`ALL` become semi/anti
  joins (`extract_semi_joins`).
- **Hash aggregation only**: no sorted `GroupAggregate`; `HAVING` is a separate
  `Filter` (`plan_aggregation`, `apply_filters`).
- **Grouping sets are N separate aggregates** over cloned inputs plus
  `Append`, not one native aggregate (`plan_grouping_sets`).
- **No top-N or incremental sort**: `Sort` is always a full sort, even under
  `Limit` (`plan_sort`, `plan_select`).
- **No CTE handling**: `analyze_select_levels` only dispatches
  `Simple`/`Nested`/`SetOp` bodies.
- **No LATERAL**: the SQL front end cannot represent it, and correlated
  `LATERAL` is rejected (`analyze_statement`, `analyze_from_relation`).
- **No catalog function or type lookup**: scalar functions and type names come
  from hard-coded tables (`analyze_function`, `scalar_function_type`,
  `resolve_type_name`).
- **`PlannerError::DuplicateAlias` is never constructed**; duplicate aliases
  raise `AmbiguousAlias` (`rusty_planner/src/analyze.rs:push_rte`).
- **EXPLAIN options are ignored and output is text only**
  (`rusty_planner/src/explain.rs`, `rusty_planner/src/analyze.rs`).
- **Outer-join planning ignores two enable flags**: `plan_direct_tree`
  considers hash joins without consulting `enable_hashjoin`, and
  `enable_nestloop` only affects the DP (`plan_direct_tree`, `join_candidate`).
