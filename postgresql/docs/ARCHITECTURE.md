# Architecture

Rusty PostgreSQL is a PostgreSQL-compatible database server written in Rust with zero
third-party runtime dependencies. This document maps the crates and the path of a query.

## Layers

Each layer may depend only on layers below it. There are no cycles, and storage crates
never depend on SQL crates.

```
apps          pgadmin_server (Rust API)  +  pgadmin/ui (Angular, signals)
tools         rusty_psql  rusty_initdb  rusty_testkit  rusty_bench
server        rusty_server        rusty_client
execution     rusty_catalog  rusty_funcs  rusty_planner  rusty_exec
storage       rusty_storage  rusty_wal  rusty_mvcc  rusty_index  rusty_heap  rusty_columnar
foundations   rusty_mem  rusty_types  rusty_sql  rusty_pgwire
platform      rusty_sys  rusty_crypto
```

- `rusty_sys` is the only crate allowed to contain `unsafe`: it holds the OS FFI
  declarations and wraps them in safe APIs. Every other crate is `#![forbid(unsafe_code)]`.
- `rusty_crypto` is the single audited home for hashes, MACs, KDFs, AEAD and SCRAM helpers.
- No crate depends on an external package. Path dependencies inside the workspace only.

## Query path

```
client --wire--> rusty_server::session
                    |  rusty_pgwire (framing, startup, extended protocol)
                    |  rusty_sql    (lexer, parser -> raw AST)
                    |  rusty_planner(analyze -> rewrite -> paths -> plan)
                    |  rusty_exec   (compile plan -> vectorized operators)
                    |  rusty_funcs  (expressions, casts, aggregates)
                    v
              table access method: rusty_heap | rusty_columnar
                    |  rusty_mvcc    (snapshot, xid visibility)
                    |  rusty_index   (btree/hash/BRIN)
                    |  rusty_storage (8 KiB pages, buffer pool, smgr)
                    |  rusty_wal     (records, segments, redo)
                    v
              rusty_sys (files, mmap, fsync, sockets)
```

`rusty_catalog` supplies names, OIDs and metadata to the planner and executor.
`rusty_mem` backs per-query memory contexts with a global budget.

## Storage

- Row store: slotted 8 KiB pages, item pointers, TOAST, free-space and visibility maps.
- Columnar store (default for new tables): immutable parts with row groups, per-column
  encodings, zone maps, delete vectors, a row-store front and background compaction.
  `USING heap` opts a table out.
- WAL is written and flushed before dirty data pages (write-ahead rule), and recovery
  replays from the last checkpoint.

## Concurrency

One process, one thread per connection, plus background threads (checkpointer, WAL
writer, vacuum, columnar compaction). Shared state is protected by our own lightweight
latches; there is no async runtime.

## Security boundaries

- Wire input is length-checked before allocation and never panics on malformed frames.
- Authentication is SCRAM-SHA-256 by default; remote connections require TLS.
- Authorization (roles, ACLs, row-level security) is enforced in the executor, not the UI.
- `pgadmin_server` talks to databases only through `rusty_client` and parameterized
  protocol messages; its sessions use HttpOnly/SameSite cookies, CSRF tokens and a CSP.
- Secrets are zeroized and compared in constant time.
