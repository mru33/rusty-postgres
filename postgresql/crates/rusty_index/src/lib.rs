//! Index access methods for Rusty PostgreSQL.
//!
//! Six access methods share the [`IndexAm`] surface:
//!
//! * [`BTreeIndex`] - an ordered, page-split B-tree.
//! * [`HashIndex`] - a bucketed hash table that grows by bucket doubling.
//! * [`BrinIndex`] - block-range summaries with a revmap and recheck scans.
//! * [`GinIndex`] - an inverted index with posting lists and a pending list.
//! * [`GistIndex`] - an extensible search tree parameterised by an opclass.
//! * [`SpGistIndex`] - a space-partitioned quadtree.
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
//! [`RangeIter`]. Right links and high keys keep sibling pages addressable
//! without changing the on-disk layout. No `unsafe` code is used anywhere in
//! this crate.
//!
//! # Limits
//!
//! * Suffix truncation of separator keys is not implemented.
//! * Deletes only merge (never redistribute) and never return blocks to a free
//!   list; a bulk rebuild reclaims them.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod am;
mod amcheck;
mod bloom;
mod brin;
mod brin_opclass;
mod btree_wal;
mod error;
mod gin;
mod gin_opclass;
mod gist;
mod hash;
mod hash_wal;
mod index;
mod key;
mod layout;
mod pageinspect;
mod spgist;
mod stats;
mod store;
mod tid;

#[cfg(test)]
mod am_tests;
#[cfg(test)]
mod tests;

pub use am::{IndexAm, IndexKind};
pub use amcheck::{CheckError, CheckReport};
pub use bloom::{BloomIndex, DEFAULT_BLOOM_COLUMNS, DEFAULT_SIGNATURE_BITS, TidFilter};
pub use brin::{
    BrinIndex, BrinRange, BrinRecheck, BrinScan, DEFAULT_PAGES_PER_RANGE, RangeSummary,
};
pub use brin_opclass::{
    BrinOpClass, Inclusion, MinMax, MinMaxMulti, MinMaxMultiSummary, MinMaxSummary,
};
pub use btree_wal::{BTREE_RMID, BTreeRedo};
pub use error::IndexError;
pub use gin::{GinBitmap, GinIndex, GinQuery};
pub use gin_opclass::{
    ArrayOps, GinOpClass, JsonbOps, TextOps, TrigramOps, ilike_query, like_query, regex_query,
    similar_to_query, text_trigrams,
};
pub use gist::{GistIndex, GistMatch, OpClass, RangeKey, RangeOp, RangeOpClass, range_query};
pub use hash::{HashIndex, HashIter};
pub use hash_wal::{HASH_RMID, HashRedo, HashWal};
pub use index::{BTreeIndex, BuildState, IndexOnlyEntry, MAX_KEY_SIZE, PayloadEntry, RangeIter};
pub use key::{KeyComparator, OrdComparator};
pub use pageinspect::{
    FLAG_BUCKET, FLAG_DIRECTORY, FLAG_FREE, FLAG_INTERNAL, FLAG_LEAF, FLAG_OVERFLOW, FLAG_PAYLOAD,
    FLAG_PENDING, FLAG_POSTING, FLAG_SUMMARY, IndexItem, IndexStat, PageHeaderInfo, PageInspect,
};
pub use spgist::{
    PointBoxKey, PointBoxOpClass, SpGistIndex, SpGistKey, SpGistMatch, SpGistOp, SpGistOpClass,
    SpGistSplit, spgist_query,
};
pub use stats::{
    BTreeStats, BloatEstimate, BloomStats, BrinStats, GinStats, GistStats, HashStats, IndexReport,
    IndexStatistics, SpGistStats, render_index_report,
};
pub use tid::Tid;
