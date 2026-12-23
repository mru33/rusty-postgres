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
//! ## Table access methods
//!
//! `rustycolumnar` is the default, per ADR-0003. Both access methods share the
//! same MVCC snapshot, transaction id and commit log: the heap uses
//! `rusty_heap`'s tuple visibility and the columnar table uses
//! `rusty_columnar`'s `scan_mvcc`/`insert_mvcc`/`update_mvcc`/`delete_mvcc`
//! entry points. `default_table_access_method = 'heap'` selects the heap. The
//! `CREATE TABLE` grammar has no `USING` clause, so that parameter is the only
//! selector.
//!
//! ## Current limits
//!
//! Catalog changes made by `CREATE TABLE`, `CREATE INDEX` and `DROP INDEX`
//! are not undone by `ROLLBACK`, and savepoints are rejected.
//! `COPY ... FROM STDIN` and `COPY ... TO STDOUT` support text and CSV.
//! B-tree indexes back ordinary and bitmap heap scans on both access methods;
//! index-only scans are rewritten to heap-fetching index scans because the
//! index adapter does not store covering payloads. `CREATE INDEX
//! CONCURRENTLY`, non-B-tree index methods, expression indexes and partial
//! indexes return `0A000`. Set operations, subqueries and window functions
//! also return `0A000`.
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
pub mod config;
pub mod dispatch;
mod engine;
pub mod error;
pub mod exec;
pub mod guc;
pub mod server;
mod session;
pub mod state;
pub mod version;

pub use config::{CliAction, CliError, Config, USAGE, parse_args};
pub use error::{DbError, Severity};
pub use guc::{GucError, GucMap, GucSource};
pub use server::{Server, ServerHandle, ShutdownHandle};
pub use state::SessionState;
