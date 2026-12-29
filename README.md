# Rusty PostgreSQL

A PostgreSQL-compatible database server written from scratch in Rust (`std` only, no third-party runtime crates).

> Reference target: PostgreSQL 18.x. License: MIT OR Apache-2.0. Status: experimental, not production-ready.

## Quick comparison (rusty-postgres vs PostgreSQL 18)

| Area | PostgreSQL 18 | rusty-postgres (this repo) | Status |
|---|---|---|---|
| SQL surface (`pg_proc` names) | 2782 distinct names | 2782 matched + 137 extras (74 operator names) | **100.0% name parity** |
| Operator names | 74 | 74 matched | **100.0%** |
| Modeled SQL statement types | 95 (AST model used by this repo) | 95 handled (includes internal parse-error placeholder) | **100.0%** |
| Wire protocol | libpq v3 | Simple + extended protocol; `psql` works for covered flows | Partial/working for covered cases |
| Behavioral compatibility (curated harness) | Reference behavior | 23/23 pass, 0 fail, 0 skip (`scripts/behavioral_parity.py`) | Small curated smoke set |
| Performance (debug build, local microbench) | Reference baseline | Much slower than PostgreSQL in current debug build (see numbers below) | **Not performance-parity** |
| Server e2e tests | PG regression suite (not count-comparable) | 782 Rust e2e tests + 72 utility tests | Project test coverage indicator |

**Important:** name-surface parity is not semantic parity. Many internal/support/opclass/handler functions are registered with correct signatures and safe behavior; user-visible behavior is only proven where covered by tests.

## Behavioral parity (measured)

Command:

```sh
CARGO_TARGET_DIR="$HOME/rusty_postgres/verify-target" CARGO_INCREMENTAL=0 \
  flock /tmp/opencode/build.lock cargo build -p rusty_server -p rusty_initdb --bins
python3 scripts/behavioral_parity.py \
  --postgres "$HOME/rusty_postgres/verify-target/debug/postgres" \
  --initdb "$HOME/rusty_postgres/verify-target/debug/initdb" \
  --json-out /tmp/opencode/behavioral_parity.json
```

Measured on 2026-12-29 (debug build, fresh `initdb` data dir, `scripts/behavioral_cases.json`):

| Category | Pass | Fail | Skip |
|---|---:|---:|---:|
| types | 5 | 0 | 0 |
| aggregates | 2 | 0 | 0 |
| joins | 2 | 0 | 0 |
| window | 2 | 0 | 0 |
| DDL | 2 | 0 | 0 |
| DML | 2 | 0 | 0 |
| txns | 3 | 0 | 0 |
| errors/SQLSTATE | 3 | 0 | 0 |
| meta/psql | 2 | 0 | 0 |
| **Total** | **23** | **0** | **0** |

Scope: curated smoke cases (rows/columns/tags/SQLSTATEs). Not the full PostgreSQL regression suite and not proof of full semantic equivalence.

## PG regress compatibility (subset)

`scripts/pg_regress_parity.py` runs a small tracked PostgreSQL-style regress subset against a freshly initialized rusty-postgres server and reports pass/fail/skip per test.

Command:

```sh
CARGO_TARGET_DIR="$HOME/rusty_postgres/verify-target" CARGO_INCREMENTAL=0 \
  flock /tmp/opencode/build.lock cargo build -p rusty_server -p rusty_initdb --bins
python3 scripts/pg_regress_parity.py
```

Measured on 2026-12-29 (debug build, fresh `initdb`, `scripts/pg_regress_subset/`):

| Test | Statements | Result |
|---|---:|---|
| aggregates | 9 | pass |
| boolean | 9 | pass |
| errors (SQLSTATE) | 3 | pass |
| int4 | 9 | pass |
| joins | 8 | pass |
| nulls | 7 | pass |
| strings | 7 | pass |
| txns | 11 | pass |
| **Total** | **63** | **8/8 pass** |

Scope: curated subset only (not the full PG regress suite, not a live differential run).

## Performance comparison

Performance parity is a goal, not current reality. Numbers below are from a local debug build (not release/profiled).

**Measurement setup (2026-12-29):** Linux 6.18 (WSL2) x86_64, AMD Ryzen 7 PRO 8840HS (16 logical CPUs), rustc 1.100.1, debug binaries (`CARGO_TARGET_DIR=$HOME/rusty_postgres/verify-target`, `CARGO_INCREMENTAL=0`), single client, fresh `initdb` data dir per run, heap tables.

### Measured local baseline (rusty-postgres only)

```sh
CARGO_TARGET_DIR="$HOME/rusty_postgres/verify-target" CARGO_INCREMENTAL=0 \
  flock /tmp/opencode/build.lock cargo build -p rusty_server -p rusty_initdb --bins
RUSTY_POSTGRES_BIN="$HOME/rusty_postgres/verify-target/debug/postgres" \
RUSTY_INITDB_BIN="$HOME/rusty_postgres/verify-target/debug/initdb" \
  python3 scripts/perf_bench.py --rows 1000 --point-selects 200
```

Measured run (1000 rows / 200 point selects):

