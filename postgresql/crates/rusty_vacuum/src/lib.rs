//! Vacuum and autovacuum for Rusty PostgreSQL.
//!
//! The crate builds on the heap access method of [`rusty_heap`] and the MVCC
//! primitives of [`rusty_mvcc`] to reclaim dead tuples, freeze old
//! transaction ids, keep the free-space and visibility maps current, drop dead
//! index entries, refresh planner statistics and decide which relations the
//! autovacuum launcher should process.
//!
//! * [`driver`] - the vacuum driver: heap passes, index vacuum hook,
//!   tail truncation and analyze refresh.
//! * [`horizon`] - freeze horizons, `relfrozenxid` advancement and xid age.
//! * [`wraparound`] - emergency thresholds, write admission and recorded state.
//! * [`index_vacuum`] - the [`IndexVacuum`] trait for B-tree and hash indexes,
//!   plus parallel index cleanup.
//! * [`dead_tids`] - bounded dead-TID storage with a spill-to-disk fallback.
//! * [`visibility`] - visibility-map-driven index-only scan helpers.
//! * [`freeze`] - freeze planning from the snapshot registry and catalog
//!   updates of `relfrozenxid`/`relminmxid`.
//! * [`rewrite`] - table rewrite, journaled file swap, online shadow copy and
//!   index rebuild.
//! * [`change_log`] - bounded, spillable capture of concurrent row changes.
//! * [`toast_vacuum`] - removal of orphaned TOAST chunks.
//! * [`statement`] - parsing of `VACUUM` options and targets.
//! * [`progress`] - atomic progress counters readable from another thread.
//! * [`verbose`] - PostgreSQL-style `VERBOSE` reporting.
//! * [`bloat`] - pgstattuple-style space accounting and maintenance
//!   timestamps.
//! * [`autovacuum`] - thresholds, a queue and a pool of worker threads.
//! * [`daemon`] - the background launcher, worker dispatch, priority queue and
//!   progress/statistics row providers.
//! * [`stats`] - the counters returned by a vacuum pass.
//! * [`error`] - [`VacuumError`], the error type shared by everything here.
//!
//! Everything is safe Rust, `std` only, with no third-party runtime crates.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod autovacuum;
pub mod bloat;
pub mod change_log;
pub mod daemon;
pub mod dead_tids;
pub mod driver;
pub mod error;
pub mod freeze;
pub mod horizon;
pub mod index_vacuum;
pub mod progress;
pub mod rewrite;
pub mod statement;
pub mod stats;
pub mod toast_vacuum;
pub mod verbose;
pub mod visibility;
pub mod wraparound;

mod liveness;
mod scan;

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;

pub use autovacuum::{
    AutoVacuum, AutoVacuumAction, AutoVacuumConfig, AutoVacuumQueue, AutoVacuumRun,
    AutoVacuumTableStats, AutoVacuumTask, CatalogProvider, TableActivity, TableEntry,
    TableRelOptions, VacuumScheduler, VacuumTarget,
};
pub use bloat::{BloatStats, VacuumRecord, estimate_bloat};
pub use change_log::{
    CHANGE_LOG_SUFFIX, Change, ChangeLog, ChangeLogStats, ChangeSource, DEFAULT_CHANGE_LOG_BUDGET,
    MemoryChangeSource,
};
pub use daemon::{
    AutoVacuumDaemon, AutoVacuumDaemonStats, AutoVacuumJob, AutoVacuumPriority,
    MemoryTableStatsSource, TableStatsRow, TableStatsSource, VacuumProgressRow, plan_autovacuum,
};
pub use dead_tids::{DeadTidStats, DeadTidStore, DeadTids};
pub use driver::{VacuumDriver, VacuumOptions, VacuumOutcome, VacuumParams};
pub use error::VacuumError;
pub use freeze::{
    FreezeCatalog, FreezeUpdate, MemoryFreezeCatalog, TableFreezePlan, plan_freezing,
};
pub use horizon::{VacuumHorizon, xid_age};
pub use index_vacuum::{
    IndexTid, IndexVacuum, IndexVacuumStats, ParallelVacuumStats, heap_tid, index_tid,
    vacuum_indexes, vacuum_indexes_parallel,
};
pub use progress::{VacuumPhase, VacuumProgress, VacuumProgressSnapshot};
pub use rewrite::{
    FullVacuumOutcome, IndexRebuildSpec, IndexRebuildStats, OnlineRewrite, RewriteOutcome,
    RewriteRow, SwapRecovery, ToastTruncateStats, full_vacuum, rebuild_indexes,
    recover_online_rewrite, recover_relation_swap, rewrite_table, swap_relation_files,
    truncate_toast, visible_rows,
};
pub use statement::VacuumStatement;
pub use stats::VacuumStats;
pub use toast_vacuum::{ToastVacuumStats, vacuum_toast};
pub use verbose::VerboseReport;
pub use visibility::{IndexOnlyScanResult, index_only_scan, visible_fraction};
pub use wraparound::{
    SQLSTATE_PROGRAM_LIMIT_EXCEEDED, WraparoundConfig, WraparoundError, WraparoundGuard,
    WraparoundState, WraparoundStatus,
};
