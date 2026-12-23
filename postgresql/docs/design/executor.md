# The executor

This chapter documents `rusty_exec`: the vectorized execution model, the
operator inventory, the pull and push paths, spill to disk, parallelism, window
functions, subplans, row locking, memory accounting and EXPLAIN ANALYZE
instrumentation.

`rusty_exec/src/lib.rs` declares `#![forbid(unsafe_code)]` and
`#![deny(missing_docs)]`.

## 1. Execution model

Two styles share one operator set (`rusty_exec/src/lib.rs` module docs):

- **Pull** is the compatibility path. `ExecNode::next_batch` returns a `Batch`
  or `None`, and `Executor::execute` drains the root
  (`rusty_exec/src/exec.rs`).
- **Push** drives a plan segment. `Executor::pipeline` peels a contiguous
  top-of-plan chain of `Filter`/`Project` into `Stage::Filter`/`Stage::Project`,
  optionally terminates on a `HashAggregate` with an `AggregateSink`, and
  `Pipeline::run` drains a pull source through the stages into a `PushSink`
  (`rusty_exec/src/push.rs`). Only streaming nodes become stages; every
  blocking operator stays a pull source whose output is pushed onward.
  `Executor::execute_push` runs this path; both paths produce identical
  results.

Operators are compiled by one enum match into `Box<dyn ExecNode>`
(`Compiler::compile_plan_inner`), so dispatch is dynamic per batch. When a
cancel flag is configured each node is wrapped in `CancelNode`, and when
metrics are enabled in `InstrumentedNode` (`Compiler::compile_plan`).

### 1.1 Batches and vectors

```
Batch { columns: Vec<Vector>, len: usize }
```

The explicit length makes zero-column, non-empty batches legal
(`rusty_exec/src/vector.rs:Batch`). `Vector` variants are `Null`, `Bool`,
`Int2`, `Int4`, `Int8`, `Float4`, `Float8`, `Numeric`, `Text`, `Bytes`,
`Datum` and `Dictionary`.

There is **no selection vector**: `Batch::filter`/`Vector::filter` build new
columns from a `&[bool]` mask.

`DEFAULT_BATCH_SIZE = 1024`; a batch size of 1 is row mode; the compiler clamps
to at least 1 (`rusty_exec/src/exec.rs:DEFAULT_BATCH_SIZE`, `ExecConfig`).
Types outside the vector model (`date`, `time`, `timestamp`, `interval`,
`json`, arrays) are carried as their PostgreSQL text output
(`Vector::try_from_datums`).

### 1.2 Expressions

Expressions compile to `CompiledExpr` over a `Layout` (slot -> rtable/attno
plus key expression) and evaluate one row at a time per batch, calling the
`rusty_funcs::Registry` per row (`rusty_exec/src/expr.rs`). Predicate masks
treat SQL NULL as false (`rusty_exec/src/operators/mod.rs:predicate_mask`).

Subquery expressions are compiled against a `SubqueryScope` claimed by id and
kind (`Scalar`, `Exists`, `In`, `Any`, `All`). Correlated outer columns are
resolved at compile time and substituted as literals; the scalar form enforces
the one-row rule at runtime (`rusty_exec/src/expr.rs:ExprCompiler::compile`,
`scalar_value`).

### 1.3 Storage and index interfaces

The executor does not depend on a particular heap or columnar store:

- `TableProvider` supplies scans through a `TableCursor`;
- `TableSink` receives modifications;
- `InMemoryTable` is a ready-made implementation used by tests and for
  embedding (`rusty_exec/src/provider.rs`).
- `IndexProvider` exposes index scans as `KeyRange` values built from
  `KeyBound`s, returning `Tid`s and `TidBitmap`s
  (`rusty_exec/src/index.rs`).
- `InMemoryIndex` re-sorts all entries on every insert and scans linearly;
  `InMemoryTable::update`/`delete` locate rows by linear equality search
  (`rusty_exec/src/index.rs`, `rusty_exec/src/provider.rs`).

### 1.4 Cancellation and push path

