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
//! - [`server`] binds listeners and spawns one thread per connection.
//! - [`state`] holds per-session state.
//! - [`version`] centralizes version strings.
//!
//! ## Current limits
//!
//! The heap access method is the only one wired into the server.
//! `rusty_columnar` has no MVCC integration, so update/delete visibility
//! cannot be made correct with the current snapshot API; a request for
//! `rustycolumnar` through `default_table_access_method` is rejected with
//! `0A000`. The `CREATE TABLE` grammar has no `USING` clause, so the access
//! method is selected by that parameter.
//!
//! Catalog changes made by `CREATE TABLE` are not undone by `ROLLBACK` and
//! savepoints are rejected. `COPY ... FROM STDIN` and `COPY ... TO STDOUT`
//! support text and CSV. Index scans, set operations, subqueries and window
//! functions return `0A000`.
//!
//! ## Security posture
//!
//! Authentication is **trust**, restricted to local
//! connections: the Unix socket and loopback TCP. Non-loopback TCP connections
//! are refused because TLS is not implemented yet (see ADR-0006). Do not
//! expose this server to a network.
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
