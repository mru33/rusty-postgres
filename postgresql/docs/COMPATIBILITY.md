# Compatibility ledger

Every deliberate deviation from PostgreSQL 18 behavior is recorded here with
the test that asserts it. An empty deviation column means we intend to match
PostgreSQL exactly.

| Area | PostgreSQL 18 behavior | Our behavior | Deviation | Test |
| --- | --- | --- | --- | --- |
| Data directory | `PGDATA` layout usable by `pg_ctl`, `pg_upgrade` | Own format; migrate with `pg_dump`/`pg_restore` | Deliberate (ADR-0004) | dump/restore round-trip |
| TLS | `sslmode` up to `verify-full` | `SSLRequest` answered `N`; remote connections refused | Temporary until in-house TLS lands | wire tests |
| Authentication | trust, password, md5, SCRAM, GSSAPI, SSPI, cert | trust on loopback/Unix socket only | Temporary | startup tests |
| Extensions | C ABI loads arbitrary extensions | Built-in shims only | Deliberate for now | extension tests |
| On-disk WAL | PostgreSQL WAL format | Own format | Deliberate (ADR-0004) | WAL recovery tests |
| Columnar storage | Extension/access method | Default table layout | Intentional improvement (ADR-0003) | columnar differential tests |

Rules:

- A row is added before the deviation is merged.
- The test column names a test that fails if the deviation changes.
- Deviations that are not deliberate must be bugs and are fixed, not recorded.
