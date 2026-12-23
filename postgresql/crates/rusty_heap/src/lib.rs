//! The row-store heap table access method for Rusty PostgreSQL.
//!
//! This crate turns the storage primitives of [`rusty_storage`] into a
//! PostgreSQL-style heap: a relation of slotted pages whose items are MVCC
//! tuples. It owns four pieces of the pipeline:
//!
//! * [`tuple`] - our own tuple encoding: an MVCC header from
//!   [`rusty_mvcc::HeapTupleHeader`], a null bitmap, per-attribute type OIDs
//!   and lengths, and 8-byte aligned values. Values convert to and from
//!   [`rusty_types::Datum`].
//! * [`page`] - page-level helpers on top of [`rusty_storage::Page`]: line
//!   pointer redirects, tuple pruning and defragmentation.
//! * [`fsm`] - the free space map, kept in memory and persisted in a `*.fsm`
//!   fork, plus the [`vm`] visibility map.
//! * [`toast`] - out-of-line storage for large values in a `*.toast` fork,
//!   chained as page-sized chunks and reassembled on read.
//!
//! [`HeapTable`] ties them together and implements `create`, `open`,
//! `insert`, `update`, `delete`, [`HeapTable::scan`], [`HeapTable::vacuum`] and
//! [`HeapTable::analyze`]. Page images are optionally written to the WAL
//! through [`rusty_wal`] before the heap page itself is written.
//!
//! Everything is safe Rust, `std` only, with no third-party runtime crates.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod error;
pub mod fsm;
pub mod heap;
pub mod page;
pub mod store;
pub mod toast;
pub mod tuple;
pub mod vm;
pub mod wal;

#[cfg(test)]
mod test_support;

pub use error::HeapError;
pub use fsm::FreeSpaceMap;
pub use heap::{
    ColumnStats, HeapTable, IndexMaintenance, NoIndexMaintenance, ScanOptions, ScanTuple,
    TableStats, Tid,
};
pub use rusty_mvcc::VacuumStats;
pub use store::{PageStore, fork_path};
pub use toast::ToastRelation;
pub use tuple::{
    EXTERNAL_LENGTH_FLAG, EXTERNAL_POINTER_SIZE, INVALID_CTID_BLOCK, MAX_ATTRIBUTES,
    MAX_TUPLE_SIZE, TUPLE_HEADER_SIZE, TUPLE_MAGIC, TUPLE_VERSION, ToastReader, ToastWriter,
    decode_header, decode_tuple, decode_tuple_with, encode_tuple, encode_tuple_external,
    overwrite_ctid, overwrite_header, tuple_ctid,
};
pub use vm::{VisibilityMap, VisibilitySnapshot};
pub use wal::{HEAP_RMID, HeapRecord, HeapRecordKind, HeapRedo};
