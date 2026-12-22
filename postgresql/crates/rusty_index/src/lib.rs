//! Index access methods for Rusty PostgreSQL.
//!
//! Three access methods share the [`IndexAm`] surface:
//!
//! * [`BTreeIndex`] - an ordered, page-split B-tree.
//! * [`HashIndex`] - a bucketed hash table that grows by bucket doubling.
//! * [`BrinIndex`] - block-range summaries with a revmap and recheck scans.
//!
//! This crate implements a disk-backed B-tree over byte-encoded keys. It is
//! deliberately byte-oriented: keys are opaque `&[u8]` values ordered by a
//! pluggable [`KeyComparator`], so PostgreSQL-style binary tuple keys can be
//! stored without changing the tree.
//!
//! # Page format
//!
//! The index is a [`rusty_storage::RelationFile`] of 8 KiB slotted pages:
//!
//! * **Block 0** is the metapage: magic, format version, root block, tree level,
//!   placeholder key/item type OIDs and the uniqueness flag.
//! * **Internal pages** hold downlinks of `child block + high key`. A child's
//!   high key is the largest key reachable through it, which lets a search pick
//!   the right child with a binary search.
//! * **Leaf pages** hold `key + heap TID` entries in `(key, tid)` order.
//! * Every page has a small header in the page's special area with its kind,
//!   level, entry count and left/right sibling links. The right link makes
//!   range scans sequential across leaves.
//!
//! All pages are checksummed by [`rusty_storage`] on write and verified on
//! read. A malformed page is reported as [`IndexError::Corrupt`], never
//! interpreted.
//!
//! # Operations
//!
//! [`BTreeIndex::insert`], [`BTreeIndex::search`], [`BTreeIndex::range`],
//! [`BTreeIndex::delete`], [`BTreeIndex::bulk_build`] and
//! [`BTreeIndex::check`] cover the access-method surface. Splits propagate
//! from leaves to the root and a root split increases the tree level. Deletes
//! merge a page with a sibling when the combined entries fit; otherwise the
//! page stays half-empty until a bulk rebuild, exactly like PostgreSQL's
//! `btree` (which also leaves half-empty pages behind).
//!
//! # Concurrency
//!
//! The API is single-writer: every mutation takes `&mut self` and readers that
//! share the index during a scan borrow it for the lifetime of
//! [`RangeIter`]. The page format already has everything Lehman-Yao crabbing
//! needs (right links and high keys), so a future concurrent version can latch
//! a parent, descend to a child, verify the child still covers the search key,
//! and release the parent - without changing the on-disk layout. No `unsafe`
//! code is used anywhere in this crate.
//!
//! # Known gaps
//!
//! * Suffix truncation of separator keys is not implemented.
// * Deletes only merge (never redistribute) and never return blocks to a free
//   list; a bulk rebuild reclaims them.
// * Concurrent readers/writers and a WAL-backed build are future work.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod am;
mod brin;
mod error;
mod hash;
mod index;
mod key;
mod layout;
mod store;
mod tid;

#[cfg(test)]
mod am_tests;
#[cfg(test)]
mod tests;

pub use am::{IndexAm, IndexKind};
pub use brin::{
    BrinIndex, BrinRange, BrinRecheck, BrinScan, DEFAULT_PAGES_PER_RANGE, RangeSummary,
};
pub use error::IndexError;
pub use hash::HashIndex;
pub use index::{BTreeIndex, MAX_KEY_SIZE, RangeIter};
pub use key::{KeyComparator, OrdComparator};
pub use tid::Tid;
