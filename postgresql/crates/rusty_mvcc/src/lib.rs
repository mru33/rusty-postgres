//! Multi-version concurrency control for Rusty PostgreSQL.
//!
//! This crate owns the pieces of MVCC that sit between storage and the
//! executor:
//!
//! * [`xid`] - transaction and command identifiers with PostgreSQL's
//!   wraparound-aware comparison rules.
//! * [`xid64`] - a 64-bit transaction id prototype with epoch+offset encoding
//!   and its migration notes.
//! * [`xidgen`] - atomic batched transaction-id allocation with a persisted
//!   high-water mark.
//! * [`snapshot`] - immutable snapshots, subxid compression and the
//!   transaction-table view used to build them.
//! * [`snapshot_registry`] - a registry of live snapshots for the vacuum
//!   horizon.
//! * [`ssi`] - serializable isolation foundations: predicate locks,
//!   rw-antidependencies and dangerous structures.
//! * [`introspect`] - `pg_locks`, `pg_stat_ssi` and `pg_multixact` row
//!   providers and psql-aligned text renderers.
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
//! # Design note: heap versioning, undo, and this hybrid
//!
//! There are three common ways to let readers see an older row version:
//!
//! * **Heap versioning.** An update writes a new tuple into the heap and marks
//!   the old one with `xmax`. Readers decide visibility from tuple headers, a
//!   snapshot and the commit log; vacuum reclaims dead versions afterwards.
//!   Rollback needs no undo because an aborted `xmin`/`xmax` simply does not
//!   count.
//! * **Undo-log MVCC.** The heap keeps the latest row in place and old versions
//!   are appended to an undo log. A reader walks undo records backwards to the
//!   version its snapshot needs, and a purge process reclaims undo once no
//!   snapshot can need it.
//! * **This crate.** Heap-resident versions plus PostgreSQL-style side tables:
//!   a commit log, immutable snapshots, subtransaction parents, multixacts and
//!   an all-visible map. There is no undo log, so rollback is a commit-log
//!   status and visibility is a header/snapshot/commit-log decision.
//!
//! The trade-offs the tests actually exercise:
//!
//! * Heap versions never block a reader, but they leave work for vacuum: the
//!   freeze-plan tests show how a long-lived snapshot holds `oldest_xmin` back
//!   and can force an aggressive cutoff.
//! * The commit log is compact (four statuses per byte, 32 752 xids per page,
//!   1 048 064 per segment, as asserted by `page_and_segment_math`), but a
//!   status lookup is a separate step from reading the tuple, which is why
//!   hint bits exist.
//! * Subtransaction ids are the expensive part of a snapshot. The 64-entry
//!   cache overflows to the subtransaction SLRU in
//!   `subxid_cache_overflows_to_the_slru`, and identical snapshots collapse to
//!   one refcounted entry in `identical_snapshots_share_one_entry`.
//! * Multixacts keep several xids out of the tuple header; member records span
//!   SLRU page boundaries (`members_span_page_boundaries`) and have their own
//!   offset SLRU.
//! * The all-visible map makes the "nothing to check" case a single bit, but a
//!   corrupted page is detected only because each stored page carries a
//!   checksum (`corrupt_page_is_reported`).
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
pub mod exports;
pub mod introspect;
pub mod manager;
pub mod multixact;
pub mod snapshot;
pub mod snapshot_registry;
pub mod ssi;
pub mod subtrans;
pub mod tuple;
pub mod twophase;
pub mod vacuum;
pub mod visibility_map;
pub mod xid;
pub mod xid64;
pub mod xidgen;

mod slru;
mod watermark;

pub use clog::{
    CLOG_PAGES_PER_SEGMENT, CLOG_XACTS_PER_BYTE, CLOG_XACTS_PER_PAGE, CLOG_XACTS_PER_SEGMENT, Clog,
    SyncHook, TransactionStatus,
};
pub use commit_ts::{CommitTimestamp, CommitTimestampStore};
pub use error::MvccError;
pub use exports::{ExportedHandle, ExportedSnapshots, IsolationLevel};
pub use introspect::{
    MultiXactRow, PgLockRow, PgStatSsiRow, pg_locks_view_sql, pg_multixact_view_sql,
    pg_stat_ssi_view_sql, render_multixact_rows, render_multixact_table, render_pg_locks_rows,
    render_pg_locks_table, render_pg_stat_ssi_rows, render_pg_stat_ssi_table, render_psql_table,
};
pub use manager::{TransactionHandle, TransactionManager};
pub use multixact::{MultiXactId, MultiXactMember, MultiXactStatus, MultiXactStore};
pub use snapshot::{
    MAX_SNAPSHOT_XIP, MAX_SUBXIDS, PgSnapshot, Snapshot, SnapshotBuilder, TransactionTable,
};
pub use snapshot_registry::{SnapshotGuard, SnapshotRegistry, SnapshotStats};
pub use ssi::{
    ConflictGraph, DangerousStructure, LockMode, LockTag, PageOrTuple, PredicateLock,
    PredicateLocks, SerializationFailure, SireadLock, SsiStats,
};
pub use subtrans::{SUBXID_CACHE_CAPACITY, SubtransStore, SubxidCache};
pub use tuple::{HeapTupleHeader, InfoMask, Visibility};
pub use twophase::{PreparedTransaction, TwoPhaseStore};
pub use vacuum::{FreezeHorizon, FreezePlan, RelationFrozenXid, VacuumStats, can_freeze, xid_age};
pub use visibility_map::{VM_BITS_PER_PAGE, VisibilityMap};
pub use xid::{CommandId, TransactionId};
pub use xid64::{Xid64, Xid64Gen};
pub use xidgen::{XID_BATCH_SIZE, XidGen};

pub use slru::SlruStats;

use std::sync::{Mutex, MutexGuard, PoisonError};

/// Locks `mutex`, recovering the data if a previous holder panicked.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod share_tests {
    use super::{
        Clog, CommitTimestampStore, ExportedSnapshots, MultiXactStore, Snapshot, SnapshotRegistry,
        SubtransStore, SyncHook, TransactionManager, TwoPhaseStore, XidGen,
    };

    fn assert_send<T: Send>() {}
    fn assert_sync<T: Sync>() {}

    #[test]
    fn shared_types_are_send_and_sync() {
        assert_send::<Clog>();
        assert_sync::<Clog>();
        assert_send::<SubtransStore>();
        assert_sync::<SubtransStore>();
        assert_send::<CommitTimestampStore>();
        assert_sync::<CommitTimestampStore>();
        assert_send::<MultiXactStore>();
        assert_sync::<MultiXactStore>();
        assert_send::<TwoPhaseStore>();
        assert_sync::<TwoPhaseStore>();
        assert_send::<ExportedSnapshots>();
        assert_sync::<ExportedSnapshots>();
        assert_send::<TransactionManager>();
        assert_sync::<TransactionManager>();
        assert_send::<SnapshotRegistry>();
        assert_sync::<SnapshotRegistry>();
        assert_send::<Snapshot>();
        assert_sync::<Snapshot>();
        assert_send::<XidGen>();
        assert_sync::<XidGen>();
        assert_send::<SyncHook>();
        assert_sync::<SyncHook>();
    }
}
