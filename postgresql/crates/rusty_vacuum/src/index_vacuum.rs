//! Removing dead heap tuple identifiers from indexes.
//!
//! The heap pass of vacuum collects the tuple identifiers it proved dead. Each
//! index on the relation then drops the entries that point at those
//! identifiers through the [`IndexVacuum`] trait. B-tree and hash indexes
//! implement it; the GIN integration is a documented stub because GIN owns its
//! own posting-list vacuum entry point.
//!
//! [`vacuum_indexes_parallel`] distributes disjoint index sets over worker
//! threads with [`std::thread::scope`], so every worker has exclusive access to
//! the indexes it vacuums, and the coordinator merges their statistics.
//!
//! Index tuple identifiers are opaque 64-bit values owned by the heap. This
//! crate packs a heap [`Tid`](rusty_heap::Tid) into one with [`index_tid`] and
//! unpacks it again with [`heap_tid`].

use std::collections::BTreeSet;
use std::thread;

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
///
/// The `Send` bound lets a coordinator hand disjoint indexes to worker
/// threads.
pub trait IndexVacuum: Send {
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

    /// Returns the number of live entries the access method currently holds.
    ///
    /// The default reports zero, which means "not exposed by this access
    /// method"; B-tree and hash override it.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError::Index`] when the index cannot be read.
    fn entry_count(&mut self) -> Result<u64, VacuumError> {
        Ok(0)
    }
}

impl<C: KeyComparator + Send> IndexVacuum for BTreeIndex<C> {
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

    fn entry_count(&mut self) -> Result<u64, VacuumError> {
        Ok(self.len()?)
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

    fn entry_count(&mut self) -> Result<u64, VacuumError> {
        Ok(self.len())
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

/// Bloat counters of one index after vacuum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexVacuumStats {
    /// Access method of the index.
    pub kind: IndexKind,
    /// Entries removed because their heap tuple was dead.
    pub dead_entries: u64,
    /// Entries still live after the vacuum.
    pub live_entries: u64,
}

impl IndexVacuumStats {
    /// Total entries seen, live plus dead.
    #[must_use]
    pub fn total_entries(&self) -> u64 {
        self.live_entries.saturating_add(self.dead_entries)
    }

    /// Fraction of entries that were dead, in percent.
    #[must_use]
    pub fn dead_percent(&self) -> f64 {
        let total = self.total_entries();
        if total == 0 {
            0.0
        } else {
            self.dead_entries as f64 / total as f64 * 100.0
        }
    }
}

/// Aggregate result of a serial or parallel index vacuum.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParallelVacuumStats {
    /// Number of worker partitions that ran.
    pub workers: usize,
    /// Per-index counters, in index order.
    pub indexes: Vec<IndexVacuumStats>,
}

impl ParallelVacuumStats {
    /// Total entries removed across every index.
    #[must_use]
    pub fn removed_entries(&self) -> u64 {
        self.indexes.iter().map(|index| index.dead_entries).sum()
    }

    /// Total live entries across every index.
    #[must_use]
    pub fn live_entries(&self) -> u64 {
        self.indexes.iter().map(|index| index.live_entries).sum()
    }

    /// Total entries seen across every index.
    #[must_use]
    pub fn total_entries(&self) -> u64 {
        self.indexes
            .iter()
            .map(IndexVacuumStats::total_entries)
            .sum()
    }

