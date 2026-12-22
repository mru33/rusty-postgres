//! Vectorized query executor for Rusty PostgreSQL.
//!
//! This crate turns a [`rusty_planner::plan::Plan`] tree into a tree of
//! [`ExecNode`]s and pulls [`Batch`]es of columnar data through them. It is the
//! execution half of the classic `parse -> plan -> execute` pipeline.
//!
//! # Execution model
//!
//! The executor implemented here is **pull based**: every node implements
//! [`ExecNode::next_batch`], which returns the next [`Batch`] or `None` when the
//! node is exhausted. The root node is drained by [`Executor::execute`].
//!
//! A future **push-based** pipeline will invert this: a node will be handed a
//! downstream consumer and push batches into it as they are produced. The
//! [`ExecNode`] boundary is deliberately narrow (`next_batch` + `schema`) so a
//! push adapter can wrap a pull node (drain it into the consumer) without
//! changing any operator. Push execution pays off for pipelined plans
//! (scan/filter/project) and for parallel workers, where a shared queue feeds
//! many consumers; blocking operators (sort, hash join build, aggregation) stay
//! pull-style internally either way.
//!
//! # Batches and vectors
//!
//! Data moves as [`Batch`]es: a `Vec<Vector>` of equal-length columns plus a
//! row count. [`Vector`] is a typed, null-aware column (`Int4`, `Text`,
//! `Dictionary`, ...). The default batch size is [`DEFAULT_BATCH_SIZE`] (1024)
//! and is configurable through [`ExecConfig`]; a batch size of `1` is row mode.
//!
//! # Storage
//!
//! The executor does not depend on a particular heap or columnar store. Scans
//! read through [`TableProvider`] and modifications write through
//! [`TableSink`]; [`InMemoryTable`] is a ready-made implementation used by the
//! tests and handy for embedding.
//!
//! # Memory
//!
//! Blocking operators (sort, hash join, aggregation, distinct) account their
//! state against a `work_mem`-style budget through [`rusty_mem::MemoryContext`].
//! When the budget is exceeded they return [`ExecError::OutOfMemory`] instead
//! of aborting the process.
//!
//! # Current limitations
//!
//! * [`Vector`] models the core scalar types. `date`, `time`, `timestamp`,
//!   `interval`, `json` and arrays are carried as their PostgreSQL text output
//!   until dedicated vectors exist.
//! * `ROW(...)` and `ARRAY[...]` constructors are not executable yet.
//! * `DEFAULT` in an `UPDATE` assignment is written as SQL `NULL`; the
//!   executor has no column-default catalog interface.
//! * Sort is fully in-memory. Spilling to disk is a documented extension point
//!   (see the sort operator docs), not implemented.
//! * `ORDER BY` on a column that the projection below the sort does not output
//!   cannot be resolved; the current planner places `Sort` above `Project`.
//! * Window functions are recognized by `rusty_funcs` but not executed.
//! * A DML statement without `RETURNING` produces no batches; the command tag
//!   and row count are the caller's responsibility.
//!
//! # Example
//!
//! ```
//! use rusty_exec::{Batch, ExecConfig, Executor, InMemoryTable};
//! use rusty_planner::plan::PlanColumn;
//! use rusty_types::datum::Datum;
//! use rusty_types::oid::OID_INT4;
//!
//! let table = InMemoryTable::from_rows(
//!     vec![PlanColumn::new("id", OID_INT4)],
//!     vec![vec![Datum::Int4(2)], vec![Datum::Int4(1)]],
//! )
//! .unwrap();
//! let mut executor = Executor::with_config(ExecConfig::default());
//! executor.add_in_memory_table(rusty_catalog::Oid::new(16_384), table);
//! // A plan referring to relation OID 16384 can now be executed.
//! ```

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod error;
mod exec;
mod expr;
mod memory;
mod operators;
mod provider;
mod vector;

pub use error::ExecError;
pub use exec::{DEFAULT_BATCH_SIZE, ExecConfig, ExecNode, Executor};
pub use provider::{InMemoryTable, TableCursor, TableProvider, TableSink};
pub use vector::{Batch, Vector};
