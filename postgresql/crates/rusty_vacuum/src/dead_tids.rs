//! Bounded storage for the tuple identifiers vacuum proves dead.
//!
//! A vacuum pass can find far more dead tuples than it may keep in memory.
//! [`DeadTidStore`] enforces a `maintenance_work_mem`-style byte budget: once
//! the in-memory set reaches it, the set is written to a spill file as
//! little-endian `u64`s and cleared, so the collection never grows past the
//! budget. [`DeadTidStore::finish`] merges the spilled batches with the
//! remaining in-memory entries into a sorted, deduplicated [`DeadTids`].
//!
//! A budget of zero means "unlimited" and never spills.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};

use crate::error::VacuumError;
use crate::index_vacuum::IndexTid;

/// Estimated bytes of bookkeeping per in-memory entry, on top of the 8-byte
/// tuple identifier itself.
const ENTRY_OVERHEAD: usize = 24;

/// Bytes charged for one in-memory dead TID.
const ENTRY_SIZE: usize = std::mem::size_of::<IndexTid>() + ENTRY_OVERHEAD;

/// Counters describing how a [`DeadTidStore`] held its entries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeadTidStats {
    /// Entries currently held in memory.
    pub in_memory: u64,
    /// Entries written to the spill file so far.
    pub spilled: u64,
    /// Number of spill batches written.
    pub spill_batches: u64,
    /// Bytes written to the spill file.
    pub spill_bytes: u64,
    /// The memory budget in bytes (zero means unlimited).
    pub budget_bytes: usize,
}

/// A collection of dead tuple identifiers that spills to disk when it exceeds
/// its memory budget.
#[derive(Debug)]
pub struct DeadTidStore {
    budget_bytes: usize,
    spill_path: PathBuf,
    memory: BTreeSet<IndexTid>,
    spilled: u64,
    spill_batches: u64,
    spill_bytes: u64,
}

impl DeadTidStore {
    /// Creates an empty store with `budget_bytes` of memory budget and a spill
    /// file at `spill_path`.
    ///
    /// The spill file is only created when the budget is exceeded, and is
    /// removed by [`finish`](Self::finish).
    #[must_use]
    pub fn new(budget_bytes: usize, spill_path: impl Into<PathBuf>) -> Self {
        Self {
            budget_bytes,
            spill_path: spill_path.into(),
            memory: BTreeSet::new(),
            spilled: 0,
            spill_batches: 0,
            spill_bytes: 0,
        }
    }

    /// Records one dead tuple identifier.
    ///
    /// Duplicates already held in memory are ignored. When the budget is
    /// reached, the in-memory set is spilled first.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError::Storage`] when the spill file cannot be written.
    pub fn insert(&mut self, tid: IndexTid) -> Result<(), VacuumError> {
        if self.memory.contains(&tid) {
            return Ok(());
        }
        if self.budget_bytes > 0 {
            let capacity = (self.budget_bytes / ENTRY_SIZE).max(1);
            if self.memory.len() >= capacity {
                self.spill_memory()?;
            }
        }
        self.memory.insert(tid);
        Ok(())
    }

    /// Total number of entries held, in memory or spilled.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.spilled + self.memory.len() as u64
    }

    /// Returns `true` when nothing was collected.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns `true` once at least one spill batch was written.
    #[must_use]
    pub fn spilled(&self) -> bool {
        self.spill_batches > 0
    }

    /// Returns the spill file path.
    #[must_use]
    pub fn spill_path(&self) -> &Path {
        &self.spill_path
    }

    /// Returns the current counters.
    #[must_use]
    pub fn stats(&self) -> DeadTidStats {
        DeadTidStats {
            in_memory: self.memory.len() as u64,
            spilled: self.spilled,
            spill_batches: self.spill_batches,
            spill_bytes: self.spill_bytes,
            budget_bytes: self.budget_bytes,
        }
    }

    /// Merges the spilled batches with the in-memory set and returns the
    /// sorted, deduplicated result.
    ///
    /// The spill file is removed and the store is reset.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError::Storage`] when the spill file cannot be read or
    /// removed.
    pub fn finish(&mut self) -> Result<DeadTids, VacuumError> {
        let mut tids = Vec::new();
        if self.spilled > 0 {
            let mut reader = BufReader::new(File::open(&self.spill_path)?);
            let mut buffer = [0u8; 8];
            loop {
                match reader.read_exact(&mut buffer) {
                    Ok(()) => tids.push(IndexTid::new(u64::from_le_bytes(buffer))),
                    Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => break,
                    Err(err) => return Err(err.into()),
                }
            }
        }
        tids.extend(self.memory.iter().copied());
        tids.sort_unstable();
        tids.dedup();
        if self.spilled > 0 {
            match std::fs::remove_file(&self.spill_path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
        self.memory.clear();
        self.spilled = 0;
        self.spill_batches = 0;
        self.spill_bytes = 0;
        Ok(DeadTids { tids })
    }

    fn spill_memory(&mut self) -> Result<(), VacuumError> {
        if self.memory.is_empty() {
            return Ok(());
        }
        let mut bytes = Vec::with_capacity(self.memory.len() * 8);
        for tid in &self.memory {
            bytes.extend_from_slice(&tid.raw().to_le_bytes());
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.spill_path)?;
        file.write_all(&bytes)?;
        file.flush()?;
        self.spilled += self.memory.len() as u64;
        self.spill_batches += 1;
        self.spill_bytes += bytes.len() as u64;
        self.memory.clear();
        Ok(())
    }
}

/// A sorted, deduplicated set of dead tuple identifiers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeadTids {
    tids: Vec<IndexTid>,
}

