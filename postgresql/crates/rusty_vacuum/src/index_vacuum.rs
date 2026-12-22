//! Removing dead heap tuple identifiers from indexes.
//!
//! The heap pass of vacuum collects the tuple identifiers it proved dead. Each
//! index on the relation then drops the entries that point at those
//! identifiers through the [`IndexVacuum`] trait. B-tree and hash indexes
//! implement it; the GIN integration is a documented stub because GIN owns its
//! own posting-list vacuum entry point.
//!
//! Index tuple identifiers are opaque 64-bit values owned by the heap. This
//! crate packs a heap [`Tid`](rusty_heap::Tid) into one with [`index_tid`] and
//! unpacks it again with [`heap_tid`].

use std::collections::BTreeSet;

use rusty_heap::Tid as HeapTid;
use rusty_index::{
    BTreeIndex, GinIndex, HashIndex, IndexError, IndexKind, KeyComparator, MAX_KEY_SIZE, Tid,
};

use crate::error::VacuumError;

/// The tuple identifier type stored inside an index.
pub type IndexTid = Tid;

/// Packs a heap tuple identifier into the opaque value an index stores.
///
/// The block number occupies the high 32 bits and the line pointer index the
/// low 16 bits, so the encoding is stable across a vacuum that renumbers line
/// pointers.
#[must_use]
pub fn index_tid(tid: HeapTid) -> IndexTid {
    IndexTid::new((u64::from(tid.block()) << 16) | u64::from(tid.offset()))
}

/// Unpacks an index tuple identifier back into `(block, offset)`.
#[must_use]
pub fn heap_tid(tid: IndexTid) -> (u32, u16) {
    let raw = tid.raw();
    let block = u32::try_from(raw >> 16).unwrap_or(u32::MAX);
    let offset = u16::try_from(raw & 0xFFFF).unwrap_or(u16::MAX);
    (block, offset)
}

/// An index that can drop entries pointing at dead heap tuples.
pub trait IndexVacuum {
    /// Returns the access method of this index.
    fn index_kind(&self) -> IndexKind;

    /// Removes every entry whose tuple identifier is in `dead` and returns how
    /// many entries were removed.
    ///
    /// `key_hints` lists candidate keys for access methods that cannot
    /// enumerate their entries themselves; access methods that can walk their
    /// own structure ignore it.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError::Index`] when the index cannot be read or written,
    /// or when the access method does not support vacuum through this trait.
    fn vacuum(
        &mut self,
        dead: &BTreeSet<IndexTid>,
        key_hints: &[Vec<u8>],
    ) -> Result<u64, VacuumError>;
}

impl<C: KeyComparator> IndexVacuum for BTreeIndex<C> {
    fn index_kind(&self) -> IndexKind {
        IndexKind::BTree
    }

    fn vacuum(
        &mut self,
        dead: &BTreeSet<IndexTid>,
        _key_hints: &[Vec<u8>],
    ) -> Result<u64, VacuumError> {
        if dead.is_empty() {
            return Ok(0);
        }
        let end = vec![0xFFu8; MAX_KEY_SIZE];
        let entries = self
            .range(&[], &end)?
            .collect::<Result<Vec<(Vec<u8>, Tid)>, IndexError>>()?;
        let mut removed = 0;
        for (key, tid) in entries {
            if dead.contains(&tid) && self.delete(&key, tid)? {
                removed += 1;
            }
        }
        Ok(removed)
    }
}

impl IndexVacuum for HashIndex {
    fn index_kind(&self) -> IndexKind {
        IndexKind::Hash
    }

    fn vacuum(
        &mut self,
        dead: &BTreeSet<IndexTid>,
        key_hints: &[Vec<u8>],
    ) -> Result<u64, VacuumError> {
        let mut removed = 0;
        for key in key_hints {
            let tids = self.search(key)?;
            for tid in tids {
                if dead.contains(&tid) && self.delete(key, tid)? {
                    removed += 1;
                }
            }
        }
        Ok(removed)
    }
}

impl IndexVacuum for GinIndex {
    fn index_kind(&self) -> IndexKind {
        IndexKind::Gin
    }

    fn vacuum(
        &mut self,
        _dead: &BTreeSet<IndexTid>,
        _key_hints: &[Vec<u8>],
    ) -> Result<u64, VacuumError> {
        Err(VacuumError::Index(IndexError::Unsupported(
            "GIN vacuum is not driven through IndexVacuum; use GinIndex::vacuum".into(),
        )))
    }
}

/// Runs the index vacuum step over every index in `indexes`.
///
/// Returns the total number of removed entries.
///
/// # Errors
///
/// Returns the first error reported by an index.
pub fn vacuum_indexes(
    indexes: &mut [&mut dyn IndexVacuum],
    dead: &BTreeSet<IndexTid>,
    key_hints: &[Vec<u8>],
) -> Result<u64, VacuumError> {
    let mut removed = 0;
    for index in indexes {
        removed += index.vacuum(dead, key_hints)?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::{heap_tid, index_tid};
    use rusty_heap::Tid as HeapTid;
    use rusty_index::Tid;

    #[test]
    fn heap_and_index_tids_roundtrip() {
        for (block, offset) in [(0u32, 0u16), (1, 7), (42, 1000), (u32::MAX, u16::MAX)] {
            let heap = HeapTid::new(block, offset);
            let index = index_tid(heap);
            assert_eq!(index.raw(), (u64::from(block) << 16) | u64::from(offset));
            assert_eq!(heap_tid(index), (block, offset));
            assert_ne!(index, Tid::INVALID);
        }
    }
}
