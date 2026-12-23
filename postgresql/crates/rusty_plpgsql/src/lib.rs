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
//!
//! Bodies can be compiled as functions or procedures ([`RoutineKind`]).
//! Procedures accept `CALL`, may run `COMMIT`/`ROLLBACK` through the SPI, and
//! return `OUT`/`INOUT` parameters as a result row. Subquery expressions are
//! executed through the [`Spi`] layer, `FOREACH ... SLICE` walks nested
//! arrays, bound cursors accept `OPEN cursor(args)`, and `ASSERT` raises
//! `P0004`. Polymorphic `anyelement`/`anyarray` parameters bind to the actual
//! argument types ([`OID_ANYELEMENT`], [`OID_ANYARRAY`]).
//!
//! Trigger functions are compiled with [`PlpgsqlFunction::compile_trigger`]
//! and run with [`PlpgsqlFunction::call_trigger`], which installs `TG_NAME`,
//! `TG_WHEN`, `TG_LEVEL`, `TG_OP`, `TG_RELID`, `TG_TABLE_NAME`,
//! `TG_TABLE_SCHEMA`, `TG_ARGV`, and assignable `NEW`/`OLD` records from a
//! [`TriggerContext`]. The trigger's `WHEN` clause is evaluated by the server
//! before the function runs and is not visible here. `GET STACKED
//! DIAGNOSTICS` reads the active exception's fields, and exception conditions
//! match exact SQLSTATE codes, SQLSTATE class prefixes, or the named
//! conditions listed by [`condition_sqlstate`].
//!
//! Package-qualified routine names such as `pkg.f(...)` are passed to the
//! [`FunctionResolver`] unchanged; `CREATE PACKAGE` DDL itself belongs to the
//! server's SQL layer, not to this crate.
//!
//! Unsupported constructs: array-slicing assignment, `ARRAY(SELECT ...)`, and
//! field access on arbitrary expressions.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

/// Pseudo type OID for `anyelement` (`pg_type.oid` 2283).
pub const OID_ANYELEMENT: u32 = 2283;

/// Pseudo type OID for `anyarray` (`pg_type.oid` 2277).
pub const OID_ANYARRAY: u32 = 2277;

mod analysis;
mod ast;
mod error;
mod eval;
mod exec;
mod memory_spi;
mod parser;
mod resolver;
mod spi;
mod trigger;
mod types;
mod value;

pub use analysis::{AnalysisLevel, AnalysisMessage, PlpgsqlAnalysis};
pub use error::{ErrorFields, PlpgsqlError, Result, condition_sqlstate, sqlstate};
pub use exec::{
    CallResult, DEFAULT_MAX_DEPTH, DEFAULT_MAX_ITERATIONS, Notice, NoticeLevel, ParamDef,
    ParamMode, PlpgsqlFunction, RoutineKind, TriggerResult,
};
pub use memory_spi::MemorySpi;
pub use resolver::{FunctionResolver, FunctionSignature};
pub use spi::{Spi, SpiError, SpiPlan, SpiResult, SpiSavepoint};
pub use trigger::{TriggerContext, TriggerLevel, TriggerOp, TriggerWhen};
