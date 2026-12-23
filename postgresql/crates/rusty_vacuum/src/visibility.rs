//! Visibility-map helpers for vacuum and index-only scans.
//!
//! Vacuum marks a page all-visible when every tuple on it is visible to every
//! snapshot. An index-only scan can then return index entries that point at
//! such a page without visiting the heap at all; entries pointing anywhere
//! else still need a heap fetch to confirm visibility.
//!
//! [`index_only_scan`] performs that classification for one index key and
//! reports how many heap fetches the scan avoided.

use rusty_heap::vm::VisibilityMap;
use rusty_index::IndexAm;

use crate::error::VacuumError;
use crate::index_vacuum::{IndexTid, heap_tid};

/// Outcome of an index-only scan for one key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexOnlyScanResult {
    /// Matching tuple identifiers, in index order.
    pub tids: Vec<IndexTid>,
    /// Entries whose heap page was not all-visible and needed a heap fetch.
    pub heap_fetches: u64,
    /// Entries served from the index because their heap page was all-visible.
    pub index_only_hits: u64,
}

impl IndexOnlyScanResult {
    /// Number of matching entries.
    #[must_use]
    pub fn tuples_returned(&self) -> usize {
        self.tids.len()
    }

    /// Fraction of matching entries that avoided a heap fetch.
    #[must_use]
    pub fn index_only_fraction(&self) -> f64 {
        let total = self.heap_fetches + self.index_only_hits;
        if total == 0 {
            0.0
        } else {
            self.index_only_hits as f64 / total as f64
        }
    }
}

/// Returns the fraction of `total_blocks` marked all-visible.
#[must_use]
pub fn visible_fraction(visibility: &VisibilityMap, total_blocks: u32) -> f64 {
    if total_blocks == 0 {
        0.0
    } else {
        visibility.len() as f64 / f64::from(total_blocks)
    }
}

/// Searches `key` and classifies every matching entry against `visibility`.
///
/// Entries on all-visible pages are index-only hits; the rest are counted as
/// heap fetches. Every matching entry is returned so a caller that does fetch
/// the heap can still use the result.
///
/// # Errors
///
/// Returns [`VacuumError::Index`] when the index cannot be searched.
pub fn index_only_scan(
    index: &mut dyn IndexAm,
    key: &[u8],
    visibility: &VisibilityMap,
) -> Result<IndexOnlyScanResult, VacuumError> {
    let tids = index.search(key)?;
    let mut result = IndexOnlyScanResult {
        tids: Vec::with_capacity(tids.len()),
        heap_fetches: 0,
        index_only_hits: 0,
    };
    for tid in tids {
        let (block, _offset) = heap_tid(tid);
        if visibility.is_visible(block) {
            result.index_only_hits += 1;
        } else {
            result.heap_fetches += 1;
        }
        result.tids.push(tid);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::{index_only_scan, visible_fraction};
    use crate::index_vacuum::index_tid;
    use crate::test_support::TempDir;
    use rusty_heap::{Tid as HeapTid, vm::VisibilityMap};
    use rusty_index::BTreeIndex;

    fn index(dir: &TempDir) -> BTreeIndex {
        let mut index: BTreeIndex = BTreeIndex::create(dir.join("btree"), false).unwrap();
        index.insert(b"a", index_tid(HeapTid::new(0, 1))).unwrap();
        index.insert(b"a", index_tid(HeapTid::new(1, 2))).unwrap();
        index.insert(b"b", index_tid(HeapTid::new(0, 3))).unwrap();
        index
    }

    #[test]
    fn visible_fraction_counts_marked_blocks() {
        let mut visibility = VisibilityMap::new();
        assert_eq!(visible_fraction(&visibility, 4), 0.0);
        assert_eq!(visible_fraction(&visibility, 0), 0.0);
        visibility.set_visible(0);
        visibility.set_visible(2);
        assert_eq!(visible_fraction(&visibility, 4), 0.5);
    }

    #[test]
    fn index_only_scan_skips_visible_pages() {
        let dir = TempDir::new("index_only");
        let mut index = index(&dir);
        let mut visibility = VisibilityMap::new();
        visibility.set_visible(0);
        let result = index_only_scan(&mut index, b"a", &visibility).unwrap();
        assert_eq!(result.tuples_returned(), 2);
        assert_eq!(result.index_only_hits, 1);
        assert_eq!(result.heap_fetches, 1);
        assert_eq!(result.index_only_fraction(), 0.5);
    }

    #[test]
    fn index_only_scan_without_visibility_fetches_every_page() {
        let dir = TempDir::new("index_only_empty_vm");
        let mut index = index(&dir);
        let visibility = VisibilityMap::new();
        let result = index_only_scan(&mut index, b"a", &visibility).unwrap();
        assert_eq!(result.heap_fetches, 2);
        assert_eq!(result.index_only_hits, 0);
        assert_eq!(result.index_only_fraction(), 0.0);
    }

    #[test]
    fn index_only_scan_of_a_missing_key_is_empty() {
        let dir = TempDir::new("index_only_missing");
        let mut index = index(&dir);
        let visibility = VisibilityMap::new();
        let result = index_only_scan(&mut index, b"zzz", &visibility).unwrap();
        assert!(result.tids.is_empty());
        assert_eq!(result.index_only_fraction(), 0.0);
    }
}
