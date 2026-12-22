# Security Policy

## Reporting

Report vulnerabilities privately through GitHub Security Advisories on
`mru33/rusty-postgres`. Do not open a public issue for an exploitable bug.
Include affected component, version or commit, reproduction steps, and impact.

## Supported versions

The project is pre-release. Only the current `main` is supported; fixes are
applied there.

## Security baseline

- Memory-safe Rust; `unsafe` is confined to `rusty_sys` and audited.
- Zero third-party runtime crates, to minimize supply-chain exposure.
- SCRAM-SHA-256 authentication by default; MD5 only for compatibility.
- Remote connections require TLS. Until TLS is available, bind to loopback or
  a Unix socket only.
- PostgreSQL-compatible roles, ACLs, and row-level security.
- Secrets are zeroized and compared in constant time; never written to logs.
- Input lengths are validated before allocation; malformed input never panics.
- Fuzzing, differential testing, crash injection, and formal verification
  (Kani) are part of the test strategy.

## Scope

In scope: SQL injection, authentication bypass, privilege escalation, memory
safety, denial of service through resource exhaustion, path traversal,
credential leakage, protocol smuggling, and unsafe deserialization of pages,
WAL, protocol frames, or columnar parts.

Out of scope: vulnerabilities requiring a compromised host account, physical
access, or an already-trusted superuser; missing features that are documented as
unsupported.

## Handling

Reports are triaged, reproduced with a failing test, fixed, and covered by a
regression test. Credit is given on request.
