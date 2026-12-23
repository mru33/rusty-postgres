# Server, protocol and clients

This chapter documents the server and its clients: `rusty_server` (listeners,
sessions, GUCs, authentication, the catalog-backed engine), `rusty_pgwire`
(the PostgreSQL v3 wire codec), `rusty_client` (the Rust client) and
`rusty_psql` (the psql-style front end).

All four crates are safe Rust; the server and protocol crates declare
`#![forbid(unsafe_code)]` and `#![deny(missing_docs)]`.

## 1. Server lifecycle

Entry point: `rusty_server/src/bin/postgres.rs:run` maps `--help`/`-V` to help
or version, otherwise calls `serve(config)`.

`Server::start` (`rusty_server/src/server.rs`):

1. creates the data directory if needed;
2. opens `Engine::open(directory)` when `data_directory` is set;
3. loads HBA rules and the TLS identity;
4. binds one `TcpListener` per `listen_addresses` entry (`localhost` →
   127.0.0.1, `*`/`all` → 0.0.0.0).

TCP listeners are non-blocking, each with a thread running `accept_tcp`. The
first bound address supplies the port used for the Unix socket name.

On Unix, `bind_unix` creates `.s.PGSQL.<port>` in the first
`unix_socket_directories` entry, removes a stale socket only after a connect
probe fails, sets permissions `0o700`, and spawns `accept_unix`. A bind
failure is logged and ignored.

Accept loops poll an `AtomicBool` shutdown flag and sleep
`POLL_INTERVAL` (20 ms) on `WouldBlock`.

Each connection is a detached OS thread: `spawn_connection` calls
`session::run(stream, info, state)` and logs errors to stderr. This is the
thread-per-connection model.

Shutdown: `ServerHandle::shutdown` sets the flag; `ServerHandle::wait` joins
accept threads and removes the Unix socket, but not connection threads.
`Drop` requests shutdown.

There is **no signal handler**. `rusty_server/src/bin/postgres.rs:
spawn_stdin_watcher` reads stdin and shuts down gracefully on `quit`, `q` or
`shutdown`; Ctrl-C/SIGTERM keep their default disposition.

Per-connection startup: `startup_phase` (SSL/GSSENC/Cancel) → parameter checks
→ HBA/auth → `ParameterStatus` set → `BackendKeyData` → `ReadyForQuery`
(`rusty_server/src/session.rs:run`).

## 2. GUC system

Definitions live in `GUC_DEFINITIONS`, a static list of **41** parameters
(`rusty_server/src/guc.rs`), looked up by canonical name.

```
GucKind    Bool | Integer | Real | Enum(&[&str]) | String
GucContext Internal | Postmaster | Sighup | Backend | Superuser | User
GucSource  Default | ConfigurationFile | CommandLine | Startup | Session
GucMap     BTreeMap<&'static str, GucEntry> with get/source/set/reset/settings
```

Name canonicalization is case-insensitive and maps multi-word aliases such as
`TIME ZONE` → `timezone`, `DateStyle` → `datestyle` and
`standard conforming strings` → `standard_conforming_strings`.

Permission model (`can_set`): `Internal` is never settable; `Postmaster` only
from `CommandLine`; `Sighup`, `Backend`, `Superuser` and `User` are always
settable.

Validation (`validate`):

- booleans accept `on/true/yes/1/t/y` and `off/false/no/0/f/n`, normalized to
  `on`/`off`;
- integers parse as `i64`, with `port` restricted to `0..=65535` and
  `max_connections >= 1`;
- enums compare after folding `-`, `_` and spaces;
- `client_encoding`/`server_encoding` accept `utf8`/`unicode` as `UTF8`.

`GucError::{Unknown, ReadOnly, InvalidValue}` map to SQLSTATE `42704`,
`55P02`, `22023`.

