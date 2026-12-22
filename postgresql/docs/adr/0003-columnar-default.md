# ADR-0003: Columnar storage is the default table layout

**Status:** Accepted (2026-12-22)

## Context
"Columnar by default but opt-in" is ambiguous. Analytical workloads dominate the performance goal,
while OLTP tables need a row store.

## Decision
- New tables default to the columnar access method: `default_table_access_method = rustycolumnar`.
- Users opt out per table with `CREATE TABLE ... USING heap`, or globally by setting the GUC.
- Columnar tables support full MVCC DML: `INSERT`, `UPDATE`, `DELETE`, `ON CONFLICT`, `MERGE`.

## Consequences
Analytics is fast out of the box. The heap engine remains the correctness oracle and the OLTP path.
Every columnar feature must be differentially tested against heap results.
