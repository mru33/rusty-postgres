//! The common access-method surface shared by every index type.
//!
//! The concrete indexes keep their own richer APIs ([`BTreeIndex::range`],
//! [`HashIndex::len`], [`BrinIndex::range_scan`], ...), while [`IndexAm`] gives
//! callers a uniform way to drive an index when they do not care which
//! structure is underneath. Implementations forward to their inherent methods,
//! so using the trait never changes the behaviour of the concrete type.

use crate::{IndexError, Tid};

/// Identifies the on-disk access method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IndexKind {
    /// An ordered B-tree.
    BTree,
    /// A bucketed hash table.
    Hash,
    /// A block-range summary index.
    Brin,
    /// An inverted index with posting lists.
    Gin,
    /// A generalised search tree.
    Gist,
    /// A space-partitioned search tree.
    SpGist,
    /// A signature-based Bloom index.
    Bloom,
}

impl IndexKind {
    /// Returns a short lowercase name such as `"btree"`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BTree => "btree",
            Self::Hash => "hash",
            Self::Brin => "brin",
            Self::Gin => "gin",
            Self::Gist => "gist",
            Self::SpGist => "spgist",
            Self::Bloom => "bloom",
        }
    }
}

/// The operations every index access method exposes.
///
/// The exact meaning of a result depends on the index kind. In particular a
/// BRIN index is lossy: its [`search`](IndexAm::search) returns candidate heap
/// blocks rather than exact tuple identifiers, so callers must recheck every
/// candidate against the heap.
pub trait IndexAm {
    /// Inserts one `(key, tid)` entry and reports whether it was stored.
    ///
    /// # Errors
    ///
    /// Returns an [`IndexError`] when the key is invalid or the index cannot be
    /// read or written.
    fn insert(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError>;

    /// Returns the tuple identifiers (or, for BRIN, candidate heap blocks)
    /// associated with `key`.
    ///
    /// # Errors
    ///
    /// Returns an [`IndexError`] when the key is invalid or the index cannot be
    /// read.
    fn search(&mut self, key: &[u8]) -> Result<Vec<Tid>, IndexError>;

    /// Deletes one matching entry and reports whether anything was removed.
    ///
    /// # Errors
    ///
    /// Returns an [`IndexError`] when the key is invalid, the access method
    /// cannot support deletion, or the index cannot be read or written.
    fn delete(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError>;

    /// Validates every structural invariant of the index.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] describing the first violated
    /// invariant, or [`IndexError::Storage`] on I/O failure.
    fn check(&mut self) -> Result<(), IndexError>;

    /// Returns the access method of this index.
    fn kind(&self) -> IndexKind;
}
