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
//!   chunked, indexed by a `*.toast.idx` relation, optionally LZ4-compressed
//!   per column and reassembled on read.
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
    AggregateScanError, ChainProblem, ChainReport, ColumnStats, FreezeStats, HeapAggregate,
    HeapPageItem, HeapStats, HeapTable, IndexHandle, IndexMaintenance, IndexSet, IndexStats,
    IndexStatsSource, NoIndexMaintenance, PAGE_FLAG_ALL_VISIBLE, PageCompressionRatio, PageStats,
    RelationSizes, ScanCounters, ScanOptions, ScanTuple, TableStats, Tid, render_space_report,
};
pub use rusty_mvcc::VacuumStats;
pub use store::{
    COMPRESSED_PAGE_HEADER_SIZE, COMPRESSED_PAGE_MAGIC, PageCompression, PageStore, fork_path,
};
pub use toast::{Compression, ToastRelation, ToastStats, ToastVacuumStats};
pub use tuple::{
    COMPRESSED_LENGTH_FLAG, EXTERNAL_LENGTH_FLAG, EXTERNAL_POINTER_SIZE, HINT_XMAX_ABORTED,
    HINT_XMAX_COMMITTED, HINT_XMIN_ABORTED, HINT_XMIN_COMMITTED, INVALID_CTID_BLOCK, LENGTH_MASK,
    MAX_ATTRIBUTES, MAX_TUPLE_SIZE, TUPLE_FLAG_ATTRIBUTE_CHECKSUMS, TUPLE_HEADER_SIZE,
    TUPLE_HINT_MASK, TUPLE_MAGIC, TUPLE_VERSION, ToastReader, ToastWriter, TupleSizes,
    attribute_size, decode_header, decode_tuple, decode_tuple_with, decode_values_into_count,
    decode_values_into_with_count, encode_tuple, encode_tuple_external,
    encode_tuple_with_checksums, external_ids, hint_bits, overwrite_ctid, overwrite_header,
    set_hint_bits, tuple_ctid, tuple_flags, tuple_sizes,
};
pub use vm::{VisibilityMap, VisibilitySnapshot};
pub use wal::{HEAP_RMID, HeapPageImageRedo, HeapRecord, HeapRecordKind, HeapRedo};
