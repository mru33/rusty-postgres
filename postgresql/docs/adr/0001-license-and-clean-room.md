# ADR-0001: License and clean-room policy

**Status:** Accepted (2026-12-22)

## Context
The reference project `malisper/pgrust` is AGPL-3.0. This repository has no license yet.
The product must stay unencumbered for commercial and open-source use.

## Decision
- License this repository as **MIT OR Apache-2.0**.
- Treat pgrust as **inspiration only**: public documentation, behavior and benchmark claims may be
  studied; no code, comments, tests, or generated artifacts may be copied from it.
- PostgreSQL itself is under the PostgreSQL License (permissive); algorithms may be reimplemented from
  the documented behavior and from the PostgreSQL source with attribution in `NOTICE`.

## Consequences
We may never read pgrust source while writing our code. Compatibility is validated against PostgreSQL
and against public behavior descriptions, not against AGPL code.
