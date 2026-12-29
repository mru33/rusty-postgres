//! # `rusty_server`
//!
//! The Rusty PostgreSQL server: listeners, sessions, the catalog-backed
//! storage engine and the query path.
//!
//! It listens on TCP and a Unix-domain socket, performs the PostgreSQL v3
//! startup handshake, and runs SQL through `parse -> analyze -> plan ->
//! execute`.
//!
//! ## Data directory
//!
//! With `-D <PGDATA>` the server opens a real cluster: it reads
//! `global/catalog.snapshot`, restores the catalog entries written by
//! `initdb`, opens the commit log, the WAL and a shared buffer pool, and keeps
//! one heap relation per table under `PGDATA/base/`. Sessions share the
//! engine, so they see committed rows and each other's in-progress
//! transactions through MVCC snapshots.
//!
//! Without `-D` the server runs in in-memory demo mode: constant expressions,
//! `SHOW`, `SET` and transaction status work, but table storage is not
//! available. This mode is meant for protocol demos and for trying the server
//! without creating a cluster.
//!
//! ## Layout
//!
//! - [`config`] parses the command line into a [`Config`] (a typed GUC map).
//! - [`guc`] implements the run-time parameter system used by `SHOW`/`SET`.
//! - [`error`] defines [`DbError`] and the SQLSTATE codes on the wire.
//! - [`exec`] evaluates constant expressions for the demo path.
//! - [`dispatch`] turns a parsed statement into a [`dispatch::QueryResult`].
//! - `engine` owns the catalog, heap relations and transaction table, and
//!   adapts them to `rusty_exec`'s table interfaces.
//! - `auth` parses host-based rules and runs the password exchanges.
//! - [`server`] binds listeners and spawns one thread per connection.
//! - [`state`] holds per-session state.
//! - [`version`] centralizes version strings.
//!
//! ## System catalogs
//!
//! The `pg_catalog` relations stored by `rusty_catalog` are registered as
//! ordinary queryable heap relations, so `FROM pg_class` resolves through the
//! implicit `pg_catalog` search-path entry. `CREATE TABLE`, `CREATE INDEX` and
//! `DROP INDEX` write or remove the matching `pg_class`, `pg_attribute` and
//! `pg_index` rows inside the statement's transaction, and reads in the same
//! transaction see them through the command-id rules. Direct `INSERT`,
//! `UPDATE` and `DELETE` on system catalogs are rejected with `42501`.
//!
//! A few columns that `psql` reads (such as `pg_attribute.atthasdef` and
//! `pg_database.datcollate`) are supplied as compatibility attributes by the
//! scan layer when the stored system relation definition does not carry them.
//!
//! ## Table access methods
//!
//! `rustycolumnar` is the default, per ADR-0003. Both access methods share the
//! same MVCC snapshot, transaction id and commit log: the heap uses
//! `rusty_heap`'s tuple visibility and the columnar table uses
//! `rusty_columnar`'s `scan_mvcc`/`insert_mvcc`/`update_mvcc`/`delete_mvcc`
//! entry points. `default_table_access_method = 'heap'` selects the heap for
//! new tables, and `CREATE TABLE ... USING heap` (or `USING rustycolumnar`)
//! overrides that default for one table.
//!
//! ## Utility statements
//!
//! `DROP TABLE` and `DROP INDEX` remove storage, indexes and catalog rows;
//! `IF EXISTS`, multiple names and `CASCADE`/`RESTRICT` are accepted. Other
//! `DROP` object kinds report their PostgreSQL SQLSTATE or `0A000` when the
//! object cannot be removed through the current catalog API.
//!
//! `ALTER TABLE` supports `ADD COLUMN`, `DROP COLUMN`, `RENAME COLUMN` and
//! `RENAME TO` (the actions `rusty_sql` parses). `CREATE TEMPORARY TABLE`
//! creates a normal relation tracked for removal when the session ends.
//! `TRUNCATE`, `ANALYZE`, `VACUUM` and `COMMENT ON` are wired to the storage and
//! catalog layers. `SET` accepts the usual parameter forms, including
//! `SET LOCAL`, `SET ROLE`, `SET SESSION AUTHORIZATION` and
//! `SET TRANSACTION ...`; `RESET name` / `RESET ALL` are handled by the
//! session. Custom dotted parameters are stored per session. Planner
//! `enable_*` toggles are accepted as no-ops. `GRANT`/`REVOKE` succeed as
//! no-ops because privileges are not enforced yet.
//!
//! ## Current limits
//!
//! Catalog changes made by DDL are not undone by `ROLLBACK`, and savepoints
//! are rejected. `COPY` supports text and CSV from/to `STDIN`/`STDOUT` and,
//! for superusers, server-side files (`COPY t FROM '/path'`). B-tree and GIN
//! indexes back ordinary and bitmap heap scans on both access methods;
//! index-only scans are rewritten to heap-fetching index scans because the
//! index adapter does not store covering payloads. GIN indexes support
//! `array_ops`, `jsonb_ops` and `text_ops` equality/containment/existence
//! operators. `CREATE INDEX CONCURRENTLY`, index methods other than btree,
//! hash and gin, expression indexes and partial indexes return `0A000`. Set
//! operations, subqueries and window functions
//! also return `0A000`. `CREATE FUNCTION`, `CREATE VIEW`, `CREATE DOMAIN`,
//! `CREATE ROLE` and `CREATE SCHEMA` return `0A000` because the
//! statement forms are not modeled by the server engine.
//!
//! ## Authentication and TLS
//!
//! The server reads a `pg_hba.conf`-style rule table (`PGDATA/pg_hba.conf`
//! unless `hba_file` names another path) and verifies SCRAM-SHA-256
//! credentials stored in the catalog snapshot. Without a rule table, Unix
//! sockets and loopback TCP default to `trust` and other addresses default to
//! `scram-sha-256`.
//!
//! With `ssl = on` an `SSLRequest` is answered with `'S'` and the connection
//! switches to TLS 1.3; otherwise the answer stays `'N'`. Non-loopback TCP
//! connections require TLS. When `ssl_cert_file` and `ssl_key_file` are set the
//! server presents that certificate; without them it uses an anonymous
//! identity, which encrypts the channel but does not authenticate the server.
//! Cleartext and MD5 are legacy methods available only through an explicit
//! policy; MD5 is insecure and should not be used.
//!
//! ## Example
//!
//! ```
//! use rusty_server::{Config, GucMap};
//!
//! let mut config = Config::new();
//! config.set("port", "6543").unwrap();
//! assert_eq!(config.port(), 6543);
//! assert_eq!(GucMap::canonical_name("TIME ZONE"), Some("timezone"));
//! ```

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod auth;
mod builtin_triggers;
mod catalog_extras;
pub mod config;
mod ddl;
pub mod dispatch;
mod engine;
pub mod error;
mod extension;
mod gin_support;
mod notifications;
pub mod exec;
pub mod guc;
pub mod server;
mod session;
mod srf_target;
mod stat_helpers;
pub mod state;
mod stats;
mod system_views;
mod user_functions;
pub(crate) mod xml_table_functions;
pub mod version;

pub use config::{CliAction, CliError, Config, USAGE, parse_args};
pub use error::{DbError, Severity};
pub use guc::{GucError, GucMap, GucSource};
pub use server::{Server, ServerHandle, ShutdownHandle};
pub use state::SessionState;