`CancelNode` checks an `Arc<AtomicBool>` at batch boundaries and returns
`ExecError::Cancelled` (`SQLSTATE 57014`) when it is set
(`rusty_exec/src/exec.rs:CancelNode`). In the push path, `Pipeline` holds the
ordered `Stage`s, `AggregateSink` terminates a pipeline on a hash aggregate and
`CollectSink` collects output batches (`rusty_exec/src/push.rs`).

## 2. Operator inventory

Compiled plan arms (`Compiler::compile_plan_inner`):

| category | operators |
|---|---|
| scans | `SeqScan`, `IndexScan`, `IndexOnlyScan`, `BitmapIndexScan`, `BitmapHeapScan` |
| joins | `NestedLoopJoin`, `HashJoin` |
| aggregation | `HashAggregate` (also as push `AggregateSink`) |
| ordering | `Sort`, `Limit`, `Limit ... WITH TIES` |
| window | `WindowAgg`, plus `Executor::window`/`execute_window` |
| DML | `Insert`, `Update`, `Delete` |
| sets/dedup | `SetOp`, `Unique`, `Append`, `SubqueryScan`, `SubPlan`/`InitPlan` |
| leaf/utility | `Result`, `Values`, `Filter`, `Project` |
| gather | `Plan::Gather` |

`Plan::Gather` only recompiles its child with
`parallel_workers = node.workers.max(config.parallel_workers)`; the exported
`GatherNode` is strictly sequential because `ExecNode` is not `Send`
(`rusty_exec/src/operators/misc.rs`).

Row locking is not a plan arm: it is reached through
`Executor::lock_rows_with` (`rusty_exec/src/exec.rs`).

**`MergeJoin` is not a merge join.** It is compiled into a `NestedLoopJoin`
with the merge clauses as `Expr::Op` equality predicates plus the join filter
(`Compiler::compile_plan_inner`, `Plan::MergeJoin` arm). There is no
merge-join algorithm in the executor.

Unhandled plan nodes fall through to `ExecError::Unsupported`.

### 2.1 Set operations, DML and index scans

- Set operations (`SetOp`) sort both inputs and merge them
  (`rusty_exec/src/operators/misc.rs:merge_setop`); there is no hash-based set
  operation. `Append` concatenates children, `SubqueryScan` runs its child
  through a fresh runtime, and `Unique` removes only adjacent duplicates.
- DML operators `Insert`, `Update` and `Delete` write through `TableSink`
  (`rusty_exec/src/operators/dml.rs`). A DML statement without `RETURNING`
  produces no batches; the command tag and row count are the caller's
  responsibility.
- Index scans (`IndexScan`, `IndexOnlyScan`, `BitmapIndexScan`,
  `BitmapHeapScan`) derive key ranges only for the single leading index
  column; every other condition is rechecked as a filter
  (`rusty_exec/src/operators/index.rs:key_range`).
- `LIMIT ... WITH TIES` is handled by `Executor::limit_with_ties`, which keeps
  emitting rows that tie with the last row of the limit (`operators/limit.rs:
  compile_with_ties`).

## 3. Parallelism

- **Parallel sequential scan**: with `parallel_workers > 1`,
  `ParallelCursor` moves the cursor into a producer thread and runs workers
  over a `WorkStealingQueue`, then reassembles morsels in source order
  (`rusty_exec/src/operators/scan.rs`). All batches are collected and sorted
  before the first output, so it is not streaming.
- **Parallel hash join**: both inputs are drained, keys are hash-partitioned
  across `workers * 4` partitions, workers emit `(probe, build)` index pairs,
  and the main thread sorts pairs, evaluates the join filter and assembles
  outer rows (`rusty_exec/src/operators/join.rs:ParallelHashJoinNode`).
- **Parallel grouped aggregation**: enabled when workers > 1, `group_by` is
  non-empty, and every aggregate is `CountStar`, `Count`, `Sum`, `Min` or
  `Max` without `DISTINCT` and with at most one argument
  (`rusty_exec/src/operators/aggregate.rs:AggregateDescriptor::supports`).

There is no parallelism in sort, window, nested loop, DML, limit, set
operations or unique. Under a memory budget, the aggregate forces its child
subtree to `parallel_workers = 0` so a materializing parallel scan cannot
consume the aggregate's budget (`operators/aggregate.rs:compile`).

