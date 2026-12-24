//! Transaction control for Rusty PostgreSQL.
//!
//! This crate holds the pieces of a PostgreSQL-compatible transaction system
//! that live above MVCC:
//!
//! * [`isolation`] - the four SQL isolation levels, their mapping to the
//!   levels actually executed and the snapshot policy each one implies.
//! * [`lock`] - heavyweight locks: the eight table modes, row locks, advisory
//!   locks and transaction locks, with PostgreSQL's conflict matrices, fair
//!   wait queues, `lock_timeout`, cancellation and wait-for-cycle deadlock
//!   detection.
//! * [`ssi`] - serializable snapshot isolation: predicate locks, rw
//!   dependencies, dangerous structures and the `40001` commit check.
//! * [`savepoint`] - the savepoint stack used by nested transaction blocks.
//! * [`twophase`] - durable prepared transactions and their metadata.
//! * [`shared`] - the bundle of the above shared by all backends.
//! * [`error`] - [`TxnError`], carrying PostgreSQL's SQLSTATE and message
//!   text for every failure.
//!
//! Everything is safe Rust and depends only on `rusty_mvcc`.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod error;
pub mod isolation;
pub mod lock;
pub mod savepoint;
pub mod shared;
pub mod ssi;
pub mod twophase;

pub use error::TxnError;
pub use isolation::{IsolationLevel, SnapshotPolicy};
pub use lock::{
    LockManager, LockMode, LockOwner, LockRequest, LockRow, LockStats, LockTag, WaitPolicy,
};
pub use savepoint::{Savepoint, SavepointStack};
pub use shared::SharedTransactions;
pub use ssi::SsiTracker;
pub use twophase::{PreparedEntry, PreparedTransactions};
