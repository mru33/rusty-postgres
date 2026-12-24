# Compatibility ledger

Every deliberate deviation from PostgreSQL 18 behavior is recorded here with
the test that asserts it. An empty deviation column means we intend to match
PostgreSQL exactly.

| Area | PostgreSQL 18 behavior | Our behavior | Deviation | Test |
| --- | --- | --- | --- | --- |
| Data directory | `PGDATA` layout usable by `pg_ctl`, `pg_upgrade` | Own format; migrate with `pg_dump`/`pg_restore` | Deliberate (ADR-0004) | dump/restore round-trip |
| TLS | `sslmode` up to `verify-full`, TLS 1.2/1.3 | In-house TLS 1.3 in `rusty_tls`; `SSLRequest` answered `S` when `ssl=on`, `N` otherwise; client supports disable/prefer/require/verify-ca/verify-full | TLS 1.2, GSSAPI encryption and TLS session tickets are not implemented | `rusty_tls` and `rusty_client` tests |
| Authentication | trust, password, md5, SCRAM, GSSAPI, SSPI, cert | trust, password, md5 and SCRAM-SHA-256 (with channel binding); `initdb` writes SCRAM verifiers | GSSAPI, SSPI and client-certificate authentication are not implemented | `rusty_server` auth tests |
| Extensions | C ABI loads arbitrary extensions | Built-in shims only | Deliberate for now | extension tests |
| Protocol version | v3.2 with 256-bit cancel keys | v3.2 startup protocol negotiation | 256-bit cancel keys are not implemented yet | `rusty_pgwire` tests |
| On-disk WAL | PostgreSQL WAL format | Own format | Deliberate (ADR-0004) | WAL recovery tests |
| Columnar storage | Extension/access method | Default table layout | Intentional improvement (ADR-0003) | columnar differential tests |

Rules:

- A row is added before the deviation is merged.
- The test column names a test that fails if the deviation changes.
- Deviations that are not deliberate must be bugs and are fixed, not recorded.
