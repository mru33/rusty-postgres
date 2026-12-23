# Rusty PostgreSQL design book

This book describes the database that exists in this repository: its storage
engine, write-ahead log and recovery, MVCC and catalog, columnar access
method, executor and planner, SQL and type system, server and wire protocol,
replication and vacuum, security surface, and test and benchmark tooling.
Every non-trivial claim cites the source as `crate/path.rs:item`, and each
chapter ends with a "known gaps" section that names what is stubbed, missing
or simplified, with the code that shows it.

## Chapters

1. [Storage: pages, relation files, buffer pool, heap](storage.md)
   - 8 KiB slotted pages, item identifiers, CRC32C page checksums, 1 GiB
     relation segments, direct and mapped I/O, the sharded buffer pool and its
     latches, write-ahead ordering, FSM/VM forks, tuple and TOAST encodings,
     heap DML, HOT updates, vacuum and space statistics.
2. [WAL and recovery](wal-and-recovery.md)
   - The 22-byte record header, resource-manager tags, RLE compression,
     full-page images, segment naming, control files, group commit,
     checkpoints, redo dispatch, tail classification, crash recovery, the
     archiver, the summarizer and retention.
3. [MVCC: transactions, snapshots, visibility](mvcc.md)
   - 32-bit transaction ids and wraparound, the 64-bit prototype, snapshots
     and their registry, the commit log and generic SLRU, multixacts,
     subtransactions, two-phase state, commit timestamps, tuple headers and
     hint bits, the visibility algorithm, the visibility map, and freeze
     horizons.
4. [The system catalog](catalog.md)
   - The 24 system relations, 15 system indexes, row encodings, the durable
     store layout, the `catalog.meta` header, bootstrap, the catalog cache and
     invalidation, ACLs, WAL redo and recovery, and snapshot handles.
5. [Columnar storage](columnar.md)
   - The part envelope and footer, row groups, eight integer codecs plus FSST
     and LZ4, the recipe cascade, zone maps, Bloom filters, token indexes,
     MVCC side chunks, delete vectors, stable row ids, the row-store front,
     compaction and clustering, statistics, the index bridge and reported
     compression ratios.
6. [The executor](executor.md)
   - Pull and push execution, batches and vectors, the operator inventory,
     parallel scan/join/aggregate, spill to disk, window functions, subplans,
     row locking, memory accounting and EXPLAIN ANALYZE.
7. [The planner](planner.md)
   - Analysis and rewrite, plan nodes, path generation, join search, the cost
     model, merge joins, window and grouping-set planning, subquery planning,
     index paths, pathkeys and EXPLAIN.
8. [SQL and types](sql-and-types.md)
   - Lexer, parser, AST, diagnostics and deparser; the `Datum` type system and
     I/O registry; numeric, datetime and time zones; JSON/JSONPath; arrays,
     ranges, text search and the encoding/collation layer.
9. [Server, protocol and clients](server-and-protocol.md)
   - Server lifecycle, GUCs, authentication, session state, the engine,
     pgwire framing, the Rust client and the psql-style front end.
10. [Replication and vacuum](replication-and-vacuum.md)
    - Physical and logical replication, slots, pgoutput, logical and parallel
      apply, synchronous replication, vacuum phases, freeze, autovacuum,
      wraparound protection, bloat, progress and rewrite.
11. [Security](security.md)
    - Threat model, authentication, TLS and X.509, ACL/RLS enforcement, the
      admin API, secrets, the cryptographic inventory, the unsafe boundary and
      the security test matrix.
12. [Testing and benchmarks](testing-and-benchmarks.md)
    - Unit, property, fuzz, differential, regression, isolation and crash
      testing; the reference harness; benchmark methodology and measured
      results.

## How to read this book

- **If you want the shape of the system first**, read the
  [architecture map](../ARCHITECTURE.md), then chapters 1, 2 and 3, which cover
  the storage, log and transaction foundations everything else builds on.
- **If you are working on query processing**, read chapters 4, 6 and 7 in that
  order: the catalog feeds analysis, the planner produces the plan tree, and
  the executor consumes it.
- **If you are working on storage or analytics**, read chapters 1 and 5
  together: the heap is the correctness oracle and the columnar method is the
  default for new tables.
- **If you are working on the server or on interoperability**, read chapters 8
  and 9, then 10.
- **If you are evaluating security or correctness**, start with chapter 11 and
  chapter 12, which describe the threat model and the tests that back the
  claims in the other chapters.
- **If you need a precise fact**, follow the citation into the source. The
  "known gaps" sections are the honest boundary of what this book documents:
  they name the stubs rather than describing intended behavior.

## Terminology

- **page / block**: one 8 KiB unit of storage. The terms are used
  interchangeably, matching PostgreSQL.
- **relation**: a table or index, stored as one or more segment files.
- **fork**: an auxiliary file for a relation (`.fsm`, `.vm`, `.toast`,
  `.idx`).
- **segment (storage)**: a 1 GiB slice of a relation file, `base`, `base.1`,
  ...
- **segment (WAL)**: a 16 MiB (default) WAL file named by 24 hex digits.
- **LSN**: a byte offset in the WAL stream.
- **XID**: a 32-bit transaction id that wraps.
- **CID**: a command id within a transaction.
- **TID / CTID**: `(block, line-pointer)` tuple address.
- **RMID**: resource-manager id that selects a WAL record's redo handler.
- **FPI**: full-page image, a complete page copy in WAL for torn-page repair.
- **SLRU**: simple least-recently-used buffer over fixed-size segment files
  (CLOG, subtrans, multixact, commit timestamps).
- **horizon**: the oldest XID/MXID that any snapshot can still need; vacuum
  and freezing advance it.
- **part / row group**: an immutable columnar file and the stripe of rows
  inside it.
- **spill**: writing an operator's in-memory state to a temporary file when it
  exceeds `work_mem`.
