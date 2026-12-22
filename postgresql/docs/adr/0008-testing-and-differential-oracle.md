# ADR-0008: Testing pyramid and the differential oracle

**Status:** Accepted (2026-12-22)

## Principle
A feature is done when its tests are in CI and the result is comparable to stock PostgreSQL. We do not
trust a test suite alone; we compare against the reference implementation and we inject failures.

## Layers (bottom to top)
1. **Unit tests** per crate: pure functions, codecs, page layouts, parser edge cases, error paths.
2. **Property tests** with generators we write ourselves (no proptest crate): roundtrips, invariants,
   oracle comparisons (`BTreeMap` for the B-tree, heap results for columnar results).
3. **Protocol conformance**: golden frames captured from PostgreSQL 18 and replayed against our server;
   malformed-frame fuzzing must yield clean errors, never panics.
4. **Golden/differential tests**: the same SQL runs against our server and stock PostgreSQL. Compared:
   result rows, column names/types, `COPY` bytes, command tags, SQLSTATE, severity, message, detail,
   hint. Normalized away: `LOCATION:` lines, `pg_temp_N`, absolute paths, timings, version strings.
   Never compared: `EXPLAIN` tree shapes.
5. **Upstream regression suite**: `src/test/regress` as the scoreboard, run through `rusty_regress` and
   also through real `pg_regress` against our server. Per-file pass rate is published; every failure is
   fixed or documented as a deviation.
6. **Isolation tests**: upstream isolation specs for READ COMMITTED / REPEATABLE READ / SERIALIZABLE.
7. **Crash injection**: kill at every WAL write, page write and fsync boundary; recovery must reproduce
   exactly the committed state (recovery is idempotent).
8. **Fuzzing**: SQL grammar mutation and SQLsmith-style query generation, protocol frame fuzzing, codec
   fuzzing, storage/page fuzzing. Every minimized failure becomes a permanent regression test.
9. **Formal verification (selective)**: Kani proofs for pure functions (numeric, datetime, encoding,
   page arithmetic) with a ledger of verified functions.
10. **Benchmarks**: ClickBench, TPC-H/SSB, TPC-C/YCSB/pgbench, storage-size and compression ratios.
    Thresholds are enforced on dedicated hardware.

## Rules
- No merge without a test that fails before the change.
- Tests are deterministic: no `now()`, no randomness, no unordered result sets unless explicitly sorted.
- Every test creates a unique temp directory and cleans up.
- A flaky test is quarantined and fixed; it is never silently ignored.
- CI gates: fmt, clippy, build, unit, no_rust purity, docs. Nightly: full regress, isolation, fuzz,
  crash injection, benchmarks.
- Coverage is tracked per crate, but the differential pass rate is the primary quality metric.
