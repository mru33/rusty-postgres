//! # `rusty_server`
//!
//! The Rusty PostgreSQL server. This crate is the composition root for the
//! Phase 1 "walking skeleton": it listens on TCP and a Unix-domain socket,
//! performs the PostgreSQL v3 startup handshake, and answers a deliberately
//! tiny SQL surface (enough for a real `psql` to connect and run `SELECT 1`).
//!
//! ## Layout
//!
//! - [`config`] parses the command line into a [`Config`] (a typed GUC map).
//! - [`guc`] implements the run-time parameter system used by `SHOW`/`SET`.
//! - [`error`] defines [`DbError`] and the SQLSTATE codes on the wire.
//! - [`exec`] evaluates constant expressions.
//! - [`dispatch`] turns a parsed statement into a [`dispatch::QueryResult`].
//! - [`server`] binds listeners and spawns one thread per connection.
//! - [`state`] holds per-session state.
//! - [`version`] centralizes version strings.
//!
//! ## Security posture
//!
//! Authentication in this phase is **trust**, restricted to local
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
