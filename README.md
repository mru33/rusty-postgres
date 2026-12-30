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
| Performance (release build, local microbench) | Reference baseline | PK point selects ~1.2x, scalar aggregate ~1.5-2x, join aggregate ~2x PostgreSQL; update ~4-5x, insert ~8-10x, delete ~15x slower on the 200-row microbench (see numbers below) | **Not performance-parity** |
| Server e2e tests | PG regression suite (not count-comparable) | 793 Rust e2e tests (including 72 utility/DDL tests) | Project test coverage indicator |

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

Latest reference run (2026-12-30, same host/harness, ephemeral Docker `postgres:16-alpine`, 200 rows / 50 point selects, **release** rusty build at `4d50829`):

| Workload | PostgreSQL (docker, 16-alpine) | rusty-postgres (release) | Gap |
|---|---:|---:|---:|
| Insert batch (200 rows) | 2.61 ms (76,506 rows/s) | 19.79 ms (10,108 rows/s) | rusty 7.6x slower |
| Point selects by PK (50) | 0.38 ms avg (2,606 q/s) | 0.45 ms avg (2,198 q/s) | **rusty 1.19x slower** |
| Seq scan aggregate (200 rows) | 0.36 ms avg (2,758 q/s) | 0.71 ms avg (1,407 q/s) | **rusty 1.96x slower** |
| Join aggregate (200 rows) | 0.45 ms avg (2,239 q/s) | 0.89 ms avg (1,125 q/s) | **rusty 1.99x slower** |
| Update (PK range) | 1.33 ms avg (749 q/s) | 6.12 ms avg (163 q/s) | rusty 4.6x slower |
| Delete (200 rows) | 1.43 ms (139,806 rows/s) | 20.78 ms (9,622 rows/s) | rusty 14.5x slower |

Two same-host runs bracketed the ratios: point 1.18-1.19x, aggregate 1.48-1.96x, join 1.99-2.05x, update 3.8-4.6x, insert 7.6-10.1x, delete 14.5-15.5x. The PostgreSQL insert/delete timings are the noisiest cells on this shared host. Quiet rusty-only `perf_bench.py` runs measured point selects 0.40 ms (~2,500 q/s), scalar aggregate 0.69-0.72 ms, join 0.79-0.81 ms and insert 18-21 ms.

The read/aggregate improvement came from:

- A direct index→heap fast path for simple `WHERE indexed_col = literal/param` point selects (single heap table, plain columns or `*`); other shapes use the normal planner/executor. Point selects were 17.70 ms avg (38.1x slower) before this path.
- Reusing one immutable built-in function `Registry` per engine thread instead of re-bootstrapping ~1,500 functions (with an O(F²) duplicate scan) for every statement — the dominant executor fixed cost for aggregate/join/DML queries.
- A direct heap aggregate scanner plus a scalar-aggregate executor path for `count(*)` / `count(col)` / numeric `sum(col)` over an unfiltered sequential scan, decoding only the needed columns.
- Caching per-session GUC/setting-detail and prepared-statement/cursor snapshots behind revision counters and skipping the user-function engine round-trip for function-free `SELECT`s (roughly halved `SELECT 1` latency).
- HOT-aware index maintenance: updates that do not change indexed columns skip index remove/add, with redirect-chain-anchored removal and an O(1) encoded-key uniqueness probe; relation-lock de-duplication.
- pgwire message/row encoding allocation reductions and WAL/CRC32C/record-encoding/file-size overhead reductions on the write path.

Remaining gaps are concentrated in delete/insert throughput (per-row index removal and WAL flush/full-page-image count) and the general planner/executor fixed cost for shapes without a fast path. Debug builds remain substantially slower than release; use the release profile for performance measurements.

## What is implemented

- Storage: heap + columnar tables, MVCC, WAL/replay, buffer pool, vacuum/autovacuum, indexes (B-tree/hash/GIN/BRIN).
- SQL: parser/planner/vectorized executor, DDL/DML, transactions/savepoints/2PC, CTEs/window/grouping/merge, views/triggers/RLS/privileges.
- Compatibility: PostgreSQL wire protocol, `psql`-oriented flows, broad `pg_catalog`/information_schema coverage, SQL functions/PLpgSQL.
- Tooling: `initdb`, `psql` client, `pg_dump`-oriented support, pgAdmin backend/UI skeleton.

## What is not done

- Full semantic parity with PostgreSQL 18 (all overloads, edge cases, planner/catalog/protocol behavior).
- Performance parity: point selects (~1.2x), scalar aggregate (~1.5-2x) and join aggregate (~2x) are close to PostgreSQL in release after direct fast paths, registry reuse and session caching; update (~4-5x), insert (~8-10x) and especially delete (~15x) still trail on the measured microbench, largely from per-row index/WAL work; debug builds are much slower.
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
