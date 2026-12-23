# Testing and benchmarks

This chapter documents the test harness `rusty_testkit`, the benchmark harness
`rusty_bench`, and the recorded results under `tmp/`. The testing philosophy is
set by `docs/adr/0008-testing-and-differential-oracle.md`.

`rusty_testkit` is dependency-free and `std`-only; it drives external commands
(typically `psql`) through `sh -c`, so the same harness can talk to this server
and to stock PostgreSQL (`rusty_testkit/src/lib.rs`). `rusty_bench` builds on
`rusty_client` for the wire protocol and `rusty_sql` for query validation.

## 1. The testing pyramid and what exists

ADR-0008 defines ten layers: unit, property, protocol conformance,
golden/differential, upstream regress, isolation, crash injection, fuzzing,
selective Kani verification and benchmarks.

Implemented in `rusty_testkit`:

```
unit             #[cfg(test)] modules in every file (cargo test)
property-style   determinism + parser acceptance of generated SQL
fuzz             grammar-aware differential fuzzing
differential     command A vs command B over a SQL corpus
regress          pg_regress-compatible schedule against a live server
isolation        .spec-driven concurrent sessions
capture          rewrite expected files from actual output
```

Not implemented here: crash injection, protocol-conformance golden frames,
Kani proofs, and a property-testing framework. The storage crate has its own
crash tests and failpoints (`rusty_storage/src/crash_tests.rs`,
`rusty_storage/src/failpoint.rs`), but `rusty_testkit` does not drive them.

## 2. Runner mechanics

- The per-file runner discovers every `*.sql` under the corpus recursively,
  sorts results, and maps them 1:1 onto `TestStatus::{Pass, Fail, Timeout}`
  (`rusty_testkit/src/runner.rs:discover_sql`).
- Parallelism is a fixed worker pool over an `AtomicUsize` index with an `mpsc`
  channel that restores input order (`rusty_testkit/src/runner.rs:parallel_map`).
- Each test runs the command template with the SQL file on stdin, a bounded
  timeout and a bounded output cap. stderr is merged at shell level with
  `exec 2>&1;` so interleaving is preserved
  (`rusty_testkit/src/command.rs:run_with_env`).
- `DEFAULT_OUTPUT_LIMIT` is 64 MiB. A waiter thread polls every 5 ms and, on
  deadline, kills the child's whole process group (the child is spawned with
  `process_group(0)`), so helpers it started do not outlive the test
  (`rusty_testkit/src/command.rs:kill_tree`). Container transports such as
  `docker exec` still need an in-container `timeout`, because the process
  inside the container is not part of the local group.

## 3. Fuzzing

The target is a grammar-aware SQL generator over a fixture schema, not a
byte-level fuzz target. `SqlFuzzer` emits whole statements: 55% `SELECT`, 10%
`INSERT`, 10% `UPDATE`, 8% `DELETE`, 9% nested `SELECT`, and the remainder DDL
(`rusty_testkit/src/fuzz.rs:SqlFuzzer::generate_statement`).

- Grammar coverage: projections, predicates, joins, grouping, ordering, limits,
  set operations, subqueries, CTEs, window functions, DML and DDL. Depth is
  capped at 2 for CTEs, set operations, subqueries and `EXISTS`.
- Fixture schema `SCHEMA_SQL` is re-runnable and contains NULLs, duplicate keys
  and an empty table (`fuzz_int`, `fuzz_text`, `fuzz_empty`, `fuzz_dup`).
- Determinism: SplitMix64 seeded once, with no clock, environment or filesystem
  access. Iteration `i` uses `seed + i`, so a saved failure is reproducible
  (`rusty_testkit/src/fuzz.rs:Rng`,
  `rusty_testkit/src/fuzz_driver.rs:run_fuzz`).
- Corpus: none, and no coverage map. Failures are saved as
  `<seed>.sql`, `<seed>.expected`, `<seed>.actual` under `tmp/fuzz-failures`
  by default (`FuzzConfig::new`). `replay` reads the triple back and renders
  the SQL, both outputs and a unified diff.
- Oracle: run the script against `reference` and `candidate`, normalize both,
  and flag a divergence when outputs differ **or** exactly one side timed out
  (`rusty_testkit/src/fuzz_driver.rs:divergence`).
- Crash classification: none. Exit codes and signals are not inspected, so a
  crash is visible only if it changes output or timeout status. There is no
  deduplication and no “clean error, never panic” assertion.
