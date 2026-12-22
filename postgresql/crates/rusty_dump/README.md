# rusty_dump

Logical backup and restore for Rusty PostgreSQL: `pg_dump`, `pg_restore` and
the library behind them.

The crate connects with `rusty_client`, opens a `REPEATABLE READ` transaction,
reads the catalog through SQL, copies table data inside the same snapshot and
renders either plain SQL or the Rusty custom archive. It is `std`-only, forbids
`unsafe` and has no third-party dependencies.

## Binaries

```text
pg_dump [OPTION]... [DBNAME]
pg_restore [OPTION]... [FILENAME]
```

`pg_dump` supports `--format=plain|custom`, `--schema-only`, `--data-only`,
`--table` (repeatable), `--inserts`, `--column-inserts`,
`--on-conflict-do-nothing`, `--no-owner`, `--no-acl`, `--clean`, `--if-exists`,
`--create`, `--encoding` and `--file`. Connection options are `-h`, `-p`,
`-U` and `-d`; `PGHOST`, `PGPORT`, `PGUSER`, `PGDATABASE` and `PGPASSWORD` fill
in defaults.

`pg_restore` supports `--list`, `--table`, `--schema-only`, `--data-only`,
`--clean`, `--if-exists`, `--no-owner`, `--no-acl`, `--create`, `--file` and
`--dbname`. With `--dbname` the archive is restored through a client
connection; otherwise SQL is written to the output. Plain SQL input is copied
through so it can be piped into `psql`.

```sh
pg_dump -d app -Fc -f app.dump
pg_restore -l app.dump
pg_restore -t users app.dump | psql -d app
pg_restore -d app app.dump
```

## Archive format

The custom archive is a header plus length-prefixed records:

```text
header:  "RUSTYDMP" (8 bytes), version u16 LE, reserved u16 LE
record:  tag u8, payload length u32 LE, payload, CRC32C(payload) u32 LE
```

Record tags are metadata (1), catalog entry (2), data block (3) and end (4).
Metadata carries the database name, encoding, session header, database owner,
ACL and comment. Entries carry
a kind, a name, an optional owning table, the create SQL and optional drop SQL.
Data blocks carry a table name, a `COPY` statement (or no statement for
`INSERT` data), a row count and the payload bytes. Every record is checksummed
with CRC32C, so corruption is detected record by record. `src/archive.rs`
documents the exact payload layouts.

## Library

```rust
use rusty_client::ClientOptions;
use rusty_dump::discover::Snapshot;
use rusty_dump::emit::{self, RenderOptions};

let client = rusty_client::Client::connect(
    ClientOptions::new("postgres").with_database("postgres"),
)?;
let mut snapshot = Snapshot::begin(client)?;
let catalog = snapshot.discover()?;
let mut data = Vec::new();
for relation in &catalog.relations {
    if let Some(table) = snapshot.copy_table(relation)? {
        data.push(table);
    }
}
snapshot.finish()?;

let options = RenderOptions::default();
let dump = emit::plan(&catalog, &data, &options);
let mut sql = Vec::new();
emit::write_plain(&mut sql, &dump, &options)?;
```

## Limitations

- TLS is not negotiated; the connection is plaintext.
- The tool does not transcode. `--encoding` sets `client_encoding` on the dump
  connection and in the header, so the server produces text in that encoding;
  catalog strings are still decoded as UTF-8.
- `--create` with a direct `pg_restore --dbname` connection is rejected;
  emit SQL and run it with `psql` instead.
- Column collations, table storage parameters, security labels, policies and
  publication membership are not dumped.
- Foreign tables are dumped as definitions and assume their foreign server
  already exists; servers and user mappings are not dumped.
- Materialized views are created `WITH NO DATA` and refreshed after the base
  table data, because `COPY FROM` rejects materialized views.
- ACL rendering is a simplified revoke-then-grant form rather than
  `pg_dump`'s exact privilege diff.
- A table dump reads each table into memory before writing it.
