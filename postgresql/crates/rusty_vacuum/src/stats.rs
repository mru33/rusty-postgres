//! Counters collected by a vacuum pass.
//!
//! The heap keeps its own fine-grained counters in [`rusty_mvcc::VacuumStats`];
//! this type is the summary the vacuum driver returns to the server, with the
//! fields the caller needs to report progress and decide whether the horizon
//! moved.

/// Summary counters of one vacuum run over a relation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VacuumStats {
    /// Heap pages examined.
    pub pages_scanned: u64,
    /// Dead tuples removed from the heap.
    pub tuples_removed: u64,
    /// Tuples whose inserting transaction was frozen.
    pub tuples_frozen: u64,
    /// Empty pages removed from the end of the relation.
    pub pages_truncated: u32,
    /// Bytes reclaimed, counting dead tuple payloads and truncated pages.
    pub bytes_reclaimed: u64,
    /// Whether `relfrozenxid` advanced during this run.
    pub horizon_advanced: bool,
}

impl VacuumStats {
    /// Creates zeroed counters.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds another pass's counters into this one.
    pub fn merge(&mut self, other: &Self) {
        self.pages_scanned += other.pages_scanned;
        self.tuples_removed += other.tuples_removed;
        self.tuples_frozen += other.tuples_frozen;
        self.pages_truncated += other.pages_truncated;
        self.bytes_reclaimed += other.bytes_reclaimed;
        self.horizon_advanced |= other.horizon_advanced;
    }

    /// Returns `true` when nothing was scanned or changed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[cfg(test)]
mod tests {
    use super::VacuumStats;

    #[test]
    fn new_stats_are_empty() {
        let stats = VacuumStats::new();
        assert!(stats.is_empty());
        assert_eq!(stats, VacuumStats::default());
    }

    #[test]
    fn merge_accumulates_every_counter() {
        let mut left = VacuumStats {
            pages_scanned: 2,
            tuples_removed: 3,
            tuples_frozen: 4,
            pages_truncated: 1,
            bytes_reclaimed: 100,
            horizon_advanced: false,
        };
        let right = VacuumStats {
            pages_scanned: 5,
            tuples_removed: 7,
            tuples_frozen: 11,
            pages_truncated: 2,
            bytes_reclaimed: 200,
            horizon_advanced: true,
        };
        left.merge(&right);
        assert_eq!(left.pages_scanned, 7);
        assert_eq!(left.tuples_removed, 10);
        assert_eq!(left.tuples_frozen, 15);
        assert_eq!(left.pages_truncated, 3);
        assert_eq!(left.bytes_reclaimed, 300);
        assert!(left.horizon_advanced);
        assert!(!left.is_empty());
    }
}
