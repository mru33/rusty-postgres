//! Multi-version concurrency control for Rusty PostgreSQL.
//!
//! This crate owns the pieces of MVCC that sit between storage and the
//! executor:
//!
//! * [`xid`] - transaction and command identifiers with PostgreSQL's
//!   wraparound-aware comparison rules.
//! * [`snapshot`] - immutable snapshots and the transaction-table view used to
//!   build them.
//! * [`clog`] - the commit log (`pg_xact`), an in-memory page cache with
//!   file-backed persistence through [`rusty_storage`] relation files.
//! * [`manager`] - transaction lifecycle: lazy xid assignment, commit, abort,
//!   subtransactions, snapshot acquisition and the oldest-xmin horizon.
//! * [`tuple`] - our own heap tuple header and the visibility rules that decide
//!   whether a tuple is visible, invisible or still in progress.
//! * [`vacuum`] - freeze horizons, xid age and vacuum accounting.
//! * [`error`] - [`MvccError`], the error type shared by all of the above.
//!
//! # Thread-safety plan
//!
//! The current implementation is deliberately **single-writer**: every
//! mutating operation takes `&mut self`, so a [`manager::TransactionManager`]
//! (and the [`clog::Clog`] it owns) can be used by one backend at a time. The
//! commit log is the only shared on-disk state, and this crate assumes the
//! process that owns it is the only writer. A future shared-buffer version
//! will split the manager into a shared process table guarded by a lock plus
//! per-backend transaction state; the [`snapshot::TransactionTable`] trait is
//! the seam that makes that split possible without changing snapshot code.
//!
//! Everything is safe Rust, std only, and no code in this crate is `unsafe`.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod clog;
pub mod error;
pub mod manager;
pub mod snapshot;
pub mod tuple;
pub mod vacuum;
pub mod xid;

pub use clog::{
    CLOG_PAGES_PER_SEGMENT, CLOG_XACTS_PER_BYTE, CLOG_XACTS_PER_PAGE, CLOG_XACTS_PER_SEGMENT, Clog,
    SyncHook, TransactionStatus,
};
pub use error::MvccError;
pub use manager::{TransactionHandle, TransactionManager};
pub use snapshot::{MAX_SUBXIDS, Snapshot, SnapshotBuilder, TransactionTable};
pub use tuple::{HeapTupleHeader, InfoMask, MultiXactId, Visibility};
pub use vacuum::{FreezeHorizon, VacuumStats, can_freeze, xid_age};
pub use xid::{CommandId, TransactionId};