## 4. Spill to disk

`SpillDir` creates a unique temp directory
`{prefix}-{pid}-{nanos}-{counter}` and removes it recursively on drop,
including during unwinding (`rusty_exec/src/spill.rs`).

Record format: `u32 LE payload length`, `u64 sequence`, then key and row
datums, each tagged and self-describing. Ranges and multiranges cannot be
spilled.

- **Sort**: before reserving a batch, if the buffer is non-empty and over the
  budget, it is sorted and written as a run. `MERGE_FAN_IN = 8` bounds each
  merge pass, and runs are merged multi-pass until at most 8 remain
  (`operators/sort.rs:SortNode::fill`, `spill`, `open_merge`).
  Merge is stable: every row carries a sequence and ties compare by it.
- **Hash aggregation** (grouped only): buffers rows until the budget is
  exceeded, then partitions by `HashKey` into `PARTITIONS = 16` run files with
  a salt; later rows go straight to partitions. Partitions are processed one
  at a time; a partition larger than the budget is re-partitioned with
  `salt + 1` up to `MAX_REPARTITION_DEPTH = 6`
  (`operators/aggregate.rs:process_partition`). A processed partition is
  aggregated with `work_mem: None` but a `MemoryAccount` capped at the budget,
  so an oversized group set can still return `OutOfMemory`.
- **Scalar aggregates never spill.**
- **Set operations**: both sides spill into `SPILL_PARTITIONS = 16` files
  each, repartition up to `MAX_SPILL_DEPTH = 6`, then sort and merge each
  partition pair (`operators/misc.rs:SetOpNode`).
- **Window**: when a partition's 64-bytes-per-row reservation fails, the
  partition is written to a temp run and the account reset; the rows stay in
  the in-memory sorted buffer (`operators/window.rs:spill_partition`).

Hash join, nested loop, window and parallel operators do not spill; they
surface `ExecError::OutOfMemory` from `MemoryAccount::reserve`.

## 5. Window functions

`WindowExpr` = function + `WindowSpec { partition_by, order_by, frame }`
(`rusty_exec/src/operators/window.rs`).

Functions: `row_number`, `rank`, `dense_rank`, `percent_rank`, `cume_dist`,
`ntile`, `lag`, `lead`, `first_value`, `last_value`, `nth_value`, and any
registry aggregate.

Rows are sorted by partition hash keys then order keys; partition NULLs sort
last. Per sorted position, metadata is precomputed: `partition_start/end`,
`peer_start/end`, `rank` and `dense_rank` (`build_meta`, `RowMeta`).

Ranking uses peer groups, not frames:

```
row_number  = position - partition_start + 1
percent_rank = (rank - 1) / (size - 1)
cume_dist    = (peer_end - partition_start) / size
```

Frames: `ROWS`, `RANGE`, `GROUPS` with `UNBOUNDED`, `CURRENT ROW` and offset
bounds; exclusions `NO OTHERS`, `CURRENT ROW`, `GROUP`, `TIES`
(`FrameMode`, `FrameBound`, `FrameExclusion`, `frame_bounds`). Defaults: no
ORDER BY means `RANGE UNBOUNDED PRECEDING..UNBOUNDED FOLLOWING`; with ORDER BY,
`RANGE UNBOUNDED PRECEDING..CURRENT ROW` (`effective_frame`).

Offset `RANGE` bounds require exactly one ORDER BY column and are implemented
through boundary arithmetic, although the crate docs still say offset RANGE
bounds are unsupported (`rusty_exec/src/lib.rs`).

Aggregate windows use inverse transitions (`InverseAccumulator`) for
`sum`/`count`/`avg` when exclusion is `NO OTHERS`, the aggregate is not
`DISTINCT` and the frame bounds are monotonic; otherwise each frame is
recomputed. `lag`/`lead` ignore the frame; `first_value`/`last_value`/
`nth_value` honour it.

## 6. Subplans

