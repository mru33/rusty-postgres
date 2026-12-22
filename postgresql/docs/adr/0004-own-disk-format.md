# ADR-0004: Own on-disk format; interoperate over the wire

**Status:** Accepted (2026-12-22)

## Context
Matching PostgreSQL's data directory byte-for-byte would constrain every storage decision and slow
down the columnar work. Clients and tools already interoperate through the wire protocol.

## Decision
- Do **not** target PostgreSQL on-disk compatibility.
- Interoperate through the PostgreSQL v3 wire protocol and `pg_dump`/`pg_restore`.
- Keep the catalog *logical* shape compatible (table and column names, OIDs semantics) so clients that
  introspect `pg_catalog` still work.

## Consequences
Full freedom for page layout, columnar parts, compression and WAL. Migration paths are dump/restore,
which is what users do across major versions anyway.
