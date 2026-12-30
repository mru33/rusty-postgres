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
| Performance (release build, local microbench) | Reference baseline | PK point selects ~1.5x PostgreSQL after a direct index→heap fast path; scan/join/write paths still ~9-20x slower (see numbers below) | **Not performance-parity** |
| Server e2e tests | PG regression suite (not count-comparable) | 787 Rust e2e tests (including 72 utility/DDL tests) | Project test coverage indicator |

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

Performance parity is a goal, not current reality. Measured side-by-side with the same harness (`scripts/perf_compare.py`) on the same host.

**Measurement setup (2026-12-30):** Linux 6.18 (WSL2) x86_64, AMD Ryzen 7 PRO 8840HS (16 logical CPUs), rustc 1.100.1, `CARGO_TARGET_DIR=$HOME/rusty_postgres/verify-target`, `CARGO_INCREMENTAL=0`, single client, fresh `initdb` data dir per run, heap tables.

### Side-by-side with PostgreSQL (Docker baseline)

The Docker baseline is an ephemeral container (no volume, removed after the run); no baseline state is stored in the repository.

```sh
# Start an ephemeral stock PostgreSQL reference (image already present locally)
docker run -d --name rp-pg16 -e POSTGRES_HOST_AUTH_METHOD=trust \
  -p 127.0.0.1:55432:5432 postgres:16-alpine

# Compare (release build) vs PostgreSQL on the same workload
RUSTY_POSTGRES_BIN="$HOME/rusty_postgres/verify-target/release/postgres" \
RUSTY_INITDB_BIN="$HOME/rusty_postgres/verify-target/release/initdb" \
python3 scripts/perf_compare.py --mode both --rows 200 --point-selects 50 \
  --no-docker-start --pg-host 127.0.0.1 --pg-port 55432 --pg-user postgres --pg-db postgres

# Cleanup: removes the container and its writable layer; adds no image or volume
docker rm -f rp-pg16
```

Latest reference run (2026-12-30, same host/harness, ephemeral Docker `postgres:16-alpine`, 200 rows / 50 point selects, **release** rusty build at `a9c547a`):

| Workload | PostgreSQL (docker, 16-alpine) | rusty-postgres (release) | Gap |
|---|---:|---:|---:|
| Insert batch (200 rows) | 2.44 ms (81,888 rows/s) | 40.37 ms (4,955 rows/s) | rusty 16.5x slower |
| Point selects by PK (50) | 0.44 ms avg (2,253 q/s) | 0.67 ms avg (1,484 q/s) | **rusty 1.52x slower** |
| Seq scan aggregate (200 rows) | 0.42 ms avg (2,367 q/s) | 8.19 ms avg (122 q/s) | rusty 19.4x slower |
| Join aggregate (200 rows) | 0.50 ms avg (2,001 q/s) | 8.54 ms avg (117 q/s) | rusty 17.1x slower |
| Update (PK range) | 1.60 ms avg (625 q/s) | 14.86 ms avg (67 q/s) | rusty 9.3x slower |
| Delete (200 rows) | 1.62 ms (123,271 rows/s) | 32.45 ms (6,164 rows/s) | rusty 20.0x slower |

The point-select result comes from a direct index→heap fast path for simple `WHERE indexed_col = literal/param` selects (single table, plain column projection or `*`, heap access method); every other shape falls back to the normal planner/executor. The same workload measured 17.70 ms avg (56.5 q/s, 38.1x slower) before that path, so the fast path is ~26x on this workload and is stable across repeated runs (0.67-0.95 ms avg).

Non-point workloads are sensitive to host load; an earlier quiet same-day run measured insert 12.4x, join 12.3x, update 10.3x and delete 23.3x. Treat the non-point ratios as an order-of-magnitude range, not a fixed score.

Debug builds remain substantially slower than release (tens of ms per simple query on this harness); use the release profile for performance measurements.

## What is implemented

- Storage: heap + columnar tables, MVCC, WAL/replay, buffer pool, vacuum/autovacuum, indexes (B-tree/hash/GIN/BRIN).
- SQL: parser/planner/vectorized executor, DDL/DML, transactions/savepoints/2PC, CTEs/window/grouping/merge, views/triggers/RLS/privileges.
- Compatibility: PostgreSQL wire protocol, `psql`-oriented flows, broad `pg_catalog`/information_schema coverage, SQL functions/PLpgSQL.
- Tooling: `initdb`, `psql` client, `pg_dump`-oriented support, pgAdmin backend/UI skeleton.

## What is not done

- Full semantic parity with PostgreSQL 18 (all overloads, edge cases, planner/catalog/protocol behavior).
- Performance parity: PK point selects are ~1.5x PostgreSQL in release after a direct index→heap fast path, but seq scan/aggregate/join and write paths remain ~9-20x slower on the measured microbench; debug builds are much slower.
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