`Compiler::compile_subplan` walks an `InitPlan`/`SubPlan` chain, registers
each entry in a `SubqueryScope`, then compiles the parent with that scope
(`rusty_exec/src/exec.rs`). Entries are claimed by id and matching
`SubPlanKind` (`rusty_exec/src/subquery.rs:SubqueryScope::take`).

- Uncorrelated subplans (no params) execute once and cache their rows.
- Correlated subplans execute per outer row with outer values bound.
- Kinds: `Scalar`, `Exists`, `In`, `Any`, `All`; scalar enforces the one-row
  rule.
- Outer column references are resolved at compile time and become literals.
- A nested runtime snapshots the executor's providers, sinks, indexes,
  registry, config and params but drops metrics (`Runtime::execute`).

## 7. Row locking

`LockManager` (`rusty_exec/src/lock.rs`) is row-level only, keyed by `Tid`;
there are no table locks.

Modes: `Update`, `Share`, `NoKeyUpdate`, `KeyShare`. Wait policies: `Block`,
`NoWait`, `SkipLocked`; outcomes `Acquired` or `Skipped`.

```
conflict matrix:
  Update      conflicts with every mode
  NoKeyUpdate conflicts with Share, NoKeyUpdate
  Share       conflicts with Share
  KeyShare    conflicts with Update
```

`InMemoryLockManager` uses a `Mutex<LockState>` plus `Condvar`. `Block`
detects wait-for cycles and returns `ExecError::Deadlock`; `NoWait` returns
`LockNotAvailable`; `SkipLocked` returns `Skipped` (`has_cycle`).

`LockRowsNode` locks rows in input order, drops `Skipped` rows and propagates
errors. Tuple ids are synthetic ordinals from a counter, not heap TIDs
(`operators/lock.rs`). `Executor::lock_rows` defaults to
`FOR UPDATE NOWAIT` with xid 1.

## 8. Memory accounting

`MemoryAccount` (`rusty_exec/src/memory.rs`) wraps
`rusty_mem::MemoryContext` plus optional `NodeMetrics`:

- `reserve` maps `LimitExceeded`/`OutOfMemory` to `ExecError::OutOfMemory`;
- it records peak bytes in `memory_peak`.

Budgets come from `ExecConfig::work_mem`; `None` means unlimited and is the
default. Row width estimates: 16 bytes per scalar, `text/json/jsonb` and
`bytea` are `len + 24`, arrays recursive plus 24, numerics rendered-length
plus 16, plus 8 bytes per row (`datum_width`, `numeric_width`, `row_width`).

Each operator requests its own named account at compile time through
`Compiler::memory_account`: sort, hash join, parallel hash join, nested loop,
hash aggregate, parallel aggregate, set operation, window aggregate and
index/index-only/bitmap scans.

## 9. EXPLAIN ANALYZE

`NodeMetrics` (`rusty_exec/src/metrics.rs`) records node label, depth,
estimated rows/width, startup/total cost, actual rows, batches, wall time and
memory peak. `InstrumentedNode::next_batch` times each pull and accumulates
rows and batches. Planner estimates are copied at compile time from
`plan.rows()/width()/startup_cost()/total_cost()`.

`MetricsCollector` keeps entries in pre-order with a traversal stack and
exposes the current node for memory accounts (`begin`, `current`, `snapshot`).
`Executor::execute_analyzed` times compilation and execution separately and
returns an `AnalyzedPlan`.

Rendering: `(cost=..) (actual time=.. rows=.. loops=1) [batches=..
memory=.. bytes]`, then `Planning Time`, `Execution Time`, `Rows` and
`Memory: peak`. `loops` is always 1; `batches` and `memory` are non-PostgreSQL
additions (`AnalyzedPlan::render`).

## 10. Error taxonomy

`ExecError` (`rusty_exec/src/error.rs`) with SQLSTATE:

| variant | SQLSTATE |
|---|---|
| `Plan(String)` | `XX000` |
| `InvalidBatch(String)` | `XX000` |
| `Type(String)` | `22000` |
| `Function(FuncError)` | the function's own code (e.g. `22012`) |
| `OutOfMemory { requested, used, limit }` | `53200` |
| `Unsupported(String)` | `0A000` |
| `Cancelled` | `57014` |
| `LockNotAvailable(String)` | `55P03` |
| `Deadlock(String)` | `40P01` |
| `Io(io::Error)` | `58030` |

