//! # `rusty_bench`
//!
//! Benchmark and storage-size harness for Rusty PostgreSQL.
//!
//! The crate is `std`-only and contains no `unsafe` code. It builds on
//! [`rusty_client`] for the wire protocol and adds:
//!
//! - [`dsn`]: a connection-string parser for `postgres://` URLs and
//!   `key=value` DSNs that never prints a password.
//! - [`histogram`]: a bounded latency histogram with percentile summaries.
//! - [`workload`]: SQL script parsing and built-in workloads (TPC-B-like,
//!   a small OLTP mix and a read-only scan mix).
//! - [`runner`]: multi-threaded workload execution with one connection per
//!   client thread.
//! - [`analytical`]: local-file driven ClickBench and TPC-H runners.
//! - [`storage`]: database, table and index size measurements, including a
//!   two-server comparison mode.
//! - [`report`]: deterministic table, JSON and CSV rendering helpers.
//! - [`cli`]: command-line parsing.
//!
//! ## Example
//!
//! ```
//! use rusty_bench::dsn::Dsn;
//!
//! let dsn = Dsn::parse("postgres://alice:secret@db.example:5432/app").unwrap();
//! assert_eq!(dsn.user, "alice");
//! // Debug and Display never reveal the password.
//! assert!(!format!("{dsn:?}").contains("secret"));
//! assert!(!dsn.to_string().contains("secret"));
//! ```

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod analytical;
pub mod cli;
pub mod compare;
pub mod dsn;
pub mod error;
pub mod generate;
pub mod histogram;
pub mod queries;
pub mod query_bench;
pub mod query_runner;
pub mod report;
pub mod runner;
pub mod selfbench;
pub mod storage;
pub mod workload;

pub use error::BenchError;
