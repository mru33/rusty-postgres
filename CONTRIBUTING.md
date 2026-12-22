# Contributing

## Prerequisites

- Linux or WSL2 (primary platform), Rust 1.100.1 (installed automatically by
  `rustup` from `rust-toolchain.toml`).
- Docker (only for the stock PostgreSQL reference used in differential tests).

## Build and test

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

Run a single crate while iterating:

```sh
cargo test -p rusty_sql
```

## Reference environment

`no_rust/` holds stock PostgreSQL for comparisons. It is intentionally not
tracked by git.

```sh
cd no_rust
./scripts/start.sh
./scripts/init.sh
./scripts/capture-golden.sh
./scripts/regress.sh
```

## Rules

- **No third-party runtime crates.** `std` only. OS access goes through
  `rusty_sys`.
- **No `unsafe` outside `rusty_sys`.** Every crate declares
  `#![forbid(unsafe_code)]`.
- **PostgreSQL behavior is the specification.** Compare against the reference
  server and record any deliberate deviation in the compatibility ledger with a
  test.
- **Tests are required.** New behavior needs a test that fails before the change.
  Prefer differential tests for SQL behavior and property tests for data
  structures.
- **Never panic on user input.** Return typed errors with PostgreSQL-style
  SQLSTATE codes at the server boundary.
- **Keep secrets out of logs.** Zeroize and compare secrets in constant time.
- **Commit messages and comments are functional.** Describe what changed and
  why; no process, planning, or milestone references.
- **Format and lint clean.** `cargo fmt` and `clippy -D warnings` must pass.

## Layout

| Path | Purpose |
| --- | --- |
| `postgresql/crates/*` | Server crates, one responsibility each |
| `postgresql/docs/adr` | Architecture decisions |
| `pgadmin` | Rust pgAdmin-compatible web UI |
| `no_rust` | Stock PostgreSQL reference (untracked) |

## Architecture decisions

Significant changes (new dependency, new `unsafe` exception, storage format,
wire behavior) need an ADR under `postgresql/docs/adr/` before implementation.