Settings (defaults): `application_name` (""), `client_encoding` (UTF8),
`data_directory` (""), `datestyle` (ISO, MDY), `default_table_access_method`
(rustycolumnar), `default_transaction_isolation` (read committed), `hba_file`
(""), `integer_datetimes` (on), `intervalstyle` (postgres), `is_superuser`
(on), `listen_addresses` (127.0.0.1), `log_connections` (on), `log_statement`
(all), `max_connections` (100), `port` (5432), `search_path`
(`"$user", public`), `server_encoding` (UTF8), `server_version` (18.0),
`server_version_num` (180000), `session_authorization` (""), `ssl` (off),
`ssl_cert_file`/`ssl_key_file` (""), `standard_conforming_strings` (on),
`timezone` (UTC), `transaction_isolation` (read committed),
`client_min_messages` (notice), `enable_{bitmapscan,hashagg,hashjoin,
indexscan,material,mergejoin,nestloop,seqscan,sort}` (on), `extra_float_digits`
(1), `statement_timeout` (0), `synchronous_commit` (on),
`unix_socket_directories` (`/tmp` on Unix, `""` elsewhere),
`vectorized_batch_size` (1024).

This is a small subset of PostgreSQL's several hundred settings. Several are
accepted but never consulted, for example `max_connections`, `statement_timeout`,
`client_min_messages`, `synchronous_commit`, `extra_float_digits` and the
`enable_*` toggles. `SHOW`/`SHOW ALL` and `SET` are implemented in
`rusty_server/src/dispatch.rs`; `SET ... FROM CURRENT` is rejected,
`SET x TO DEFAULT` resets, and `RESET` is handled before parsing in
`rusty_server/src/session.rs:parse_reset`.

## 3. Authentication and TLS

`AuthMethod::{Trust, ScramSha256, Password, Md5}`
(`rusty_server/src/auth.rs`).

HBA format (`parse_hba`), one rule per line, `#` starts a comment,
whitespace-separated fields:

```
local       DATABASE USER METHOD
host|hostssl|hostnossl DATABASE USER ADDRESS METHOD
```

Addresses are `all`, `samehost` (loopback) or a CIDR/IP (`Cidr::parse`,
IPv4 and IPv6; families never mix). Matching is first-match-wins in file
order and checks connection kind (`hostssl` requires TLS, `hostnossl`
forbids it), database, user (`all`, `sameuser` or exact) and address
(`AuthConfig::method`).

With no rules: `trust` for Unix sockets and loopback TCP, `scram-sha-256`
otherwise. The HBA path is `hba_file` or `PGDATA/pg_hba.conf`.

Authentication exchanges:

- **SCRAM-SHA-256**: the server advertises only `SCRAM-SHA-256` (no channel
  binding). The verifier comes from the catalog snapshot, or a dummy verifier
  (`"invalid-password"`, salt `b"rusty-dummy-salt"`, 4096 iterations) for
  unknown users so timing and messages do not reveal existence; unknown users
  still fail with `28P01`. The nonce is 18 random bytes in base64. The exchange
  uses `ScramServer` from `rusty_crypto`.
- **Cleartext password**: the server asks with
  `authentication_cleartext_password`, then verifies the supplied password
  against the stored SCRAM verifier by recomputing keys and comparing
  `stored_key` in constant time.
- **MD5**: a legacy 4-byte-salt challenge against a stored `md5` + 32 hex
  verifier, compared in constant time. It is documented as insecure.

`authenticate` sends only the challenge; `AuthenticationOk` follows in
`session::run`.

TLS: `startup_phase` answers `SSLRequest` with `b"S"` when the `ssl` GUC is
`on`, then runs `TlsAcceptor::accept(transport, &identity)`; otherwise it
answers `b"N"`. `GSSENCRequest` is declined with `b"N"`. `load_tls_identity`
uses `ServerIdentity::Anonymous` when no certificate or key is configured,
`CertificateKey::from_pem` when both are set, and errors when only one is.
Non-loopback TCP without TLS is refused before authentication with `28000`.

