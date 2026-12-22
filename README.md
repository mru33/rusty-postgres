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
| `pgadmin/` | The bundled Rust pgAdmin-style web app (server + hand-written HTML/CSS/JS UI). |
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

Early days: **Phase 0/1**, building the walking skeleton. The workspace currently contains the
`rusty_sys`, `rusty_mem` and `rusty_pgwire` crates; the goal of this phase is a real `psql` session that
connects and runs `SELECT 1`. APIs, file formats and SQL coverage are all still moving, and nothing here
is production-ready.

The roadmap, phases and open decisions live in `tmp/TODO.md`; architecture decisions are recorded in
`postgresql/docs/adr/`.
