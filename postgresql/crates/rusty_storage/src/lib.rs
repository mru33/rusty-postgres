//! Storage foundation for Rusty PostgreSQL: pages, relation files and the
//! shared buffer pool.
//!
//! This crate is the bottom of the storage stack. It knows about bytes on
//! disk, page layout and caching, but nothing about tuples, WAL or the
//! executor. Higher layers build on the types re-exported here.
//!
//! * [`page`] implements PostgreSQL-style 8 KiB slotted pages with a 24-byte
//!   header and 4-byte line pointers.
//! * [`checksum`] provides a dependency-free CRC32C and page checksum helpers.
//! * [`smgr`] maps relation blocks onto 1 GiB segment files.
//! * [`buffer`] caches pages in a pinned, clock-swept buffer pool and enforces
//!   the write-ahead rule when a WAL handle is installed.
//! * [`latch`] is the atomic reader/writer latch used by the pool.
//! * [`wal`] defines the write-ahead-log interface the pool depends on.
//! * [`failpoint`] provides crash-simulation hooks for durability tests.
//! * [`fork`] persists the free-space and visibility maps as relation forks.
//!
//! Everything is safe Rust: relation descriptors and durability calls go
//! through `rusty_sys`, while the fork files use `std::fs`.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod async_io;
pub mod bench;
pub mod buffer;
pub mod checksum;
pub mod disk;
pub mod error;
pub mod failpoint;
pub mod fork;
pub mod latch;
pub mod page;
pub mod smgr;
pub mod wal;

pub use async_io::{AsyncIo, AsyncIoMode};
pub use bench::{BenchConfig, BenchReport, ScalingRow, run_benchmarks};
pub use buffer::{
    BufferId, BufferPool, BufferPoolConfig, BufferStats, BufferTag, Checkpoint, Checksums,
    MemoryAdviceOutcome, MemoryAdviceReport, NumaConfig, NumaOutcome, NumaPolicy, NumaReport,
    PrefetchPolicy, PrefetchStats, USAGE_MAX, mbind_region,
};
pub use checksum::{crc32c, page_checksum, page_checksum16, verify_page_checksum};
pub use disk::{
    Disk, DiskEvent, DiskOp, DiskWhen, FailpointCallback, Fault, FaultyDisk, FileDisk, MemoryDisk,
};
pub use error::StorageError;
pub use failpoint::{CrashFailpoint, Failpoint, FailpointKind};
pub use fork::{FreeSpaceMap, MAX_FORK_BLOCKS, VisibilityMap, fsm_path, vm_path};
pub use latch::{Latch, LatchReadGuard, LatchWriteGuard};
pub use page::{
    ItemId, LP_DEAD, LP_NORMAL, LP_REDIRECT, LP_UNUSED, MAX_ITEM_SIZE, MAXALIGN, PAGE_HEADER_SIZE,
    PAGE_LAYOUT_VERSION, PAGE_SIZE, PAGE_SIZE_VERSION, Page, PageCodec,
};
pub use smgr::{
    AlignedBuffer, CacheAdvice, DIRECT_IO_LENGTH_ALIGNMENT, DIRECT_IO_MEMORY_ALIGNMENT,
    DIRECT_IO_OFFSET_ALIGNMENT, DataFileMode, MappedRelation, O_DIRECT, RELSEG_SIZE,
    RELSEG_SIZE_BYTES, RelationFile, direct_read, direct_write, fsync_directory,
};
pub use wal::{WalSink, WalWriterHandle, decode_full_page_image, encode_full_page_image};

#[cfg(test)]
mod crash_matrix;
#[cfg(test)]
mod crash_tests;
#[cfg(test)]
mod test_support;