    /// Fraction of entries that were dead, in percent.
    #[must_use]
    pub fn dead_percent(&self) -> f64 {
        let total = self.total_entries();
        if total == 0 {
            0.0
        } else {
            self.removed_entries() as f64 / total as f64 * 100.0
        }
    }
}

/// Runs the index vacuum step over every index in `indexes` on one thread.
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

/// Runs the index vacuum step over disjoint index sets on up to `workers`
/// threads.
///
/// The indexes are split into contiguous chunks and every chunk is moved into
/// one scoped worker, which owns its indexes for the duration of the vacuum.
/// The coordinator joins the workers and concatenates their statistics in
/// index order. With one worker, or one index, the work runs on the calling
/// thread.
///
/// # Errors
///
/// Returns the first error reported by an index, or
/// [`VacuumError::Config`] when a worker panicked.
pub fn vacuum_indexes_parallel(
    indexes: &mut [&mut dyn IndexVacuum],
    dead: &BTreeSet<IndexTid>,
    key_hints: &[Vec<u8>],
    workers: usize,
) -> Result<ParallelVacuumStats, VacuumError> {
    let index_count = indexes.len();
    if index_count == 0 {
        return Ok(ParallelVacuumStats::default());
    }
    let workers = workers.clamp(1, index_count);
    if workers == 1 {
        let mut stats = Vec::with_capacity(index_count);
        for index in indexes {
            stats.push(vacuum_one(index, dead, key_hints)?);
        }
        return Ok(ParallelVacuumStats {
            workers: 1,
            indexes: stats,
        });
    }
    let chunk_size = index_count.div_ceil(workers);
    let planned = index_count.div_ceil(chunk_size);
    let stats = thread::scope(|scope| {
        let mut handles = Vec::new();
        for chunk in indexes.chunks_mut(chunk_size) {
            handles.push(scope.spawn(move || {
                let mut stats = Vec::with_capacity(chunk.len());
                for index in chunk {
                    stats.push(vacuum_one(index, dead, key_hints)?);
                }
                Ok::<_, VacuumError>(stats)
            }));
        }
        let mut all = Vec::with_capacity(index_count);
        for handle in handles {
            match handle.join() {
                Ok(Ok(mut stats)) => all.append(&mut stats),
                Ok(Err(err)) => return Err(err),
                Err(_) => {
                    return Err(VacuumError::Config("index vacuum worker panicked".into()));
                }
            }
        }
        Ok(all)
    })?;
    Ok(ParallelVacuumStats {
        workers: planned,
        indexes: stats,
    })
}

fn vacuum_one(
    index: &mut &mut dyn IndexVacuum,
    dead: &BTreeSet<IndexTid>,
    key_hints: &[Vec<u8>],
) -> Result<IndexVacuumStats, VacuumError> {
    let kind = index.index_kind();
    let dead_entries = index.vacuum(dead, key_hints)?;
    let live_entries = index.entry_count()?;
    Ok(IndexVacuumStats {
        kind,
        dead_entries,
        live_entries,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        IndexVacuum, IndexVacuumStats, ParallelVacuumStats, heap_tid, index_tid,
        vacuum_indexes_parallel,
    };
    use crate::index_vacuum::IndexTid;
    use crate::test_support::TempDir;
    use rusty_heap::Tid as HeapTid;
    use rusty_index::{BTreeIndex, HashIndex, IndexKind};
    use std::collections::BTreeSet;

    fn entries(count: u64) -> Vec<(Vec<u8>, IndexTid)> {
        (0..count)
            .map(|raw| {
                (
                    format!("k{raw:02}").into_bytes(),
                    index_tid(HeapTid::new(0, raw as u16)),
                )
            })
            .collect()
    }

    fn btree(dir: &TempDir, name: &str, entries: &[(Vec<u8>, IndexTid)]) -> BTreeIndex {
        let mut index: BTreeIndex = BTreeIndex::create(dir.join(name), false).unwrap();
        for (key, tid) in entries {
            index.insert(key, *tid).unwrap();
        }
        index
    }

    fn dead_set(entries: &[(Vec<u8>, IndexTid)]) -> BTreeSet<IndexTid> {
        entries
            .iter()
            .enumerate()
            .filter(|(position, _)| position % 2 == 0)
            .map(|(_, (_, tid))| *tid)
            .collect()
    }

    #[test]
    fn heap_and_index_tids_roundtrip() {
        for (block, offset) in [(0u32, 0u16), (1, 7), (42, 1000), (u32::MAX, u16::MAX)] {
            let heap = HeapTid::new(block, offset);
            let index = index_tid(heap);
            assert_eq!(index.raw(), (u64::from(block) << 16) | u64::from(offset));
            assert_eq!(heap_tid(index), (block, offset));
            assert_ne!(index, rusty_index::Tid::INVALID);
        }
    }

    #[test]
    fn parallel_vacuum_matches_serial_results() {
        let dir = TempDir::new("parallel_equal");
        let entries = entries(8);
        let dead = dead_set(&entries);

        let mut s0 = btree(&dir, "s0", &entries);
        let mut s1 = btree(&dir, "s1", &entries);
        let mut s2 = btree(&dir, "s2", &entries);
        let mut s3 = btree(&dir, "s3", &entries);
        let mut serial_indexes: [&mut dyn IndexVacuum; 4] = [&mut s0, &mut s1, &mut s2, &mut s3];
        let serial_stats = vacuum_indexes_parallel(&mut serial_indexes, &dead, &[], 1).unwrap();

        let mut p0 = btree(&dir, "p0", &entries);
        let mut p1 = btree(&dir, "p1", &entries);
        let mut p2 = btree(&dir, "p2", &entries);
        let mut p3 = btree(&dir, "p3", &entries);
        let mut parallel_indexes: [&mut dyn IndexVacuum; 4] = [&mut p0, &mut p1, &mut p2, &mut p3];
        let parallel_stats = vacuum_indexes_parallel(&mut parallel_indexes, &dead, &[], 4).unwrap();

        assert_eq!(serial_stats.workers, 1);
        assert_eq!(parallel_stats.workers, 4);
        assert_eq!(serial_stats.indexes, parallel_stats.indexes);
        assert_eq!(serial_stats.removed_entries(), 16);
        assert_eq!(serial_stats.live_entries(), 16);
        assert_eq!(serial_stats.dead_percent(), 50.0);
    }

    #[test]
    fn worker_count_is_capped_by_the_index_count() {
        let dir = TempDir::new("parallel_workers");
        let entries = entries(4);
        let dead = BTreeSet::new();
        let mut first = btree(&dir, "a", &entries);
        let mut second = btree(&dir, "b", &entries);
        let mut many: [&mut dyn IndexVacuum; 2] = [&mut first, &mut second];
        let stats = vacuum_indexes_parallel(&mut many, &dead, &[], 16).unwrap();
        assert_eq!(stats.workers, 2);
        let mut only: [&mut dyn IndexVacuum; 1] = [&mut first];
        assert_eq!(
            vacuum_indexes_parallel(&mut only, &dead, &[], 4)
                .unwrap()
                .workers,
            1
        );
    }

    #[test]
    fn per_index_bloat_statistics_are_collected() {
        let dir = TempDir::new("parallel_bloat");
        let entries = entries(5);
        let dead = dead_set(&entries);
        let mut index = btree(&dir, "btree", &entries);
        let mut indexes: [&mut dyn IndexVacuum; 1] = [&mut index];
        let stats = vacuum_indexes_parallel(&mut indexes, &dead, &[], 2).unwrap();
        assert_eq!(stats.indexes.len(), 1);
        let entry = stats.indexes[0];
        assert_eq!(entry.kind, IndexKind::BTree);
        assert_eq!(entry.dead_entries, 3);
        assert_eq!(entry.live_entries, 2);
        assert_eq!(entry.total_entries(), 5);
        assert_eq!(entry.dead_percent(), 60.0);
    }

    #[test]
    fn hash_index_statistics_use_key_hints() {
        let dir = TempDir::new("parallel_hash");
        let mut hash = HashIndex::create(dir.join("hash"), false).unwrap();
        let tids = [
            index_tid(HeapTid::new(0, 1)),
            index_tid(HeapTid::new(0, 2)),
            index_tid(HeapTid::new(0, 3)),
        ];
        let keys = [b"a".to_vec(), b"b".to_vec(), b"c".to_vec()];
        for (key, tid) in keys.iter().zip(tids) {
            hash.insert(key, tid).unwrap();
        }
        let dead: BTreeSet<IndexTid> = [tids[0]].into_iter().collect();
        let mut indexes: [&mut dyn IndexVacuum; 1] = [&mut hash];
        let stats = vacuum_indexes_parallel(&mut indexes, &dead, &keys, 1).unwrap();
        assert_eq!(stats.indexes[0].kind, IndexKind::Hash);
        assert_eq!(stats.indexes[0].dead_entries, 1);
        assert_eq!(stats.indexes[0].live_entries, 2);
    }

    #[test]
    fn an_empty_index_set_reports_no_workers() {
        let mut empty: [&mut dyn IndexVacuum; 0] = [];
        let stats = vacuum_indexes_parallel(&mut empty, &BTreeSet::new(), &[], 8).unwrap();
        assert_eq!(stats, ParallelVacuumStats::default());
        assert_eq!(stats.workers, 0);
    }

    #[test]
    fn index_stats_handle_an_empty_index() {
        let stats = IndexVacuumStats {
            kind: IndexKind::BTree,
            dead_entries: 0,
            live_entries: 0,
        };
        assert_eq!(stats.total_entries(), 0);
        assert_eq!(stats.dead_percent(), 0.0);
    }
}
