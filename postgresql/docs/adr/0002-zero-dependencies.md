# ADR-0002: Zero third-party runtime dependencies

**Status:** Accepted (2026-12-22)

## Context
Supply-chain attacks are a top security risk. Fewer dependencies also means fewer version conflicts and
a fully understood performance profile.

## Decision
- **Zero third-party runtime crates.** `std` is allowed. OS access goes through `rusty_sys`, which holds
  the only `unsafe` FFI declarations.
- Dev/build tooling (rustc, cargo, rustfmt, clippy, miri, kani, docker, stock PostgreSQL) is allowed and
  never ships in a product binary.
- Any future exception requires an ADR, a security review, and must be excluded from release builds.

## Consequences
We must write our own regex engine, compression, JSON, TLS, HTTP, and UI assets. This is more work, but
it maximizes auditability, portability, and speed control.
