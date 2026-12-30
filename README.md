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
| Performance (release build, local microbench) | Reference baseline | PK point selects ~1.4x, scalar aggregate ~2.9x, join aggregate ~2.2x PostgreSQL; writes ~5-14x slower on the 200-row microbench (see numbers below) | **Not performance-parity** |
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

Latest reference run (2026-12-30, same host/harness, ephemeral Docker `postgres:16-alpine`, 200 rows / 50 point selects, **release** rusty build at `9b04d8a`):

| Workload | PostgreSQL (docker, 16-alpine) | rusty-postgres (release) | Gap |
|---|---:|---:|---:|
| Insert batch (200 rows) | 3.66 ms (54,711 rows/s) | 24.04 ms (8,318 rows/s) | rusty 6.6x slower |
| Point selects by PK (50) | 0.43 ms avg (2,312 q/s) | 0.59 ms avg (1,686 q/s) | **rusty 1.37x slower** |
| Seq scan aggregate (200 rows) | 0.35 ms avg (2,837 q/s) | 1.01 ms avg (989 q/s) | **rusty 2.87x slower** |
| Join aggregate (200 rows) | 0.61 ms avg (1,631 q/s) | 1.35 ms avg (742 q/s) | **rusty 2.20x slower** |
| Update (PK range) | 1.45 ms avg (690 q/s) | 7.37 ms avg (136 q/s) | rusty 5.1x slower |
| Delete (200 rows) | 3.13 ms (63,974 rows/s) | 23.14 ms (8,643 rows/s) | rusty 7.4x slower |

A second same-host run gave ratios insert 7.7x, point 1.8x, aggregate 2.7x, join 2.0x, update 5.5x, delete 13.7x (the PostgreSQL delete timing is the noisiest cell). Quiet rusty-only `perf_bench.py` runs measured point selects 0.54-0.57 ms, scalar aggregate 0.85-0.93 ms, join 1.0-1.23 ms and insert 20-21 ms.

The large read/aggregate improvement came from four changes:

- A direct index→heap fast path for simple `WHERE indexed_col = literal/param` point selects (single heap table, plain columns or `*`); other shapes use the normal planner/executor. Point selects were 17.70 ms avg (38.1x slower) before this path.
- Reusing one immutable built-in function `Registry` per engine thread instead of re-bootstrapping ~1,500 functions (with an O(F²) duplicate scan) for every statement — the dominant executor fixed cost for aggregate/join/DML queries.
- A direct heap aggregate scanner plus a scalar-aggregate executor path for `count(*)` / `count(col)` / numeric `sum(col)` over an unfiltered sequential scan, decoding only the needed columns.
- pgwire message/row encoding allocation reductions and WAL/CRC32C/record-encoding/file-size overhead reductions on the write path.

Remaining gaps are concentrated in write-path durability batching (per-row WAL flush/full-page-image count) and the general planner/executor fixed cost for shapes without a fast path. Debug builds remain substantially slower than release; use the release profile for performance measurements.

## What is implemented

- Storage: heap + columnar tables, MVCC, WAL/replay, buffer pool, vacuum/autovacuum, indexes (B-tree/hash/GIN/BRIN).
- SQL: parser/planner/vectorized executor, DDL/DML, transactions/savepoints/2PC, CTEs/window/grouping/merge, views/triggers/RLS/privileges.
- Compatibility: PostgreSQL wire protocol, `psql`-oriented flows, broad `pg_catalog`/information_schema coverage, SQL functions/PLpgSQL.
- Tooling: `initdb`, `psql` client, `pg_dump`-oriented support, pgAdmin backend/UI skeleton.

## What is not done

- Full semantic parity with PostgreSQL 18 (all overloads, edge cases, planner/catalog/protocol behavior).
- Performance parity: read/aggregate paths are within ~1.4-3x PostgreSQL in release after direct point/aggregate paths and registry reuse, but write paths remain ~5-14x slower on the measured microbench (per-row WAL flush/full-page-image cost) and debug builds are much slower.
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