- Minimizer: a greedy predicate-guided reducer, not generic delta debugging.
  It accepts one reduction at a time and restarts:
  - delete a statement;
  - drop a top-level clause (`WHERE`, `GROUP BY`, `HAVING`, `ORDER BY`,
    `LIMIT`, `OFFSET`, `WINDOW`, `FETCH`, `FOR UPDATE/SHARE`) or `DISTINCT`;
  - keep one side of `AND`/`OR`;
  - replace a subquery (`EXISTS`→`TRUE`, `IN (...)`, scalar→`NULL`);
  - replace a fixture column with a type-appropriate literal.

  It stops when no single reduction keeps the predicate true, so the result is
  1-minimal with respect to those reductions only
  (`rusty_testkit/src/minimize.rs`). The predicate re-runs both servers for
  every candidate, with no memoization.
- Statement splitting for minimization is lexer-aware: strings, quoted
  identifiers, dollar quotes, line comments and nested block comments are
  respected (`rusty_testkit/src/minimize.rs:split_statements`).

## 4. Differential testing

The oracle is whatever `--diff-command`/`--diff-command2` point at: typically
stock PostgreSQL `psql` versus this project's `psql`, i.e. the reference
implementation, not another Rust engine
(`rusty_testkit/src/runner.rs:DifferentialConfig`).

For each corpus file both commands run with the same stdin, both outputs are
normalized, and a mismatch becomes a unified diff labelled `server1`/`server2`.
Actual outputs are written as `<test>.out` and `<test>.2.out` when `actual` is
set (`differential_one`).

Normalization (`rusty_testkit/src/normalize.rs:normalize`):

- CRLF to LF;
- drop lines starting `LOCATION: `;
- `pg_temp_<digits>` → `pg_temp_N`;
- configured path prefixes replaced longest-first (`<CORPUS>`, `<EXPECTED>`,
  `<ACTUAL>`, `<INPUTDIR>`, `<FUZZ_TMP>`, ...);
- `Time:`, `Planning Time:`, `Execution Time:`, `duration: N ms`,
  `actual time=a..b` → `<TIME>`;
- `PostgreSQL <version> ...` and `psql (<version> ...)` banners → `<VERSION>`.

Trailing whitespace is deliberately preserved. **Not** normalized: command
tags, row ordering, NOTICE sequences, EXPLAIN tree shapes and locale output.
The ADR says EXPLAIN shapes are never compared, but nothing in
`normalize.rs` enforces that, so EXPLAIN tests do diff on plan text.

Mismatches are reported as text diffs; there is no SQLSTATE/severity/detail/
hint structural comparison (`rusty_testkit/src/diff.rs:unified_diff`).

## 5. Regression runner (pg_regress-compatible)

Schedule parsing (`rusty_testkit/src/schedule.rs`): blank lines and `#`
comments are ignored; every line must be `test: a b c`; groups preserve order
and may run concurrently; `--ignore` removes names from every group and drops
empty groups.

`run_order` hoists `test_setup` into its own first group exactly once.

Execution is stateful: one database for the whole schedule, each test a
separate command invocation against it (`rusty_testkit/src/pg_regress.rs:
run_schedule`). Groups run in order; within a group `max_connections` tests run
in parallel, except capture mode, which forces one at a time.

psql arguments mirror `pg_regress`:

```
-X -a -q -d <db> -v HIDE_TABLEAM=on -v HIDE_TOAST_COMPRESSION=on
```

with SQL on stdin and no `-f`, so messages carry no file prefix
(`psql_args`, `HIDE_TABLEAM`).

