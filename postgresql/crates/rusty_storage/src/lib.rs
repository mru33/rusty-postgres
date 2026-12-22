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
//! * [`buffer`] caches pages in a pinned, clock-swept buffer pool.
//!
//! Everything is safe Rust: the only OS access goes through `rusty_sys`, which
//! owns the workspace's single `unsafe` boundary.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod buffer;
pub mod checksum;
pub mod error;
pub mod page;
pub mod smgr;

pub use buffer::{BufferId, BufferPool, BufferStats, BufferTag, USAGE_MAX};
pub use checksum::{crc32c, page_checksum, page_checksum16, verify_page_checksum};
pub use error::StorageError;
pub use page::{
    ItemId, LP_DEAD, LP_NORMAL, LP_REDIRECT, LP_UNUSED, MAX_ITEM_SIZE, MAXALIGN, PAGE_HEADER_SIZE,
    PAGE_LAYOUT_VERSION, PAGE_SIZE, PAGE_SIZE_VERSION, Page,
};
pub use smgr::{RELSEG_SIZE, RELSEG_SIZE_BYTES, RelationFile};

#[cfg(test)]
mod test_support;