| Workload | rusty-postgres (debug) |
|---|---:|
| `initdb` | 316 ms |
| Server startup to ready (`SELECT 1`) | 368 ms |
| Insert batch (1,000 rows, single multi-row `INSERT`) | 683 ms (1,465 rows/s) |
| Point selects by PK (200 queries) | 263 ms avg (3.8 q/s) |
| Seq scan aggregate (1,000 rows, 5 iters) | 120 ms avg (8.3 q/s) |
| Join aggregate (1,000 rows, 5 iters) | 120 ms avg (8.3 q/s) |

### Side-by-side with PostgreSQL (Docker baseline)

Baseline uses a local Docker image (no pull). The reference run below used `postgres:16-alpine`.

```sh
# Start stock PostgreSQL reference (local image only)
docker run -d --rm --name rusty-perf-pg \
  -e POSTGRES_HOST_AUTH_METHOD=trust -e POSTGRES_USER=postgres -e POSTGRES_DB=postgres \
  -p 55432:5432 postgres:16-alpine

# Compare rusty-postgres vs PostgreSQL on the same workload
RUSTY_POSTGRES_BIN="$HOME/rusty_postgres/verify-target/debug/postgres" \
RUSTY_INITDB_BIN="$HOME/rusty_postgres/verify-target/debug/initdb" \
  python3 scripts/perf_compare.py --mode both --rows 200 --point-selects 50 \
  --no-docker-start --pg-host 127.0.0.1 --pg-port 55432 --pg-user postgres --pg-db postgres

docker rm -f rusty-perf-pg
```

Measured run (2026-12-29, same harness, `postgres:16-alpine`, 200 rows / 50 point selects, debug rusty build):

| Workload | PostgreSQL (docker, 16-alpine) | rusty-postgres (debug) | Ratio (rusty/pg) |
|---|---:|---:|---:|
| Startup to ready | 9 ms* | 424 ms | 45.6x slower |
| Insert batch (200 rows) | 5.52 ms (36,246 rows/s) | 174.29 ms (1,148 rows/s) | 31.6x slower |
| Point selects by PK (50) | 0.46 ms avg (2,185 q/s) | 212.93 ms avg (4.7 q/s) | 465.4x slower |
| Seq scan aggregate (200 rows) | 0.48 ms avg (2,105 q/s) | 140.37 ms avg (7.1 q/s) | 295.5x slower |
| Join aggregate (200 rows) | 0.63 ms avg (1,596 q/s) | 160.47 ms avg (6.2 q/s) | 256.1x slower |
| Update (PK range, 20 rows) | 3.24 ms avg (309 q/s) | 167.81 ms avg (6.0 q/s) | 51.8x slower |
| Delete (200 rows) | 2.51 ms (79,733 rows/s) | 185.66 ms (1,077 rows/s) | 74.0x slower |

\*Postgres baseline "startup to ready" is readiness wait against an already-running container, not container cold-start.

Notes: local microbench, not a PostgreSQL 18 certification benchmark. Use a matching PostgreSQL major/version and release/profiled rusty builds for stronger comparisons.

## What is implemented

- Storage: heap + columnar tables, MVCC, WAL/replay, buffer pool, vacuum/autovacuum, indexes (B-tree/hash/GIN/BRIN).
- SQL: parser/planner/vectorized executor, DDL/DML, transactions/savepoints/2PC, CTEs/window/grouping/merge, views/triggers/RLS/privileges.
- Compatibility: PostgreSQL wire protocol, `psql`-oriented flows, broad `pg_catalog`/information_schema coverage, SQL functions/PLpgSQL.
- Tooling: `initdb`, `psql` client, `pg_dump`-oriented support, pgAdmin backend/UI skeleton.

## What is not done

- Full semantic parity with PostgreSQL 18 (all overloads, edge cases, planner/catalog/protocol behavior).
- Performance parity (current debug numbers are far behind PostgreSQL on measured CRUD/query paths).
- Full PostgreSQL regression suite pass rate as a comparable metric.

## Build and test

```sh
# Build
CARGO_TARGET_DIR="$HOME/rusty_postgres/verify-target" CARGO_INCREMENTAL=0 \
  flock /tmp/opencode/build.lock cargo build -p rusty_server -p rusty_initdb --bins

# Tests
CARGO_TARGET_DIR="$HOME/rusty_postgres/verify-target" CARGO_INCREMENTAL=0 \
  flock /tmp/opencode/build.lock cargo test --workspace
```

## Repository layout

| Path | Contents |
|---|---|
| `postgresql/` | Server crates (storage, WAL, MVCC, SQL, planner, executor, protocol, tools) |
| `pgadmin/` | Admin UI (Rust backend + Angular frontend) |
| `scripts/` | Parity/benchmark/behavioral harness scripts |
| `no_rust/` | Gitignored local Docker PostgreSQL reference state (no Rust source) |
| `tmp/` | Gitignored scratch space |

## Contributing

- Prereqs: Linux/WSL2, Rust toolchain from `rust-toolchain.toml`, Docker Desktop for PG baseline.
- `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings` must pass.
- No third-party runtime crates (`std` only). No `unsafe` outside `rusty_sys`.
- PostgreSQL behavior is the spec; add tests for behavior changes.
- Commit messages should describe the functional change.

## Security

Report vulnerabilities privately via GitHub Security Advisories (not public issues). Only `main` is supported pre-release. The project uses memory-safe Rust, no third-party runtime crates, SCRAM-SHA-256 by default, constant-time secret handling, and input-length validation.