Channel binding (`SCRAM-SHA-256-PLUS`) is not implemented.

## 4. Session state machine

`SessionState { gucs, tx_status, user, database, backend_pid, secret_key }`
(`rusty_server/src/state.rs`); `mark_failed` moves `InTransaction` to
`FailedTransaction`.

Startup parameters: `user` is required (else `28000`), `database` defaults to
the user, `replication` other than `false` is a fatal `0A000`, `options` is
logged and ignored, `client_encoding`/`application_name` are applied, and
`session_authorization` is set to the user.

`ParameterStatus` values are emitted in PostgreSQL order: server_version,
server_encoding, client_encoding, DateStyle, TimeZone, integer_datetimes,
standard_conforming_strings, intervalstyle, is_superuser,
session_authorization, application_name.

`BackendKeyData`: `next_backend_key` builds a pid from a base plus a counter,
masked with `0x3fff_ffff` and forced ≥ 1; the secret comes from
`generate_secret` (a hash of pid, clock and `RandomState`), explicitly
documented as **not cryptographic** (`rusty_server/src/server.rs`). The
standalone pgwire helper `BackendKeyData::generate` (`rusty_pgwire/src/cancel.rs`)
reads `/dev/urandom`.

### 4.1 Simple query

`handle_query` special-cases `REINDEX`, unsupported `CREATE` forms and `RESET`
before parsing, then:

```
parse_sql -> drop Empty -> (nothing left? EmptyQueryResponse)
           -> execute statements in order, stop at first error
           -> ReadyForQuery(tx_status)
```

### 4.2 Extended protocol

- `Parse` stores `PreparedStatement { statement, parameter_types, fields }`;
  duplicate named statements are `42P05`, multi-command strings `42601`.
- `Bind` decodes the payload and creates a `Portal`; any non-empty parameter
  list or non-zero parameter/result format is `0A000`.
- `Describe` returns `ParameterDescription` plus `RowDescription`/`NoData` for
  a statement, or `RowDescription`/`NoData` for a portal.
- `Execute` materializes the whole result on the first call and honours
  `max_rows` with `PortalSuspended`.
- `Close` removes a statement or portal and sends `CloseComplete`; `Sync`
  sends `ReadyForQuery`; `Flush` is a no-op.

After an extended-protocol error, all messages are ignored except `Sync`
(which clears the error and sends `ReadyForQuery`) and `Terminate`.

### 4.3 COPY and cancellation

COPY is available in simple query only. `start_copy` handles `FROM STDIN` and
`TO STDOUT`; `CopyInState` accumulates `CopyData` until `CopyDone` (then
`engine.copy_from`) or `CopyFail` (`57014`); any other message during COPY is a
protocol violation.

The server parses `CancelRequest` but ignores it, logging “cancellation is not
implemented” (`startup_phase`). The server never emits `NoticeResponse`, only
`ErrorResponse`.

### 4.4 Transactions

`BEGIN` starts a block, `COMMIT` commits (using the `ROLLBACK` tag if the
block had failed), `ROLLBACK` aborts, and `SAVEPOINT`/`RELEASE`/`ROLLBACK TO`
return `0A000`. In a failed block, statements other than COMMIT/ROLLBACK
return `25P02`.

## 5. Engine and dispatch

SQL path:

```
parse_sql (rusty_sql)
  -> Session::execute_statement
  -> Engine::execute            (engine-backed statements)
  -> EngineInner::run_context
  -> EngineInner::run
  -> plan (analyze + Planner::with_indexes)
  -> execute_plan
  -> run_executor (rusty_exec::Executor)
```

Statements that bypass the engine (`rusty_server/src/dispatch.rs`): `SELECT`
with only constant expressions, `SHOW`, `SET`, transaction control and empty
statements. `needs_engine`/`engine_describes`/`select_needs_engine` decide the
split.

