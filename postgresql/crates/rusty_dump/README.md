# rusty_dump

Logical backup and restore for Rusty PostgreSQL: `pg_dump`, `pg_restore` and
the library behind them.

The crate connects with `rusty_client`, opens a `REPEATABLE READ` transaction,
reads the catalog through SQL, copies table data inside the same snapshot and
writes plain SQL, the Rusty custom archive, tar, or a directory archive. It is
`std`-only, forbids `unsafe` and has no third-party dependencies.

## Binaries

```text
pg_dump [OPTION]... [DBNAME]
pg_restore [OPTION]... [FILENAME]
pg_dumpall [OPTION]...
```

`pg_dump` supports `--format=plain|custom|tar|directory`, `--jobs`,
`--schema-only`, `--data-only`, `--table`, `--schema`, `--exclude-table`,
`--exclude-table-data` and `--exclude-schema` (all repeatable),
`--strict-names`, `--inserts`, `--column-inserts`,
`--on-conflict-do-nothing`, `--rows-per-insert` (which implies `--inserts`),
`--no-owner`, `--no-acl`, `--no-tablespaces`,
`--no-table-access-method`, `--no-security-labels`, `--role`,
`--serializable-deferrable`, `--clean`, `--if-exists`, `--create`,
`--encoding`, `--compress` and `--file`. Directory format requires `--file`,
and `--jobs` requires directory format. Connection options are `-h`, `-p`,
`-U` and `-d`; `PGHOST`, `PGPORT`, `PGUSER`, `PGDATABASE` and `PGPASSWORD` fill
in defaults. `--role` runs `SET ROLE` after connecting, and
`--serializable-deferrable` opens the snapshot with
`BEGIN ISOLATION LEVEL SERIALIZABLE DEFERRABLE`.

`pg_restore` reads custom, tar and directory archives (and copies plain SQL
through). It supports `--list`, `--use-list`, `--table`, `--schema`,
`--exclude-table`, `--exclude-table-data` and `--exclude-schema` (repeatable),
`--strict-names`, `--section` (repeatable), `--schema-only`, `--data-only`,
`--clean`, `--if-exists`, `--no-owner`, `--no-acl`/`--no-privileges`,
`--no-comments`, `--no-publications`, `--no-subscriptions`, `--no-tablespaces`,
`--no-table-access-method`, `--no-security-labels`, `--role`,
`--serializable-deferrable`, `--create`, `--single-transaction`,
`--exit-on-error`, `--jobs`, `--file` and `--dbname`. With `--dbname` the
archive is restored through client connections and errors report the server's
SQLSTATE; directory and custom data blocks use `--jobs` worker connections.
`--single-transaction` wraps a client restore in one transaction (serializable
and deferrable when `--serializable-deferrable` is given, which has no effect
without `--single-transaction`) and cannot be combined with `--jobs`; with
`--clean` the drops are part of that transaction and roll back with it.

`--use-list=FILE` accepts the output of `--list`: comment lines are ignored and
the `id;` numbers select TOC records. `--use-list` and `--section` are
intersected, so a record must be selected by id and belong to a requested
section. Exclusion patterns use the same matching as `-t`/`-n`, and
`--strict-names` reports every include or exclude pattern that matched nothing
with a `42P01`-style error.

`pg_dumpall` dumps a whole cluster. `--globals-only` emits roles, memberships,
tablespaces and database-level ownership, ACLs and settings; `--roles-only` and
`--tablespaces-only` narrow that. It also supports `--clean`, `--if-exists`,
`--no-role-passwords`, `--no-owner`, `--no-acl`, `--no-tablespaces`,
`--no-comments`, `--no-publications`, `--no-subscriptions`, `--role`, `--file`
and the usual connection options. Every non-template database is dumped in turn after a
`CREATE DATABASE` and `\connect` line. Role passwords are only emitted when the
catalog stores a SCRAM verifier; plaintext or other hashes are dropped, and
`--no-role-passwords` drops all of them.

```sh
pg_dump -d app -Fc -f app.dump
pg_dump -d app -Fd -j 4 -f app.dir
pg_restore -l app.dump
pg_restore --section=pre-data -t users app.dump | psql -d app
pg_restore -d app -j 4 app.dir
```

## Streaming