Environment: `PGAPPNAME=pg_regress`, `PGTZ=America/Los_Angeles` (or the
caller's inherited `PGTZ`), `PGDATESTYLE=Postgres,MDY`, `LC_MESSAGES=C`,
`PGOPTIONS` appended with `-c intervalstyle=postgres_verbose`,
`PG_ABS_SRCDIR=<canonical inputdir>` and `PG_ABS_BUILDDIR=<canonical build dir>`
(`psql_environment`). The build directory is the parent of the results
directory, so `<abs_builddir>/results` is the directory tests such as `copy`
write into; it is created before the run. Inherited `PG*` variables that change
test behaviour (`PGDATABASE`, `PGCLIENTENCODING`, `PGTZ`, ...) are removed,
while connection settings (`PGHOST`, `PGPORT`, `PGUSER`, ...) are preserved.

Database lifecycle: unless `--use-existing`, the database named by `--dbname`
(default `regression`) is dropped if present and recreated from `template0`
with the C locale, then `lc_messages`/`lc_monetary`/`lc_numeric`/`lc_time` are
set to `C` and `bytea_output=hex` and `timezone_abbreviations=Default` are set,
exactly like `pg_regress` (`Database::prepare`). Using the configured name
rather than a unique one matters because several upstream expected files
contain the database name.

Expected-file resolution (`rusty_testkit/src/expected.rs`):

- `resultmap` entries `test:type:pattern=substitute`, last match wins;
- a pg_regress-style limited regex with implicit `^` and only `.`/`.*`
  special;
- numbered alternatives `<test>_0.out` ... `<test>_9.out`;
- candidates are filtered to existing files.

On mismatch, the runner keeps the diff with the fewest lines across candidate
expected files (`run_one`).

Diffing is the in-house unified diff: LCS over lines, 3 context lines, and a
coarse fallback above `MAX_LCS_CELLS = 16_000_000` table cells
(`rusty_testkit/src/diff.rs`).

`--load-extension` is parsed but rejected with `Unsupported`.

## 6. Isolation runner

Spec format (`rusty_testkit/src/isolation.rs:parse_spec`):

```
setup { ... }
teardown { ... }
session NAME [setup { ... }] [teardown { ... }]
  step NAME { SQL }
step NAME { SQL }                  # global step, control connection
permutation step (blockers) ...
```

Blockers parse as `(*)` → `Once`, `(other_step)` → `Step`,
`(other_step notices N)` → `Notices { step, count }`; comma-separated lists are
accepted.

Execution (`rusty_testkit/src/isolation_runner.rs`):

- Each named session is a long-lived `sh -c` process with piped stdin/stdout;
  a per-session reader thread forwards lines over a `sync_channel(1024)`.
- Step completion is delimited by a unique sentinel
  `__RUSTY_DONE_<counter>__` echoed after the SQL.
- A step not finished within `blocked_timeout` (default 1 s) is logged as
  `<waiting ...>` and polled whenever another step runs; completion logs
  `<... completed>`.
- One deadline per permutation (default 30 s, or `--timeout`); stuck sessions
  are killed and an `error:` line is recorded.
- A step is classified `Ok` or `Error` by scanning output lines for `ERROR:`,
  `FATAL:` or `PANIC:`. Whether an error is acceptable is decided only by
  comparing the projected text with the expected file.
- Annotation projection removes `statement ok`, `statement error` and
  `error in steps ...` so upstream `pg_isolation_regress` goldens remain
  comparable (`project_annotations`).
- Sessions are fresh per permutation; setup/teardown run as one-shot command
  invocations.

There is no deadlock detector of its own: a deadlock surfaces as a server
`ERROR` or as the permutation deadline; there is no wait-for graph and no
distinction between deadlock and plain hang.

**Blockers are parsed but never enforced**: `PermutationStep::blockers` is not
read by `execute_permutation`, and `notices` waiting is unimplemented.

## 7. CLI: `rusty_regress`

Modes are selected by flags: regression, capture, differential, schedule,
isolation (`rusty_testkit/src/cli.rs:Mode`).

Common flags: `--corpus DIR`, `--expected DIR`, `--actual DIR`,
`--command CMD`, `--jobs N`, `--timeout SECS`, `--output-limit BYTES`,
`--capture`, `--diff-command CMD`, `--diff-command2 CMD`.

Schedule flags: `--schedule FILE`, `--inputdir DIR`, `--max-connections N`,
`--use-existing`, `--dbname NAME`, `--load-extension NAME`, `--ignore TEST`
(repeatable), `--platform TRIPLET`.

Isolation flags: `--isolation`, `--schedule FILE`, `--blocked-timeout SECS`,
with `--timeout` becoming the permutation deadline.

Subcommands:

```
fuzz   --seed N --iterations N --reference-cmd CMD --candidate-cmd CMD
       [--schema FILE] [--keep-going]
replay FILE
```

Defaults: jobs 1, no timeout, output limit 67,108,864 bytes,
`max-connections` = jobs, dbname `regression`, blocked timeout 1 s, deadline
30 s, fuzz seed 1, iterations 1, statements 6.

Validation is strict and combination-aware: `--corpus` with `--schedule`,
`--command` with `--diff-command`, `--capture` with `--diff-command`,
`--blocked-timeout` without `--isolation`, schedule-only flags without
`--schedule`, and zero jobs or timeouts are all rejected.

## 8. `rusty_bench`

Commands (`rusty_bench/src/cli.rs`): `run`, `clickbench`, `tpch`, `size`,
`generate`, `compare`, `selfbench`, `queries`; global `--json`/`--csv`.

### 8.1 Workloads and runner

- Built-ins (`rusty_bench/src/workload.rs`): a TPC-B-like workload modelled on
  `pgbench` (scale unit = 100,000 accounts / 10 tellers / 1 branch), a small
  OLTP mix of point select/update/insert/delete, and a read-only scan mix of
  aggregates, ordered limit and range filter (`tpcb|pgbench`, `oltp`, `scan`).
- Determinism from a xorshift64* `Rng`; TPC-B keys respect the schema's foreign
  keys.
- Runner (`rusty_bench/src/runner.rs`): one connection per client thread, each
  transaction timed around `Client::simple_query`, per-client histograms
  merged at the end. `--duration` or `--transactions` (exactly one),
  `--clients`, `--scale`, `--seed`, `--initialize`. Transaction quotas are
  split evenly with the remainder to the first clients.
- There is **no warmup phase, no repetition count**, and no discard of the
  first samples.

### 8.2 Histogram

Exact 1 µs buckets up to 1 ms, then geometric ×1.05 growth to 10 s; above that
an overflow bucket reported as the max (`rusty_bench/src/histogram.rs`).
Percentiles are nearest-rank and return the bucket's upper bound, so they are
upper estimates.

### 8.3 Analytical query sets

- 22 TPC-H templates with 8 placeholders (`date`, `delta`, `brand`, `region`,
  `nation`, `type`, `segment`, `fraction`).
- 43 ClickBench queries over `hits` (`rusty_bench/src/queries.rs`).
- Template validation is structural plus parser-level: placeholder names, full
  substitution, and `rusty_sql::parse_sql`.

Loading (`rusty_bench/src/analytical.rs`): ClickBench TSV header becomes
all-`text` columns and rows are `COPY ... FROM STDIN`; TPC-H `.tbl` files load
with `COPY ... DELIMITER '|'` after stripping trailing delimiters.

Query runner (`rusty_bench/src/query_runner.rs`): per-query timeout with a
PostgreSQL `CancelRequest` (not supported over Unix sockets), one measurement
per query, an FNV-1a hash of text rows with field/NULL/row separators for
cross-server result comparison, geometric-mean speedup and a mismatch count.

### 8.4 Generators

TPC-H, SSB and a ClickBench-like `hits` TSV, all deterministic from a seed.
TPC-H SF1 cardinalities are hard-coded (lineitem 6,001,215) and SSB SF1 too
(lineorder 6,000,000); `hits` supports uniform or Zipf skew
(`rusty_bench/src/generate.rs`). The module explicitly states these are not
official TPC-H/SSB compliant runs.

### 8.5 Storage, comparison, selfbench

- Storage (`rusty_bench/src/storage.rs`): `pg_database_size`,
  `pg_total_relation_size`, `pg_relation_size` and per-index sizes; an optional
  second DSN yields `second/first` ratios; TOAST/WAL/compression stats are
  best-effort from optional views.
- Comparison (`rusty_bench/src/compare.rs`): flattens numbers from two JSON
  reports, keeps leaf keys in `METRIC_KEYS`, computes absolute and relative
  deltas, and flags a regression when the movement exceeds the threshold in the
  bad direction (`tps` and `*.tps` are higher-is-better).
- Selfbench (`rusty_bench/src/selfbench.rs`): locates or builds
  `postgres`/`initdb`, starts a temp cluster on an ephemeral port with
  `default_table_access_method=<am>`, seeds via `COPY`, runs `tpcb`, `oltp`,
  `scan` at each client count (and a `tpcb_lookup` script when indexes exist),
  measures storage, repeats for each access method, writes JSON and Markdown,
  and optionally compares against a baseline at a fixed 0.10 threshold.

  Setup strips DROP statements, `generate_series` bulk inserts, `CREATE INDEX`,
  primary keys, FK clauses and defaults so a limited server accepts the schema
  (`setup_statements`, `portable_statement`). Defaults: clients `[1,4,8]`,
  access methods `["heap","rustycolumnar"]`, 2 s per case, scale 1, seed 1,
  60 s query timeout.

- Reports: aligned text tables, ordered JSON and CSV; CSV is accepted only for
  `clickbench`, `tpch` and `queries` (`rusty_bench/src/report.rs`).

## 9. Measured results

### 9.1 Self-benchmark

From `tmp/bench-report.md` and `tmp/bench-report.json`:

- server `/tmp/rbverify_target/release/postgres` + `initdb`, release build;
- CPU AMD Ryzen 7 PRO 8840HS w/ Radeon 780M, 16,768,462,848 bytes of memory,
  linux x86_64;
- clients 1/4/8, access methods `heap` and `rustycolumnar`;
- **5 transactions per case**, so TPS comes from a tiny sample;
- scale factor is not recorded in the report.

| access method | workload | clients | tps | p50 µs | p95 µs | p99 µs | rows/s |
|---|---|---|---|---|---|---|---|
| heap | tpcb | 1 | 1.26 | 792104 | 1290248 | 1290248 | - |
| heap | tpcb | 4 | 1.96 | 2206756 | 2432947 | 2432947 | - |
| heap | tpcb | 8 | 2.16 | 2317093 | 2317093 | 2317093 | - |
| heap | oltp | 1 | 51.90 | 15231 | 24803 | 24803 | - |
| heap | oltp | 4 | 32.32 | 56836 | 107165 | 107165 | - |
| heap | oltp | 8 | 44.94 | 65793 | 83968 | 83968 | - |
| heap | scan | 1 | 1.90 | 684250 | 754385 | 754385 | 43.32 |
| heap | scan | 4 | 3.87 | 562936 | 962805 | 962805 | 80.48 |
| heap | scan | 8 | 3.91 | 684250 | 1228808 | 1228808 | 3.91 |
| rustycolumnar | tpcb | 1 | 2.35 | 381020 | 591082 | 591082 | - |
| rustycolumnar | tpcb | 4 | 2.72 | 1422498 | 1422498 | 1422498 | - |
| rustycolumnar | tpcb | 8 | 2.05 | 2432947 | 2432947 | 2432947 | - |
| rustycolumnar | oltp | 1 | 50.70 | 21427 | 28712 | 28712 | - |
| rustycolumnar | oltp | 4 | 40.70 | 62660 | 88166 | 88166 | - |
| rustycolumnar | oltp | 8 | 42.85 | 69082 | 102062 | 102062 | - |
| rustycolumnar | scan | 1 | 5.45 | 192446 | 257892 | 257892 | 124.15 |
| rustycolumnar | scan | 4 | 4.28 | 486286 | 684250 | 684250 | 89.07 |
| rustycolumnar | scan | 8 | 2.50 | 1170294 | 2001594 | 2001594 | 2.50 |

Storage in that run: heap `table_bytes` 17,706,420; rustycolumnar 1,027,724;
both with `source: "data directory total"` because `pg_database_size()` and
`pg_total_relation_size()` did not exist (SQLSTATE 42883). All ten
`CREATE INDEX` statements failed with
`0A000: CREATE INDEX is not supported yet`, so `tpcb_lookup` did not run.

These numbers measure a server under active development with a five-
transaction sample; they are indicative only, not a performance claim.

### 9.2 Upstream regression schedule

Latest runs through `rusty_regress` from the testkit branch (artifacts under
`tmp/`, which is gitignored):

- Stock PostgreSQL 18.7 in `rusty-reference-pg`:
  - with the `REL_18_7` regression tree, i.e. expected files pinned to the
    server version: **235/235 pass, 0 fail, 0 timeout**;
  - with the `tmp/postgres-src` snapshot (post-18.7 SQL and expected files),
    five server-crashing tests ignored: **191/230 pass, 39 fail, 0 timeout**.
    The 39 failures are version skew: every one of them passes when the tree
    matches the 18.7 server.
- This server on the same `parallel_schedule`: **235 tests, 0 PASS, 233 FAIL,
  2 TIMEOUT, 0.0%**. The two timeouts are `vacuum` and `alter_table`.
- Top first-diff clusters for this server: `syntax error` 47,
  `CREATE function is not supported yet` 20, `unrecognized configuration
  parameter` 11, `statement is not supported yet` 10, `column ... does not
  exist` 9, `getdatabaseencoding() does not exist` 7, `type serial is not
  supported yet` 7, `relation ... does not exist` 7, `CREATE schema` 6,
  `CREATE role` 6, `COPY to a file or program` 5, `PRIMARY KEY` constraint 5,
  `CREATE type` 4, `DEFAULT` constraint 4, `integer out of range` 4.

## 10. Known gaps

- **No crash-injection harness** in `rusty_testkit`; ADR layer 7 is absent
  from the module list (`rusty_testkit/src/lib.rs`).
- **No protocol-conformance golden frames and no Kani proofs**, despite ADR
  layers 3 and 9.
- **Fuzzing is generator-only**: no corpus, no coverage feedback, no crash
  classification, and `divergence` compares normalized output plus timeout
  status but not exit codes or signals
  (`rusty_testkit/src/fuzz_driver.rs:divergence`).
- **Minimization is greedy 1-minimal** over a fixed reduction set, not
  ddmin/delta debugging, and every probe re-runs both servers
  (`rusty_testkit/src/minimize.rs`).
- **Isolation blockers are not enforced** and there is no deadlock graph
  (`rusty_testkit/src/isolation_runner.rs:execute_permutation`).
- **Container transports need an inner timeout**: process-group cleanup covers
  the local tree, but a process inside `docker exec` is outside that group, so
  the command template must add an in-container `timeout`
  (`rusty_testkit/src/command.rs`).
- **Database creation depends on server support**: the `template0`/C-locale
  setup is faithful to `pg_regress`, but an incomplete server may reject it;
  `--use-existing` remains available for such runs
  (`rusty_testkit/src/pg_regress.rs`).
- **`--load-extension` is unimplemented** (`rusty_testkit/src/pg_regress.rs`).
- **No EXPLAIN-shape filtering** despite the ADR policy
  (`rusty_testkit/src/normalize.rs`).
- **No property-testing framework**; generators are the fuzzer and ordinary
  unit tests (`rusty_testkit/src/fuzz.rs`).
- **Benchmarks have no warmup and no repetitions**; each matrix cell is one
  run (`rusty_bench/src/runner.rs`, `rusty_bench/src/analytical.rs`).
- **TPC-H/SSB generation is synthetic and non-compliant**, with no answer-key
  validation; query validation is parse-only
  (`rusty_bench/src/generate.rs`, `rusty_bench/src/queries.rs`).
- **No TPC-C or YCSB workloads**, despite the ADR; only TPC-B-like, OLTP and
  scan built-ins (`rusty_bench/src/workload.rs`).
- **ClickBench schema inference types every column as `text`**
  (`rusty_bench/src/analytical.rs`).
- **The selfbench baseline threshold is fixed at 0.10** with no CLI override
  (`rusty_bench/src/selfbench.rs`).
- **In the recorded run, index creation and server size functions were
  unavailable**, so storage numbers are a data-directory fallback and TPC-B ran
  without indexes (`tmp/bench-report.md`).

## 11. Complexity notes

- Corpus execution: O(n) work distribution with O(n) result storage; jobs are
  clamped to `1..=n` (`rusty_testkit/src/runner.rs:parallel_map`).
- Diff: LCS is O(n·m) time and memory, cut off at 16,000,000 cells, after which
  the coarse prefix/suffix diff is O(n+m) (`rusty_testkit/src/diff.rs`).
- Expected-file resolution: resultmap lookup is O(E) per test; candidate
  probing is bounded (2 base names × 10 alternatives); `platform_matches` is a
  backtracking matcher with worst-case exponential behaviour in the number of
  `.*`, as in pg_regress (`rusty_testkit/src/expected.rs`).
- Minimization: each accepted reduction restarts the search and each candidate
  costs two server executions, so the worst case is quadratic in script size.
- Isolation: per permutation O(sessions) processes plus O(steps) sends;
  waiting sessions poll every 5 ms with a 1 s blocked timeout and 30 s
  deadline.
- Histogram: `record` is O(log B) via `partition_point`; percentile is O(B);
  memory is O(B) regardless of sample count (`rusty_bench/src/histogram.rs`).
- Selfbench matrix: O(access methods × workloads × clients) cases, each
  O(duration) or O(transactions), plus O(tables) storage queries
  (`rusty_bench/src/selfbench.rs:run_matrix`).
- Data generation is O(total rows) streaming writes
  (`rusty_bench/src/generate.rs`).