The engine is **one thread** owning `EngineInner` (catalog, relations, indexes,
CLOG, next xid, active set, temp maps, WAL, buffer pool), reached through
`std::sync::mpsc` with `Request` variants `Open`, `Commit`, `Rollback`,
`Describe`, `CopyColumns`, `CopyFrom`, `CopyTo`, `Execute`, `Reindex`,
`DropTemporary` (`rusty_server/src/engine.rs`). Every statement from every
session is serialized through this channel.

Transactions: `TxnContext { open, explicit, xid, snapshot, repeatable_read,
command_id, backend_pid }`. An xid is assigned on the first write (CLOG
`InProgress`); snapshots are per statement in READ COMMITTED and kept for
REPEATABLE READ; commit/abort write CLOG status and persist `next_xid`.
Implicit transactions wrap each engine statement; explicit ones stay open.

DDL:

- `CREATE TABLE` allocates an OID, writes `pg_class`/`pg_attribute` rows,
  creates heap or columnar storage, persists metadata, registers temporary
  relations per session.
- `ALTER TABLE` supports ADD/DROP/RENAME COLUMN and RENAME TO.
- `DROP TABLE`/`DROP INDEX` remove storage, indexes and catalog rows.
- `TRUNCATE`, `ANALYZE`, `VACUUM` and `COMMENT ON` are wired to storage and
  catalog.
- Direct DML on system catalogs is refused with `42501`.

Index DDL: `create_index` rejects `CONCURRENTLY`, partial indexes, non-B-tree
methods and expression indexes, builds a `BTreeIndex`, fills it from visible
rows, enforces uniqueness, and writes `pg_class`/`pg_index`/`pg_attribute`
rows.

Stored routines are **not wired into the server**: `CREATE FUNCTION` is
rejected with `0A000`, and `rusty_server` does not depend on `rusty_plpgsql`.
PL/pgSQL and SPI live in a separate crate (`rusty_plpgsql`, including an
in-memory SPI for tests and embedding).

## 6. pgwire framing

Startup packets have no tag byte: `i32` length (including itself) plus a code
(`rusty_pgwire/src/startup.rs`).

```
PROTOCOL_VERSION_3_0 = 196608
SSL_REQUEST_CODE    = 80877103
CANCEL_REQUEST_CODE = 80877102
GSSENC_REQUEST_CODE = 80877104
MAX_STARTUP_LEN     = 10_000
```

Lengths below 8 are rejected. A `CancelRequest` payload must be exactly 8
bytes, trailing bytes after `SSLRequest`/`GSSENCRequest` are rejected, and
parameters must be NUL-terminated UTF-8 key/value pairs.

Frontend messages are a tag byte plus `i32` length, with
`DEFAULT_MAX_MESSAGE_LEN = 16 MiB`; length below 4 is rejected and lengths are
checked before allocation (`rusty_pgwire/src/frontend.rs`).

Decoded frontend tags:

```
Q Query        X Terminate    P Parse        F FunctionCall
B Bind         D Describe     E Execute      S Sync
H Flush        C Close        d CopyData     c CopyDone
f CopyFail     p password/SASL (mode-dependent)
unknown tags are preserved as Unknown { tag, payload }
```

Backend builders (`rusty_pgwire/src/backend.rs`): `authentication_ok`,
`authentication_cleartext_password`, `authentication_md5_password`,
`authentication_sasl`, `authentication_sasl_continue`,
`authentication_sasl_final`, `parameter_status`, `backend_key_data`,
`ready_for_query`, `row_description`, `data_row`, `command_complete`,
`error_response`, `notice_response`, `empty_query_response`, `parse_complete`,
`bind_complete`, `close_complete`, `no_data`, `portal_suspended`,
`parameter_description`, `copy_in_response`, `copy_out_response`,
`copy_both_response`, `copy_data`, `copy_done`.

`TransactionStatus` bytes are `I` (idle), `T` (in transaction), `E` (failed);
`CopyFormat` is 0 (text) or 1 (binary).