Plain SQL and custom archives are written incrementally through
`stream::stream_dump`: catalog entries are emitted as they are planned and
table rows are streamed from `COPY ... TO STDOUT` into the writer one row at a
time. Memory is bounded by one table's COPY payload (returned by the client)
plus the buffer the custom archive needs for a record's length and checksum.
Catalog entries and the restore-order plan stay in memory; a dump does not
hold all table data at once. Tar and directory writers store one data member
per table.

## Archive formats

The custom archive is a header plus length-prefixed records:

```text
header:  "RUSTYDMP" (8 bytes), version u16 LE, codec u16 LE
record:  tag u8, payload length u32 LE, payload, CRC32C(payload) u32 LE
```

Record tags are metadata (1), catalog entry (2), data block (3) and end (4).
Metadata carries the database name, encoding, session header, database owner,
ACL and comment. Entries carry a kind, restore section, name, optional owning
table, create SQL and optional drop SQL. Data blocks carry a table name, a
`COPY` statement (or no statement for `INSERT` data), a row count and the
payload. Every record is checksummed with CRC32C. `src/archive.rs` documents
the payload layouts.

Tar and directory formats keep the same TOC in `toc.dat` and store each data
block in a numbered file (`1.dat`, `2.dat`, ...). Tar members are POSIX ustar
regular files and the header checksum is validated on read; a truncated or
corrupted member is an error. Directory archives are just `toc.dat` plus the
numbered files.

## Compression

`--compress 0` stores data blocks verbatim. Levels `1` through `9` all select
the only compressing codec, a run-length encoder, so the levels collapse; the
codec id is stored in the archive header's reserved field. Compression applies
to custom-archive data blocks. Tar and directory data files are written
uncompressed.

## Diff mode

`pg_dump --diff FILE` compares the current schema with a previous plain dump.
The previous file is parsed into schema objects (data statements and COPY
payloads are skipped), then added, removed and changed objects are reported.
`--diff-mode=objects` writes the full SQL of added and changed objects plus a
summary; `--diff-mode=sql` writes a line-oriented diff. Diff mode implies
schema-only output and requires plain format.

## Library

```rust
use rusty_client::ClientOptions;
use rusty_dump::discover::Snapshot;
use rusty_dump::emit::{self, RenderOptions};
use rusty_dump::stream::{self, PlainWriter, DataMode};

let client = rusty_client::Client::connect(
    ClientOptions::new("postgres").with_database("postgres"),
)?;
let mut snapshot = Snapshot::begin(client)?;
let catalog = snapshot.discover()?;
let options = RenderOptions::default();
let plan = emit::plan_dump(&catalog, &options);

let mut sql = Vec::new();
let mut writer = PlainWriter::new(&mut sql, options.clone(), Vec::new());
stream::stream_dump(&plan, &mut snapshot, &mut writer, &DataMode::from(&options))?;
snapshot.finish()?;
```

## Limitations

- TLS is not negotiated; connections are plaintext.
- The tool does not transcode. `--encoding` sets `client_encoding` on the dump
  connection and in the header; catalog strings are decoded as UTF-8.
- `--create` with a direct `pg_restore --dbname` connection is rejected; emit
  SQL and run it with `psql` instead.
- `--jobs` parallelizes directory dumps, directory restores and custom data
  blocks. Tar restores are sequential.
- Compression applies to custom archives only; tar and directory data files
  are uncompressed.
- Generated identifiers are always quoted, so `--quote-all-identifiers` only
  makes that intent explicit; fragments returned by the server's deparse
  functions are not rewritten. `--no-sync` is accepted but the writer never
  fsyncs output.
- `pg_dumpall` skips predefined `pg_` roles and tablespaces with no filesystem
  location, and its per-database `--clean` recreates databases rather than
  dropping individual objects except in the maintenance database.
- Extension members are not recreated separately: the extension is created and
  only extension configuration tables have their data dumped.
- Foreign servers and user mappings are dumped, but FDW-specific options are
  passed through as stored and may require the extension on restore.
- Subscriptions are emitted, including their stored connection string; they
  may connect to a remote server during restore.
- Column collations are not emitted in column definitions.
- ACL rendering is a simplified revoke-then-grant form rather than
  `pg_dump`'s exact privilege diff.
- A table's COPY payload is buffered by the client before it is streamed.
- Against Rusty PostgreSQL the catalog is read through its own subset of
  `pg_catalog`. Objects the server cannot create or describe, such as enum
  types, sequences with parameters, views without a stored definition,
  functions, policies, publications, foreign servers, collations, statistics
  and storage parameters, are skipped or dumped in reduced form. The
  end-to-end test records each skipped statement.