Conversions exist from `FuncError`, `io::Error` and `rusty_mem::MemoryError`.

## 11. Concurrency rules

- `ExecNode` is not `Send`; the executor is single-threaded per query.
  Parallel operators fork scoped threads for their work and join before
  returning.
- Cancellation is cooperative: `CancelNode` checks an `AtomicBool` at batch
  boundaries.
- Lock waits use a mutex plus condvar with explicit cycle detection.
- Spill files are per-operator temp directories removed on drop.
- Memory contexts are per operator; the `rusty_mem` budget is shared.

## 12. Security properties

- Safe Rust only.
- Bounds-checked batch and vector construction (`Batch::try_new_with_len`).
- Memory reservations precede materialization for the spilling operators, so a
  hostile query cannot allocate without limit when `work_mem` is set.
- Deadlock detection and `NoWait`/`SkipLocked` policies prevent unbounded
  waits.
- The executor does not itself enforce ACLs or RLS; those checks belong to the
  server/planner layers that drive it.

## 13. Complexity notes

| operator | time | memory |
|---|---|---|
| hash join | O(build + probe + out) | all build rows |
| nested loop | O(left x right) | right input |
| sort | O(n log n), O(n log n) per spill run | work_mem |
| merge of k runs | O(k) per output row (linear scan of readers) | k buffers |
| hash aggregate | O(n) expected | work_mem, 16-way partition |
| set op | O(n log n + m log m) | per-partition |
| window | O(n log n) sort + O(frame) per row when recomputing | work_mem |
| parallel scan/join/agg | fork-join + O(n log n) reassembly | materialized |
| expression eval | row-at-a-time, registry lookup per row | batch |

## 14. Known gaps

- **`MergeJoin` is compiled as a nested loop**, not a merge join
  (`rusty_exec/src/exec.rs:Compiler::compile_plan_inner`).
- **`CREATE TABLE` execution is rejected as `Unsupported`**
  (`rusty_exec/src/operators/misc.rs:compile_create_table`).
- **`WindowAgg` with zero functions is a pass-through**
  (`operators/misc.rs`).
- **`ROW(...)` constructors and `GROUPING` are unsupported**; window
  functions inside general expression compilation are rejected
  (`rusty_exec/src/expr.rs`).
- **`DEFAULT` in UPDATE becomes SQL NULL**; there is no column-default
  catalog interface (`operators/dml.rs`).
- **`Unique` only removes adjacent duplicates**, so it is correct only over
  sorted input; there is no hash-based DISTINCT (`operators/misc.rs`).
- **Semi/anti joins are accepted but not implemented**: hash join and nested
  loop handle only left/right/full preservation
  (`operators/join.rs:Preservation::new`).
- **Hash join cannot spill** and returns `OutOfMemory`
  (`operators/join.rs`).
- **Nested loop materializes the whole right input**; there is no
  parameterized rescan (`operators/join.rs:NestedLoopNode::load_right`).
- **Parallel scan, hash join and aggregate materialize their full input or
  output** before emitting (`operators/scan.rs`, `join.rs`, `aggregate.rs`).
- **`ParallelAggregateNode` falls back to a serial spill-capable aggregator
  after the input was already materialized** (`operators/aggregate.rs`).
- **Window partition spill only resets accounting**; rows stay resident, and
  each window function re-sorts its input independently
  (`operators/window.rs`).
- **`GatherNode` is sequential** because `ExecNode` is not `Send`
  (`operators/misc.rs`).
- **`InMemoryIndex` re-sorts all entries on every insert** and scans linearly
  (`rusty_exec/src/index.rs`).
- **`InMemoryTable::update`/`delete` find rows by linear equality search**
  (`rusty_exec/src/provider.rs`).
- **`compare_values` treats NULLs as equal** rather than unordered
  (`rusty_exec/src/expr.rs`).
- **Index key ranges are derived only for the leading index column**;
  everything else is rechecked (`operators/index.rs:key_range`).
