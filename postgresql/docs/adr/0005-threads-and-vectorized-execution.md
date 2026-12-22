# ADR-0005: Thread-based server, vectorized push engine

**Status:** Accepted (2026-12-22)

## Context
PostgreSQL forks a process per connection; pgrust uses threads. Async runtimes add dependencies and
complexity. Performance comes from batching, cache locality and avoiding copies.

## Decision
- One process, **thread per connection** plus background threads (checkpointer, WAL writer, vacuum).
- No async runtime. Blocking I/O on connection threads; `io_uring` later behind `rusty_sys` on Linux.
- The executor interface is **vectorized and push-based from day one**, with batch size configurable
  (1 = row-at-a-time fallback for debugging).
- Shared state uses our own lightweight locks, not `std::sync::Mutex` in hot paths.

## Consequences
No `async` dependency, shared caches across connections, and a single upgrade path from scalar to SIMD.
```
