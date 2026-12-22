//! PL/pgSQL for Rusty PostgreSQL.
//!
//! This crate compiles and runs PL/pgSQL function bodies. It contains:
//!
//! * a block parser for `[<<label>>] [DECLARE ...] BEGIN ... [EXCEPTION ...]
//!   END [label];` with nested blocks, declarations, aliases and exception
//!   handlers ([`PlpgsqlFunction::compile`]);
//! * an interpreter for assignments, SQL statements, `SELECT ... INTO`,
//!   `PERFORM`, `IF`, `CASE`, `LOOP`, `WHILE`, `FOR`, `FOREACH`, `EXIT`,
//!   `CONTINUE`, `RETURN`, `RAISE`, dynamic `EXECUTE`, `GET DIAGNOSTICS` and
//!   cursors;
//! * a [`Spi`] boundary that the interpreter uses to run SQL, with
//!   [`MemorySpi`] as a self-contained implementation for tests.
//!
//! # Example
//!
//! ```
//! use rusty_plpgsql::{MemorySpi, PlpgsqlFunction};
//! use rusty_types::datum::Datum;
//!
//! let source = "
//! DECLARE
//!     total int := 0;
//! BEGIN
//!     FOR i IN 1..3 LOOP
//!         total := total + i;
//!     END LOOP;
//!     RETURN total;
//! END";
//! let mut function = PlpgsqlFunction::compile(source, &[], 23).unwrap();
//! let mut spi = MemorySpi::new();
//! let result = function.call(&[], &mut spi).unwrap();
//! assert_eq!(result.value, Datum::Int4(6));
//! ```
//!
//! # Supported syntax
//!
//! Declarations may name SQL types, `%TYPE` and `%ROWTYPE` (resolved as a text
//! stub and a record respectively), `record`, `refcursor` and `ALIAS FOR`.
//! Exception handlers accept `WHEN OTHERS`, named conditions, `SQLSTATE`
//! codes and `OR`-combined condition lists. Nested PL/pgSQL calls go through a
//! [`FunctionResolver`]: [`PlpgsqlFunction::call`] installs a no-op resolver,
//! while [`PlpgsqlFunction::call_with_resolver`] and
//! [`PlpgsqlFunction::call_with_resolver_dyn`] accept a schema-backed one.
//! Unsupported constructs: subqueries in expressions, array slicing
//! assignment, `FOREACH ... SLICE`, and `OPEN cursor(arguments)`.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod ast;
mod error;
mod eval;
mod exec;
mod memory_spi;
mod parser;
mod resolver;
mod spi;
mod types;
mod value;

pub use error::{PlpgsqlError, Result, sqlstate};
pub use exec::{
    CallResult, DEFAULT_MAX_DEPTH, DEFAULT_MAX_ITERATIONS, Notice, NoticeLevel, ParamDef,
    ParamMode, PlpgsqlFunction,
};
pub use memory_spi::MemorySpi;
pub use resolver::{FunctionResolver, FunctionSignature};
pub use spi::{Spi, SpiError, SpiPlan, SpiResult, SpiSavepoint};