Error/notice fields (`ErrorFields`): `S` severity, `C` code, `M` message,
`D` detail, `H` hint, `P` position, `W` where, `s` schema, `t` table,
`c` column, `d` type, `n` constraint, terminated by a zero byte.

Value formats (`rusty_pgwire/src/value.rs`): text encoding uses `Datum`'s
`Display`; text decoding dispatches on OID. Binary codecs cover
bool/int2/int4/int8/float4/float8/text/bytea/numeric/date/time/timestamp/
timestamptz/interval/uuid and arrays. `MAX_ARRAY_DIMENSIONS = 32`,
`MAX_VALUE_NESTING = 32`. Binary numeric uses PostgreSQL's base-10000 digit
groups.

COPY helpers (`rusty_pgwire/src/copy.rs`): `CopyWriter` with a 64 KiB buffer,
`CopyReader`, `CopyRowReader` (text/CSV), `CopyBinaryReader`;
`COPY_BINARY_SIGNATURE = b"PGCOPY\n\xff\r\n\0"`, `COPY_BINARY_FLAG_OIDS =
0x0001_0000`.

Fastpath messages: `FunctionCall` (`F`) and `FunctionCallResponse` (`V`)
(`rusty_pgwire/src/function.rs`). `util::frame` caps payloads at `i32::MAX - 4`.

C strings: on encode the crate truncates at the first NUL (a documented lossy
policy); on decode it requires proper termination and valid UTF-8, rejecting
malformed input rather than repairing it (`rusty_pgwire/src/lib.rs`).

## 7. rusty_client

`Client::connect` (`rusty_client/src/client.rs`) resolves a `.pgpass` password
when none is set, builds a `Target`, connects, negotiates TLS, runs startup and
auth, then clears the connect timeout.

Transports are `Transport::{Plain, Tls}` over `Connection::{Tcp, Unix}`; a
host starting with `/` selects a Unix socket.

TLS modes (`rusty_client/src/options.rs`): `Disable` never sends
`SSLRequest`; `Prefer` falls back on `'N'`; `Require`, `VerifyCa` and
`VerifyFull` fail on `'N'`; the verify modes require `sslrootcert`; without a
CA bundle an anonymous TLS identity is used.

Startup sends `user`, `database` (defaulting to user), and optional
`application_name` and `replication`. Auth handles `AuthenticationOk`,
cleartext, MD5, and SASL (`ScramClient`), rejecting other methods.
`BackendKeyData` becomes a `CancelToken`.

Query API: `simple_query`, `execute`, `execute_typed`, `prepare`,
`execute_prepared`, `execute_prepared_typed`, `bind_portal`, `execute_portal`,
`close_prepared`, `close_portal`, `function_call`, `copy_in`, `copy_in_stream`,
`copy_out`, `copy_out_stream`, `copy_in_binary`, `copy_out_binary`, pipeline
mode (`enter_pipeline`, `send`, `sync`, `read_results`), `flush`, `cancel`,
`poll_notifications`, `notices`, `set_notice_handler`, `close`.

The backend decoder enforces `MAX_BACKEND_MESSAGE_LEN = 1 GiB`
(`rusty_client/src/protocol.rs`).

Pooling (`rusty_client/src/pool.rs:Pool`): bounded by `max_size` (0 means 1),
defaults of 300 s idle timeout, 30 s health-check age and 30 s acquire timeout;
stale connections are probed with `SELECT 1`; `PooledClient::drop` rolls back a
non-idle transaction before reuse.

Transactions: `Client::transaction` returns a guard that rolls back on drop;
`with_transaction` commits on success.

COPY helpers: `encode_copy_text`, `decode_copy_text`, `encode_copy_csv`,
`decode_copy_csv`, `encode_binary_copy`, `decode_binary_copy`,
`BINARY_COPY_SIGNATURE`, `CopyOptions::to_sql_clause`.

