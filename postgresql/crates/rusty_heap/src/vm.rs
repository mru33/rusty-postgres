//! The visibility map.
//!
//! PostgreSQL's visibility map has one bit per heap page for "all tuples are
//! visible to every snapshot" and another for "the page contains no dead
//! tuples". The heap uses the all-visible bit to let index-only scans skip the
//! heap. This implementation keeps the all-visible bits in memory for the
//! lifetime of the table handle: vacuum updates them and the executor can read
//! them. No `*.vm` fork is written.

use std::collections::BTreeSet;

/// The in-memory visibility map of one heap relation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VisibilityMap {
    all_visible: BTreeSet<u32>,
}

impl VisibilityMap {
    /// Creates an empty map.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks `block` as all-visible.
    pub fn set_visible(&mut self, block: u32) {
        self.all_visible.insert(block);
    }

    /// Clears the all-visible bit of `block`.
    pub fn clear(&mut self, block: u32) {
        self.all_visible.remove(&block);
    }

    /// Returns whether `block` is marked all-visible.
    #[must_use]
    pub fn is_visible(&self, block: u32) -> bool {
        self.all_visible.contains(&block)
    }

    /// Number of all-visible blocks.
    #[must_use]
    pub fn len(&self) -> usize {
        self.all_visible.len()
    }

    /// Returns `true` when no block is marked all-visible.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.all_visible.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::VisibilityMap;

    #[test]
    fn set_clear_and_query_bits() {
        let mut map = VisibilityMap::new();
        assert!(map.is_empty());
        map.set_visible(3);
        map.set_visible(7);
        map.set_visible(3);
        assert!(map.is_visible(3));
        assert!(map.is_visible(7));
        assert!(!map.is_visible(4));
        assert_eq!(map.len(), 2);
        map.clear(3);
        assert!(!map.is_visible(3));
        assert_eq!(map.len(), 1);
    }
}
