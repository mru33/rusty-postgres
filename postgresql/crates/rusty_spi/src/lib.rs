//! Server programming interface bridge for Rusty PostgreSQL.
//!
//! This crate connects the PL/pgSQL interpreter in [`rusty_plpgsql`] to the
//! real SQL pipeline: [`SpiSession`] parses with [`rusty_sql`], analyzes and
//! plans with [`rusty_planner`], and runs the resulting plan with
//! [`rusty_exec`] over heap relations from [`rusty_heap`].
//!
//! * [`SpiSession`] implements [`rusty_plpgsql::Spi`] and adds savepoints,
//!   statement diagnostics and transaction control.
//! * [`FunctionCaller`] compiles a PL/pgSQL function and invokes it with
//!   arguments against a session.
//! * [`SpiBridgeError`] carries PostgreSQL SQLSTATE codes for every failure.
//!
//! # Example
//!
//! ```no_run
//! use rusty_spi::{FunctionCaller, SpiSession};
//! use rusty_types::datum::Datum;
//!
//! let mut caller = FunctionCaller::open("target/spi-example").unwrap();
//! caller
//!     .session_mut()
//!     .create_table("t", &[("id", rusty_types::oid::OID_INT4)])
//!     .unwrap();
//! let result = caller
//!     .call_source(
//!         "BEGIN INSERT INTO t VALUES ($1); RETURN 1; END",
//!         &[rusty_types::oid::OID_INT4],
//!         rusty_types::oid::OID_INT4,
//!         &[Datum::Int4(7)],
//!     )
//!     .unwrap();
//! assert_eq!(result.value, Datum::Int4(1));
//! ```

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod catalog_util;
mod cursors;
mod error;
mod function;
mod heap_store;
mod infer;
mod memory;
mod session;
mod state;

#[cfg(test)]
mod tests;

pub use cursors::Portal;
pub use error::SpiBridgeError;
pub use function::FunctionCaller;
pub use session::SpiSession;
pub use state::StatementState;
