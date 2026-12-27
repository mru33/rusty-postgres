# Rusty PostgreSQL

A PostgreSQL-compatible database server written from scratch in Rust.

Rusty PostgreSQL aims to speak PostgreSQL's wire protocol and SQL dialect well enough that `psql`, libpq
drivers, ORMs and `pg_dump` work unchanged, while rethinking the engine underneath: columnar storage is
the default table layout (with a heap opt-out), execution is vectorized, and a pgAdmin-style web UI ships
with the server. It is built with zero third-party runtime crates (`std` only), so the whole product stays
auditable end to end.

> Reference target: PostgreSQL 18.x · License: MIT OR Apache-2.0

## Repository layout

| Path | Contents |
| --- | --- |
| `postgresql/` | The server: Rust crates for storage, WAL, MVCC, the SQL frontend, planner, executor, wire protocol and more, plus `docs/` with ADRs and compatibility notes. |
| `pgadmin/` | The bundled admin UI: a Rust HTTP/JSON backend (`crates/pgadmin_server`) and an Angular signals frontend (`ui/`). |
| `no_rust/` | Stock PostgreSQL 18 reference environment for differential testing and benchmarking. **No Rust source may live here** — CI enforces it. |
| `tmp/` | Gitignored scratch space. `tmp/TODO.md` holds the living project plan. |

## Quickstart

Requires a Rust toolchain; the pin in `rust-toolchain.toml` is picked up automatically by rustup.

```sh
# Build the whole workspace
cargo build --workspace

# Run the test suite
cargo test --workspace

# Lint and format check
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

To bring up the stock PostgreSQL 18 reference database used for differential tests:

```sh
cd no_rust
docker compose up -d
```

Reference scripts under `no_rust/scripts/` cover initialisation, starting/stopping the server, `psql`
access, dataset loading and golden-output capture.

The admin UI runs separately:

```sh
cd pgadmin/ui
npm install
npm start          # Angular dev server, proxies /api to the Rust backend on 127.0.0.1:5051
cargo run -p pgadmin_server   # Rust API backend
```

## Design principles

- **Security first.** Memory-safe Rust, a tiny audited `unsafe` surface (confined to `rusty_sys`), and no
  third-party runtime dependencies to trust.
- **Differential testing against stock PostgreSQL.** Every feature is compared against the reference
  server's results, SQLSTATE errors and `COPY` output. Compatibility is measured, never assumed.
- **No dependencies.** Zero third-party runtime crates: `std` only, with OS access isolated behind
  `rusty_sys`.
- **Columnar by default, heap on request.** New tables use the columnar access method; `USING heap` (or a
  GUC) opts out. The heap engine remains the correctness oracle and the OLTP path.
- **Correctness before speed.** A walking skeleton first, then vectorized execution. Performance claims
  only ship with reproducible benchmarks.

## Status

Early but functional core. The workspace contains the storage engine, WAL and MVCC, the SQL
frontend, planner, vectorized executor, columnar table access method, the wire-protocol server and
client, `psql`, `initdb`, and the admin UI backend. Stock `psql` connects to our server and runs
`SELECT 1`, `version()`, `SHOW` and `SET` through both the simple and extended query protocols.

`no_rust/` holds a stock PostgreSQL 18.7 server and the unmodified pgAdmin 4, used as the differential
oracle and benchmark baseline. APIs, file formats and SQL coverage are still moving; nothing here is
production-ready.

The admin UI is split between `pgadmin/crates/pgadmin_server` (Rust API) and `pgadmin/ui` (Angular
with signals). The roadmap and open work live in `tmp/TODO.md`; architecture decisions are recorded in
`postgresql/docs/adr/`.

## Parity snapshot

Measured by repository tests and server statement wiring (not full PostgreSQL behavioral parity):

| Metric | Value |
| --- | ---: |
| AST statement variants (`rusty_sql::ast::Statement`) | 90 |
| Statement variants mentioned in server dispatch/engine | 74 |
| `rusty_server` end-to-end tests (`#[test]` in `crates/rusty_server/tests`) | 149 |
| `utility_e2e` passing tests | 69 |

Recent parity additions: `CREATE/ALTER/DROP EVENT TRIGGER`, `CREATE/DROP OPERATOR`, `CREATE/DROP AGGREGATE`, `CREATE/DROP TRANSFORM`, `CREATE CONVERSION`, `CREATE/DROP ACCESS METHOD` command handling.