Replication (`rusty_client/src/replication.rs`): `ReplicationClient` speaks the
walsender protocol -- `IDENTIFY_SYSTEM`, `CREATE_REPLICATION_SLOT` (physical or
logical), `START_REPLICATION` (physical or logical), `TIMELINE_HISTORY`,
`StandbyStatusUpdate` (`r` message) and `CopyBoth` streaming
(`stream_until`) -- with `Lsn`, `IdentifySystem`, `ReplicationSlot` and
`ReplicationMessage::{XLogData, KeepAlive, Message, Other}`.

Type decoding: `Value::{Null, Text, Binary}` and `BinaryValue` for
bool/int2/int4/int8/float4/float8/bytea/text/date/time/timestamp/interval, with
unknown OIDs preserved; `QueryResult::typed_rows` decodes rows with column
metadata.

Config sources (`rusty_client/src/config.rs`): URL DSN, keyword/value DSN with
`PG*` environment, environment only, service files, and `.pgpass`
(group/world-readable files are ignored on Unix).

Auth crypto is implemented in-crate (MD5, SHA-256, HMAC-SHA-256,
PBKDF2-HMAC-SHA-256, base64, SCRAM-SHA-256). SCRAM rejects iteration counts
above `MAX_ITERATIONS = 1_000_000` and uses the GS2 header `n,,`.

`ClientError` variants: `Io`, `Auth`, `Db { severity, code, message, detail,
hint }`, `Protocol`, `Timeout`, `Unsupported`, `Tls`.

## 8. rusty_psql

CLI (`rusty_psql/src/cli.rs`): `-h/--host`, `-p/--port`, `-U/--username`,
`-d/--dbname`, `-c/--command`, `-f/--file`, `-W/--password`, `-v/--variable`,
`-X/--no-psqlrc`, `-A/--no-align`, `--csv`, `-t/--tuples-only`, `-q/--quiet`,
`-e/--no-readline`, `-P/--pset`, `--help`, `--version`. Short options cluster
and accept attached values (`-Atq`, `-p5433`). `resolve_connection` fills
`PGHOST/PGPORT/PGUSER/PGDATABASE/PGPASSWORD` (defaults 127.0.0.1:5432, user
`postgres`, database = user); `-W` discards `PGPASSWORD`.

Meta-commands (`rusty_psql/src/meta.rs`): `\q`, `\l[+]`, `\d`, `\d[t|i|s|v|m][+]`
with optional `S`, `\dn`, `\du`, `\df`, `\dx`, `\dp`, `\z`, `\dd`, `\dT`, `\c`,
`\conninfo`, `\encoding`, `\pset`, `\x`, `\timing`, `\echo`, `\qecho`, `\set`,
`\unset`, `\reset`, `\i`, `\ir`, `\o`, `\g`, `\gx`, `\gset`, `\gexec`, `\gdesc`,
`\watch`, `\copy`, `\e`, `\ef`, `\ev`, `\if`/`\elif`/`\else`/`\endif`,
`\password`, `\?`, `\h`, `\lo_list`, `\lo_import`, `\lo_export`, `\lo_unlink`.

Catalog commands are translated to SQL in `rusty_psql/src/catalog.rs`; `\d`
runs an existence check first and prints “Did not find any relation.” when
empty. Patterns are filtered client-side (`rusty_psql/src/pattern.rs`):
substring, `*`/`?` wildcards, or a leading `~` for a small regex dialect.

Formatting (`rusty_psql/src/format.rs`):
`OutputFormat::{Aligned, Unaligned, Csv, Expanded}`;
`PrintSettings { format, tuples_only, quiet, pager, null, footer, border,
title }`; aligned borders 0/1/2; CSV never prints the row-count footer; timing
is `Time: N.NNN ms`.

Variables (`rusty_psql/src/variables.rs:substitute`): `:name`, `:'name'` (SQL
literal), `:"name"` (identifier), `:{?name}` (TRUE/FALSE). Substitution is
skipped inside quotes and around `::`; undefined references are left as
written.

