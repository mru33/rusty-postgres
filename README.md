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

Scope: curated smoke cases. Not the full PostgreSQL regression suite and not proof of full semantic equivalence.

## PG regress compatibility (subset)

`scripts/pg_regress_parity.py` runs a small tracked PostgreSQL-style regress subset against a freshly initialized rusty-postgres server.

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

### Side-by-side with PostgreSQL (Docker baseline)

`no_rust/` is gitignored and holds local Docker baseline state only.

```sh
# Start stock PostgreSQL reference (gitignored local state under no_rust/)
POSTGRES_IMAGE=postgres:latest docker compose -f no_rust/docker-compose.yml up -d

# Compare rusty-postgres vs PostgreSQL on the same workload
RUSTY_POSTGRES_BIN="$HOME/rusty_postgres/verify-target/debug/postgres" \
RUSTY_INITDB_BIN="$HOME/rusty_postgres/verify-target/debug/initdb" \
python3 scripts/perf_compare.py --mode both --rows 200 --point-selects 50 \
  --no-docker-start --pg-host 127.0.0.1 --pg-port 55432 --pg-user postgres --pg-db postgres

# Cleanup
docker compose -f no_rust/docker-compose.yml down -v
```

Measured reference run (2026-12-29, same harness, local Docker image `postgres:16-alpine` already present; 200 rows / 50 point selects, debug rusty build):

| Workload | PostgreSQL (docker, 16-alpine) | rusty-postgres (debug) | Gap |
|---|---:|---:|---:|
| Startup to ready | 9 ms* | 325 ms | readiness wait* |
| Insert batch (200 rows) | 2.16 ms (92,719 rows/s) | 132.24 ms (1,512 rows/s) | rusty 61.3x slower |
| Point selects by PK (50) | 0.40 ms avg (2,508 q/s) | 145.75 ms avg (6.9 q/s) | rusty 365.6x slower |
| Seq scan aggregate (200 rows) | 0.33 ms avg (3,042 q/s) | 67.19 ms avg (14.9 q/s) | rusty 204.4x slower |
| Join aggregate (200 rows) | 0.43 ms avg (2,322 q/s) | 67.20 ms avg (14.9 q/s) | rusty 156.1x slower |
| Update (PK range) | 1.49 ms avg (669 q/s) | 88.11 ms avg (11.3 q/s) | rusty 58.9x slower |
| Delete (200 rows) | 1.34 ms (149,143 rows/s) | 123.53 ms (1,619 rows/s) | rusty 92.1x slower |

\*PostgreSQL startup row is readiness-wait time against an already-running container (not a cold start). Use `postgres:latest`/`postgres:18` for an apples-to-apples reference run.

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
