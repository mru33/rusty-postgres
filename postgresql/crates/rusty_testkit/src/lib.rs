//! Differential-testing harness for Rusty PostgreSQL.
//!
//! The crate is deliberately independent of the server: it drives external
//! commands (typically `psql`) through a shell, so the same harness can talk to
//! our server and to stock PostgreSQL. It is `std`-only and forbids unsafe
//! code.
//!
//! # Library overview
//!
//! * [`normalize`] - the shared normalization pipeline: drops `LOCATION:`
//!   lines, canonicalizes `pg_temp_N` names, replaces absolute paths and
//!   timing values, strips trailing whitespace and normalizes CRLF.
//! * [`command`] - [`CommandSpec`](command::CommandSpec) parsing and bounded
//!   execution with a timeout (worker thread + `Child::kill`), merged
//!   stdout/stderr and an output size cap.
//! * [`diff`] - an in-house unified diff generator.
//! * [`runner`] - corpus discovery, parallel execution, comparison against
//!   expected files, capture mode and differential-oracle mode.
//! * [`schedule`] - `pg_regress` schedule parsing (groups, ignores, setup
//!   ordering).
//! * [`expected`] - expected-file resolution with `resultmap` and numbered
//!   alternatives.
//! * [`pg_regress`] - stateful schedule execution against one database, with
//!   pg_regress-compatible psql invocations.
//! * [`fuzz`] - a seeded grammar-aware SQL generator over a fixed fixture
//!   schema.
//! * [`minimize`] - statement/expression/clause reduction of a failing SQL
//!   script guided by a predicate.
//! * [`fuzz_driver`] - differential fuzz driver, failure recording and
//!   replay.
//! * [`isolation`] - `pg_isolation_regress` spec parsing, step logs and
//!   upstream-compatible rendering.
//! * [`isolation_runner`] - concurrent session execution, blocking detection
//!   and capture/compare for isolation schedules.
//! * [`report`] - text, JSON and Markdown reports with failure-cause grouping
//!   and baseline comparison.
//! * [`shard`] - schedule sharding with dependency preservation, per-shard
//!   reports and aggregation.
//! * [`cli`] - the hand-rolled argument parser used by `rusty_regress`.
//!
//! # Example
//!
//! ```no_run
//! use rusty_testkit::cli::{self, Invocation, Mode};
//!
//! let args = [
//!     "--corpus", "tests/sql",
//!     "--expected", "tests/expected",
//!     "--command", "psql -X -q -A -t -f -",
//! ];
//! match cli::parse(args).expect("valid arguments") {
//!     Invocation::Help => print!("{}", cli::usage()),
//!     Invocation::Run(cli) => {
//!         assert_eq!(cli.mode, Mode::Regression);
//!     }
//!     _ => {}
//! }
//! ```

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod cli;
pub mod command;
pub mod diff;
pub mod expected;
pub mod fuzz;
pub mod fuzz_driver;
pub mod isolation;
pub mod isolation_runner;
pub mod minimize;
pub mod normalize;
pub mod pg_regress;
pub mod report;
pub mod runner;
pub mod schedule;
pub mod shard;
