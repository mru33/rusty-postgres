# ADR-0007: Engineering conventions

**Status:** Accepted (2026-12-22)

## Naming
- Crates: `rusty_*` (one responsibility each). Binaries keep PostgreSQL names (`postgres`, `initdb`,
  `psql`, `pg_dump`) so tools and users find them where they expect.
- SQL-visible identifiers (catalog tables, columns, GUCs, error codes) match PostgreSQL exactly.
- Rust modules are nouns in `snake_case`; public types describe a single concept.

## Errors
- Every crate defines its own error enum implementing `Display` + `std::error::Error`; no `anyhow`
  (and no third-party error crates, per ADR-0002).
- `Result<T, E>` everywhere; no sentinel returns.
- User input never causes a panic. Malformed SQL, protocol frames, pages, and files return typed errors.
- `panic!`/`unwrap`/`expect` are reserved for violated internal invariants; `expect` must explain why the
  invariant holds.
- At the server boundary errors carry a PostgreSQL SQLSTATE and a PostgreSQL-style message. Internal
  details go to the log, never to the client (no file paths, no memory addresses, no secrets).
- Every error path is tested (including corrupted/truncated input).

## Unsafe
- `#![forbid(unsafe_code)]` in every crate except `rusty_sys`.
- `rusty_sys` is the only FFI boundary; every unsafe block carries a `// SAFETY:` comment stating the
  invariant, and safe wrappers hide all raw pointers.
- Any new exception requires an ADR, a review, and Miri coverage where possible.
- Secrets are zeroized after use and compared in constant time.

## Style
- Rust edition 2024, pinned toolchain, `rustfmt`, `clippy -D warnings`.
- Public items documented (`#![deny(missing_docs)]`), with examples where behavior is subtle.
- Prefer slices over `Vec`, borrow over clone, and document time/space complexity in hot paths.
- No `println!` in libraries; the server logs through its logger.

## Commits and comments
- Commit messages and code comments are purely functional: they describe what the code does and why.
- Never mention development phases, milestones, roadmaps, planning documents, agent or session names.
- Comments explain invariants, units, ownership, and non-obvious tradeoffs, not the history of the change.
- Commit subjects are imperative and scoped, for example `Add B-tree page split validation`.
- Every commit builds and passes the test suite for the crates it touches.

## Performance
- Correctness first, then measurement. No optimization without a benchmark in `rusty_bench`.
- Hot paths avoid allocation, dynamic dispatch, and per-row virtual calls where batching is possible.
- Benchmarks and their thresholds are versioned with the code.

## Compatibility
- PostgreSQL behavior is the specification. Any deliberate deviation is recorded in
  `postgresql/docs/COMPATIBILITY.md` with the test that asserts it.

## Dependencies
- Path dependencies inside the workspace only. Adding an external crate is a product change requiring an
  ADR, and is never allowed in release builds without one.

## Build hygiene
- Reuse before recreating: build artifacts, Docker images, containers, named volumes, installed toolchains
  and downloaded corpora are reused rather than rebuilt or re-fetched.
- One shared Cargo target directory by default. Per-crate target directories are only for short-lived
  isolation when a concurrent edit makes the shared tree uncompilable, and are deleted afterwards.
- Docker build caches and stopped experiment containers are pruned after each experiment; base images
  and named data volumes that are reused are kept.
- Generated artifacts (target/, node_modules/, dist/, Docker volumes) are never committed.
