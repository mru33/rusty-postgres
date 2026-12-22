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
//! * [`index_vacuum`] - the [`IndexVacuum`] trait for B-tree and hash indexes.
//! * [`bloat`] - pgstattuple-style space accounting and maintenance
//!   timestamps.
//! * [`autovacuum`] - thresholds, a queue and a pool of worker threads.
//! * [`stats`] - the counters returned by a vacuum pass.
//! * [`error`] - [`VacuumError`], the error type shared by everything here.
//!
//! Everything is safe Rust, `std` only, with no third-party runtime crates.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod autovacuum;
pub mod bloat;
pub mod driver;
pub mod error;
pub mod horizon;
pub mod index_vacuum;
pub mod stats;

mod liveness;

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;

pub use autovacuum::{
    AutoVacuum, AutoVacuumAction, AutoVacuumConfig, AutoVacuumQueue, AutoVacuumTask, TableActivity,
};
pub use bloat::{BloatStats, VacuumRecord, estimate_bloat};
pub use driver::{VacuumDriver, VacuumOptions, VacuumOutcome, VacuumParams};
pub use error::VacuumError;
pub use horizon::{VacuumHorizon, xid_age};
pub use index_vacuum::{IndexTid, IndexVacuum, heap_tid, index_tid, vacuum_indexes};
pub use stats::VacuumStats;
