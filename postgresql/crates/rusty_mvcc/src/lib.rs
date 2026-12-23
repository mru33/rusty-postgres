//! Multi-version concurrency control for Rusty PostgreSQL.
//!
//! This crate owns the pieces of MVCC that sit between storage and the
//! executor:
//!
//! * [`xid`] - transaction and command identifiers with PostgreSQL's
//!   wraparound-aware comparison rules.
//! * [`xidgen`] - atomic batched transaction-id allocation with a persisted
//!   high-water mark.
//! * [`snapshot`] - immutable snapshots, subxid compression and the
//!   transaction-table view used to build them.
//! * [`snapshot_registry`] - a registry of live snapshots for the vacuum
//!   horizon.
//! * [`clog`] - the commit log (`pg_xact`), an in-memory page cache with
//!   file-backed persistence through [`rusty_storage`] relation files.
//! * [`commit_ts`] - persisted commit and abort timestamps per transaction.
//! * [`visibility_map`] - a checksummed all-visible bitmap for heap blocks.
//! * [`subtrans`] - a `pg_subtrans`-style parent lookup for subtransactions.
//! * [`multixact`] - multixact ids, members and their SLRU-backed store.
//! * [`twophase`] - prepared transaction state in a `pg_twophase`-style
//!   directory.
//! * [`manager`] - transaction lifecycle: lazy xid assignment, commit, abort,
//!   subtransactions, two-phase commit, snapshot acquisition and the
//!   oldest-xmin horizon.
//! * [`tuple`] - our own heap tuple header and the visibility rules that decide
//!   whether a tuple is visible, invisible or still in progress.
//! * [`vacuum`] - freeze horizons, xid age and vacuum accounting.
//! * [`error`] - [`MvccError`], the error type shared by all of the above.
//!
//! # Thread safety
//!
//! [`manager::TransactionManager`] is shared through an [`Arc`] and
//! synchronises its state internally, so several threads can use one manager.
//! Its module documentation lists the lock order. The commit log and
//! subtransaction files assume a single writer process; the manager's mutexes
//! serialise writers inside one process.
//!
//! Everything is safe Rust, std only, and no code in this crate is `unsafe`.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod clog;
pub mod commit_ts;
pub mod error;
pub mod manager;
pub mod multixact;
pub mod snapshot;
pub mod snapshot_registry;
pub mod subtrans;
pub mod tuple;
pub mod twophase;
pub mod vacuum;
pub mod visibility_map;
pub mod xid;
pub mod xidgen;

mod slru;
mod watermark;

pub use clog::{
    CLOG_PAGES_PER_SEGMENT, CLOG_XACTS_PER_BYTE, CLOG_XACTS_PER_PAGE, CLOG_XACTS_PER_SEGMENT, Clog,
    SyncHook, TransactionStatus,
};
pub use commit_ts::{CommitTimestamp, CommitTimestampStore};
pub use error::MvccError;
pub use manager::{TransactionHandle, TransactionManager};
pub use multixact::{MultiXactId, MultiXactMember, MultiXactStatus, MultiXactStore};
pub use snapshot::{MAX_SNAPSHOT_XIP, MAX_SUBXIDS, Snapshot, SnapshotBuilder, TransactionTable};
pub use snapshot_registry::{SnapshotGuard, SnapshotRegistry};
pub use subtrans::{SUBXID_CACHE_CAPACITY, SubtransStore, SubxidCache};
pub use tuple::{HeapTupleHeader, InfoMask, Visibility};
pub use twophase::{PreparedTransaction, TwoPhaseStore};
pub use vacuum::{FreezeHorizon, FreezePlan, RelationFrozenXid, VacuumStats, can_freeze, xid_age};
pub use visibility_map::{VM_BITS_PER_PAGE, VisibilityMap};
pub use xid::{CommandId, TransactionId};
pub use xidgen::{XID_BATCH_SIZE, XidGen};

use std::sync::{Mutex, MutexGuard, PoisonError};

/// Locks `mutex`, recovering the data if a previous holder panicked.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