Conditional (`rusty_psql/src/conditional.rs`): a stack with `MAX_NESTING = 100`;
values true/false, t/f, yes/no, on/off, 1/0 are accepted, empty is false.

Completion (`completion.rs`): static meta-command and keyword lists plus
catalog-derived relation and column names from `pg_catalog.pg_class`/
`pg_attribute`, cached per statement.

History (`history.rs`): `DEFAULT_HISTORY_MAX = 500`, path from `PSQL_HISTORY`
or `$HOME/.psql_history`, loaded at startup and saved on `Session` drop.

Pager (`pager.rs`): `PagerMode::{Off, On, Always}`; skips redirected output;
command from `PSQL_PAGER`, then `PAGER`, then `more`; runs via `sh -c` or
`cmd /C`.

Splitting (`split.rs:StatementSplitter`) tracks normal text, single quotes,
`E'...'`, double quotes, dollar-quoted bodies, line comments and nested block
comments, returning statements verbatim including `;`.

Password prompt (`password.rs`): `stty -echo`/`echo` around the read, with a
warning when echo cannot be disabled. Prompt (`prompt.rs`): `dbname=# ` /
`dbname=> ` and continuation `dbname-# ` / `dbname-> `. Editor (`edit.rs`):
`PSQL_EDITOR`, `EDITOR`, `VISUAL`, then `vi`. `\watch` interrupt detection uses
`stty -icanon -isig -echo min 0 time 0`; Ctrl-C or `q`/`Q` stops it.

Line editing (`lineedit.rs`) is a pure Emacs-style editor (movement,
kill/yank, transpose, undo, history navigation, incremental reverse search,
Tab completion) driven by `terminal.rs:SttyTerminal` (raw mode via `stty`,
restored on drop).

## 9. Error taxonomy

- `rusty_server`: `DbError { severity, code, message, detail, hint, position }`
  with `Severity::{Error, Fatal}`; SQLSTATE constants in
  `rusty_server/src/error.rs` (`0A000`, `08P01`, `08000`, `22P02`, `22023`,
  `22003`, `22012`, `42601`, `42703`, `42704`, `42883`, `28000`, `3D000`,
  `3F000`, `42P05`, `26000`, `34000`, `25P02`, `55P02`, `53400`, `XX000`), plus
  inline codes `23505`, `42501`, `42P01`, `42701`, `54000`, `28P01`, `57014`,
  `22021`.
- `rusty_pgwire`: `PgWireError::{Io, Protocol(&'static str), TooLarge{len,max},
  InvalidUtf8}`; structured `PgError`/`ErrorSeverity`.
- `rusty_client`: `ClientError::{Io, Auth, Db{..}, Protocol, Timeout,
  Unsupported, Tls}`.
- `rusty_psql`: rendering helpers in `rusty_psql/src/error.rs`, plus `CliError`
  and `ConditionalError`.

## 10. Security properties

- SCRAM verifiers are stored, never cleartext passwords; unknown users get a
  dummy verifier to avoid enumeration; comparisons are constant-time.
- Non-loopback TCP requires TLS; without a certificate the channel is
  encrypted but the server is unauthenticated (anonymous identity).
- Every length prefix is bounded before allocation (`MAX_STARTUP_LEN`,
  16 MiB frontend messages, 1 GiB backend messages, 32 array dimensions, 32
  value nesting levels, 64 KiB COPY buffer) and allocations use
  `try_reserve_exact`.
- `.pgpass` files readable by group or others are ignored.
- Direct DML on system catalogs is refused.
- MD5 is legacy and documented as insecure; there is no channel binding.
- Secrets: `rusty_crypto` provides best-effort `zeroize` (used for AEAD keys)
  and `rusty_mem` contexts can zeroize on drop, but `read_password` returns a
  plain `String` and `ClientOptions::password` stores a plain `String` with no
  explicit zeroization in these crates.
- The `BackendKeyData` secret in `rusty_server` is explicitly non-cryptographic;
  the pgwire helper's version reads `/dev/urandom`.

