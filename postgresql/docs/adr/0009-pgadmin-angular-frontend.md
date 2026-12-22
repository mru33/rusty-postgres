# ADR-0009: pgAdmin frontend uses Angular

**Status:** Accepted (2026-12-22)

## Context
We ship our own admin UI alongside the server. The backend is Rust (`pgadmin_server`):
HTTP/1.1, JSON, sessions, CSRF and the PostgreSQL wire client. The user wants the
frontend in Angular, using its signals-based reactivity.

The standard pgAdmin 4 remains available unmodified in `no_rust/pgadmin/` for
comparison and for full-feature administration.

## Decision
- `pgadmin/crates/pgadmin_server` stays the Rust backend and serves the JSON API.
- `pgadmin/ui` is an Angular standalone application (TypeScript), using signals for
  state, Angular's router, and `HttpClient` against the Rust API.
- Development runs `ng serve` with a proxy to the Rust API. Production builds
  `ng build` and the Rust server serves the static output.
- Angular and its npm toolchain are an explicit exception to the zero-dependency
  rule for the *admin frontend only*. The database server (`postgresql/`) never
  depends on npm, Node, or any JavaScript runtime.
- Node and Angular CLI are development tools, installed in user space when the
  system does not provide them; `node_modules` and build output are untracked.

## Consequences
- UI development needs Node/Angular CLI; server development does not.
- CI gets a separate UI job (install, build, lint, unit tests); the Rust job stays
  dependency-free.
- The admin UI can use the ecosystem's tooling while the database engine keeps its
  audited, zero-dependency core.
