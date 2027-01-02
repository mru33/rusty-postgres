//! Vectorized query executor for Rusty PostgreSQL.
//!
//! This crate turns a [`rusty_planner::plan::Plan`] tree into a tree of
//! [`ExecNode`]s and pulls [`Batch`]es of columnar data through them. It is the
//! execution half of the classic `parse -> plan -> execute` pipeline.
//!
//! # Execution model
//!
//! Two execution styles share the same operators. The **pull** path is the
//! compatibility API: every node implements [`ExecNode::next_batch`], which
//! returns the next [`Batch`] or `None` when the node is exhausted, and the
//! root is drained by [`Executor::execute`].
//!
//! The **push** path drives a plan segment instead: [`Executor::pipeline`]
//! compiles streaming nodes (`Filter`, `Project`) into [`Pipeline`] stages and
//! a `HashAggregate` into an aggregate [`PushSink`], so `scan -> filter ->
//! project -> aggregate` runs without materializing intermediate batches.
//! Blocking operators form pipeline boundaries and remain pull sources whose
//! output is pushed onward. [`Executor::execute_push`] runs a plan through this
//! path; both paths produce identical results.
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
//! Eligible plans discard unused scan columns only after the provider has
//! returned a complete batch; other plans retain their full-width scans.
//!
//! # Memory
//!
//! Blocking operators (sort, hash join, aggregation, distinct, window) account
//! their state against a `work_mem`-style budget through
//! [`rusty_mem::MemoryContext`]. Sort writes sorted runs to temporary files and
//! merges them when the budget is exceeded; hash tables cannot spill and return
//! [`ExecError::OutOfMemory`] instead of aborting the process.
//!
//! # Supported surface
//!
//! * [`Vector`] models the core scalar types. `date`, `time`, `timestamp`,
//!   `interval`, `json` and arrays are carried as their PostgreSQL text output.
//! * `ROW(...)` and `ARRAY[...]` constructors return
//!   [`ExecError::Unsupported`].
//! * `DEFAULT` in an `UPDATE` assignment is written as SQL `NULL`; the
//!   executor has no column-default catalog interface.
//! * `ORDER BY` on a column that the projection below the sort does not output
//!   cannot be resolved; the planner places `Sort` above `Project`.
//! * Window expressions are executed through [`Executor::execute_window`]
//!   because the planner's plan tree has no window node.
//! * `RANGE` window frames support unbounded and current-row bounds; offset
//!   bounds return [`ExecError::Unsupported`].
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
mod index;
mod lock;
mod memory;
mod merge;
mod metrics;
mod operators;
mod projection;
mod provider;
mod push;
mod recursive;
mod spill;
mod subquery;
mod vector;

pub use error::ExecError;
pub use exec::{DEFAULT_BATCH_SIZE, ExecConfig, ExecNode, Executor, UserFunctionProvider};
pub use index::{
    GinCondition, GinOperator, InMemoryIndex, IndexProvider, KeyBound, KeyRange, Tid, TidBitmap,
};
pub use lock::{InMemoryLockManager, LockManager, LockMode, LockOutcome, LockWaitPolicy};
pub use merge::{MergeAction, MergePlan, MergeWhen};
pub use metrics::{AnalyzedPlan, NodeMetrics};
pub use operators::window::{
    FrameBound, FrameExclusion, FrameMode, WindowExpr, WindowFrame, WindowFunction, WindowSpec,
};
pub use provider::{InMemoryTable, ScanAggregate, TableCursor, TableProvider, TableSink};
pub use push::{CollectSink, Pipeline, PushSink};
pub use recursive::RecursiveCte;
pub use vector::{Batch, Vector};