## 11. Complexity notes

- All engine work is serialized through one thread and a channel, so
  concurrent sessions queue on every statement; each request round-trips a
  cloned `TxnContext` (`rusty_server/src/engine.rs:engine_loop`).
- Row modification locates the target tuple by scanning the whole relation and
  comparing values (`find_heap_tid`, `find_columnar_row_id`): O(n) per modified
  row.
- Columnar inserts/updates flush and rescan the whole table to recover the new
  `RowId` (`flush_and_locate_columnar`, `locate_copy_row`), making bulk
  `COPY`/`INSERT` quadratic in row count.
- Index lookups scan the in-memory `Vec<IndexRow>` linearly; unique checks are
  linear per index (`IndexStorage::rows`, `check_unique`).
- Snapshots copy the full in-progress xid set; `Vec`-backed relation scans
  materialize whole tables before the executor sees a batch.
- A portal result is fully materialized at first `Execute`, so `max_rows`
  limits transmission, not execution or memory.
- Protocol decoders are O(payload) with bounds checks and no allocation before
  length validation; COPY parsing buffers at most one bounded row.

## 12. Known gaps

- **Cancellation is ignored by the server** (`CancelRequest` is parsed and
  dropped, `rusty_server/src/session.rs:startup_phase`), although the client
  can send it (`rusty_client/src/client.rs:Client::cancel`).
- **No SIGINT/SIGTERM handler**; graceful stop only via the handle or stdin
  `quit` (`rusty_server/src/server.rs`, `rusty_server/src/bin/postgres.rs`).
- **Fastpath `FunctionCall` is rejected with `0A000`**
  (`rusty_server/src/session.rs:handle`).
- **Bind rejects query parameters and binary formats with `0A000`**
  (`rusty_server/src/session.rs:do_bind`).
- **Savepoints return `0A000`**
  (`rusty_server/src/session.rs:execute_transaction`).
- **`CREATE FUNCTION|VIEW|DOMAIN|TYPE|ROLE|SCHEMA` return `0A000`**
  (`rusty_server/src/session.rs:unsupported_create`,
  `rusty_server/src/lib.rs`).
- **`REINDEX CONCURRENTLY`, `CREATE INDEX CONCURRENTLY`, partial, non-B-tree
  and expression indexes are rejected** (`rusty_server/src/session.rs:
  parse_reindex`, `rusty_server/src/engine.rs:create_index`).
- **Index-only scans are rewritten to heap-fetching scans** because
  `ServerIndexProvider::index_only_fetch` returns `Ok(None)`
  (`rusty_server/src/engine.rs:rewrite_index_only`).
- **COPY is text/CSV, table targets only, simple query only**; the
  `CopyInResponse` always declares text format
  (`rusty_server/src/session.rs:start_copy`,
  `rusty_server/src/engine.rs:copy_options`).
- **DDL is not undone by `ROLLBACK`**; catalog writes are immediate
  (`rusty_server/src/lib.rs`, `rusty_server/src/engine.rs:commit`).
- **PL/pgSQL and SPI are unreachable from the server**
  (`rusty_server/Cargo.toml`, `rusty_server/src/session.rs`).
- **`keepalive` is carried but never applied to the socket**, and the client
  certificate/key are validated but not sent (`rusty_client/src/options.rs`,
  `rusty_client/src/client.rs`).
- **Channel binding is unimplemented**
  (`rusty_client/src/crypto/scram.rs` docs).
- **`\ef`, `\ev`, `\password` and `\lo_*` are reported unsupported**;
  `\h` prints “No help available” (`rusty_psql/src/session.rs:handle_meta`).
- **Documentation drift**: `rusty_psql/src/lib.rs` claims no line editing or
  history recall while `lineedit.rs` implements both; `rusty_server/src/
  session.rs` module docs still describe trust-only authentication while
  `auth.rs` implements HBA/SCRAM.