impl DeadTids {
    /// Builds a set from arbitrary identifiers, sorting and deduplicating
    /// them.
    #[must_use]
    pub fn new(mut tids: Vec<IndexTid>) -> Self {
        tids.sort_unstable();
        tids.dedup();
        Self { tids }
    }

    /// Number of identifiers.
    #[must_use]
    pub fn len(&self) -> usize {
        self.tids.len()
    }

    /// Returns `true` when the set is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tids.is_empty()
    }

    /// Returns `true` when `tid` is in the set, by binary search.
    #[must_use]
    pub fn contains(&self, tid: IndexTid) -> bool {
        self.tids.binary_search(&tid).is_ok()
    }

    /// Iterates over the identifiers in ascending order.
    pub fn iter(&self) -> impl Iterator<Item = IndexTid> + '_ {
        self.tids.iter().copied()
    }

    /// Returns the identifiers as a sorted slice.
    #[must_use]
    pub fn as_slice(&self) -> &[IndexTid] {
        &self.tids
    }

    /// Copies the identifiers into a `BTreeSet`.
    #[must_use]
    pub fn to_set(&self) -> BTreeSet<IndexTid> {
        self.tids.iter().copied().collect()
    }

    /// Returns the identifiers as an owned vector.
    #[must_use]
    pub fn to_vec(&self) -> Vec<IndexTid> {
        self.tids.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::{DeadTidStore, DeadTids};
    use crate::index_vacuum::IndexTid;
    use crate::test_support::TempDir;

    fn tid(raw: u64) -> IndexTid {
        IndexTid::new(raw)
    }

    #[test]
    fn a_generous_budget_never_spills() {
        let dir = TempDir::new("dead_tids_memory");
        let mut store = DeadTidStore::new(1 << 20, dir.join("dead"));
        for raw in 0..100 {
            store.insert(tid(raw)).unwrap();
        }
        assert!(!store.spilled());
        assert_eq!(store.len(), 100);
        let stats = store.stats();
        assert_eq!(stats.spilled, 0);
        assert_eq!(stats.in_memory, 100);
        let finished = store.finish().unwrap();
        assert_eq!(finished.len(), 100);
    }

    #[test]
    fn a_tiny_budget_spills_to_disk() {
        let dir = TempDir::new("dead_tids_spill");
        let spill = dir.join("dead");
        let mut store = DeadTidStore::new(1, &spill);
        for raw in 0..50 {
            store.insert(tid(raw)).unwrap();
        }
        assert!(store.spilled());
        let stats = store.stats();
        assert!(stats.spilled > 0);
        assert!(stats.spill_bytes > 0);
        assert!(spill.exists());
        let finished = store.finish().unwrap();
        assert_eq!(finished.len(), 50);
        assert!(!spill.exists(), "finish removes the spill file");
    }

    #[test]
    fn spilled_and_in_memory_entries_merge_sorted_and_deduplicated() {
        let dir = TempDir::new("dead_tids_merge");
        let mut store = DeadTidStore::new(1, dir.join("dead"));
        for raw in [9u64, 3, 7, 3, 1, 9, 5] {
            store.insert(tid(raw)).unwrap();
        }
        let finished = store.finish().unwrap();
        assert_eq!(
            finished.to_vec(),
            vec![tid(1), tid(3), tid(5), tid(7), tid(9)]
        );
        assert!(finished.contains(tid(5)));
        assert!(!finished.contains(tid(4)));
    }

    #[test]
    fn an_empty_store_finishes_empty() {
        let dir = TempDir::new("dead_tids_empty");
        let mut store = DeadTidStore::new(0, dir.join("dead"));
        assert!(store.is_empty());
        let finished = store.finish().unwrap();
        assert!(finished.is_empty());
    }

    #[test]
    fn dead_tids_expose_slice_iter_and_set() {
        let set = DeadTids::new(vec![tid(4), tid(2), tid(4), tid(8)]);
        assert_eq!(set.len(), 3);
        assert_eq!(set.as_slice(), &[tid(2), tid(4), tid(8)]);
        assert_eq!(set.iter().collect::<Vec<_>>(), set.to_vec());
        assert_eq!(set.to_set().len(), 3);
        assert_eq!(DeadTids::default().len(), 0);
    }
}
