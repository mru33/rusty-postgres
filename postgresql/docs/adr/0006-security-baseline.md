# ADR-0006: Security baseline

**Status:** Accepted (2026-12-22)

## Decision
- **Authentication:** SCRAM-SHA-256 by default (with channel binding once TLS exists); MD5 disabled
  unless explicitly enabled; `trust` only on the local Unix socket.
- **Transport:** bind to localhost / Unix socket by default. Non-local connections require TLS. TLS 1.3
  is implemented in-house (`rusty_tls`) before remote exposure; no third-party TLS crate.
- **Authorization:** PostgreSQL-compatible roles, ACLs, and row-level security. Every object access is
  checked in the executor, not in the UI layer.
- **Memory safety:** `#![forbid(unsafe_code)]` in every crate except `rusty_sys`; secrets are zeroized
  and compared in constant time; all input lengths are validated before allocation.
- **SQL injection:** pgAdmin talks to servers only through the parameterized wire protocol.
- **Supply chain:** zero runtime crates (ADR-0002); reproducible release builds; checksums.
- **Admin UI:** bound to localhost, HttpOnly + SameSite cookies, CSRF tokens, CSP, no `eval`, credentials
  encrypted at rest with a key derived from the login password.
- **Verification:** fuzzing, differential tests, crash injection, and Kani proofs for pure functions.

## Consequences
Remote access is unavailable until TLS lands. This is deliberate: no plaintext credentials over the
network, ever.
