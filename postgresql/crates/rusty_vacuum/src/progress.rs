//! Lock-free vacuum progress shared with monitoring code.
//!
//! [`VacuumProgress`] keeps its counters in atomics, so a server can read a
//! consistent-enough snapshot from another thread while the vacuum worker
//! updates it. The worker moves the phase from heap scanning to index vacuum
//! to heap truncation and finally to done.

use std::fmt;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

/// Stage of a vacuum run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VacuumPhase {
    /// Scanning heap pages.
    #[default]
    ScanningHeap,
    /// Removing dead entries from indexes.
    VacuumingIndexes,
    /// Truncating empty heap pages.
    TruncatingHeap,
    /// The run finished.
    Done,
}

impl VacuumPhase {
    /// Returns the numeric encoding stored in the atomic.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::ScanningHeap => 0,
            Self::VacuumingIndexes => 1,
            Self::TruncatingHeap => 2,
            Self::Done => 3,
        }
    }

    /// Decodes the numeric encoding; unknown values read as [`Self::Done`].
    #[must_use]
    pub const fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::ScanningHeap,
            1 => Self::VacuumingIndexes,
            2 => Self::TruncatingHeap,
            _ => Self::Done,
        }
    }
}

impl fmt::Display for VacuumPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ScanningHeap => "scanning heap",
            Self::VacuumingIndexes => "vacuuming indexes",
            Self::TruncatingHeap => "truncating heap",
            Self::Done => "done",
        })
    }
}

/// A point-in-time copy of [`VacuumProgress`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VacuumProgressSnapshot {
    /// Current phase.
    pub phase: VacuumPhase,
    /// Heap blocks the pass will examine.
    pub heap_blocks_total: u64,
    /// Heap blocks examined so far.
    pub heap_blocks_done: u64,
    /// Indexes the index step will process.
    pub index_total: u64,
    /// Indexes processed so far.
    pub index_done: u64,
    /// Dead tuple identifiers collected.
    pub dead_tids: u64,
    /// Bytes attributed to dead tuples.
    pub dead_bytes: u64,
}

impl VacuumProgressSnapshot {
    /// Fraction of heap blocks examined, in `0.0..=1.0`.
    #[must_use]
    pub fn heap_fraction(&self) -> f64 {
        if self.heap_blocks_total == 0 {
            0.0
        } else {
            self.heap_blocks_done as f64 / self.heap_blocks_total as f64
        }
    }

    /// Fraction of indexes processed, in `0.0..=1.0`.
    #[must_use]
    pub fn index_fraction(&self) -> f64 {
        if self.index_total == 0 {
            0.0
        } else {
            self.index_done as f64 / self.index_total as f64
        }
    }
}

/// Atomic counters of one vacuum run.
#[derive(Debug, Default)]
pub struct VacuumProgress {
    phase: AtomicU8,
    heap_blocks_total: AtomicU64,
    heap_blocks_done: AtomicU64,
    index_total: AtomicU64,
    index_done: AtomicU64,
    dead_tids: AtomicU64,
    dead_bytes: AtomicU64,
}

impl VacuumProgress {
    /// Creates a progress record in the heap-scanning phase.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the current phase.
    #[must_use]
    pub fn phase(&self) -> VacuumPhase {
        VacuumPhase::from_u8(self.phase.load(Ordering::Acquire))
    }

    /// Records a new phase.
    pub fn set_phase(&self, phase: VacuumPhase) {
        self.phase.store(phase.as_u8(), Ordering::Release);
    }

    /// Announces the number of heap blocks to scan.
    pub fn begin_heap(&self, blocks: u32) {
        self.heap_blocks_total
            .store(u64::from(blocks), Ordering::Relaxed);
        self.heap_blocks_done.store(0, Ordering::Relaxed);
        self.set_phase(VacuumPhase::ScanningHeap);
    }

    /// Records one examined heap block.
    pub fn heap_block_done(&self) {
        self.heap_blocks_done.fetch_add(1, Ordering::Relaxed);
    }

    /// Marks the heap scan complete.
    pub fn finish_heap(&self) {
        let total = self.heap_blocks_total.load(Ordering::Relaxed);
        self.heap_blocks_done.store(total, Ordering::Relaxed);
    }

    /// Announces the number of indexes to process.
    pub fn begin_indexes(&self, count: usize) {
        self.index_total
            .store(u64::try_from(count).unwrap_or(u64::MAX), Ordering::Relaxed);
        self.index_done.store(0, Ordering::Relaxed);
        self.set_phase(VacuumPhase::VacuumingIndexes);
    }

    /// Records one processed index.
    pub fn index_finished(&self) {
        self.index_done.fetch_add(1, Ordering::Relaxed);
    }

    /// Records dead tuple identifiers and their bytes.
    pub fn record_dead(&self, tids: u64, bytes: u64) {
        self.dead_tids.store(tids, Ordering::Relaxed);
        self.dead_bytes.store(bytes, Ordering::Relaxed);
    }

    /// Returns the number of heap blocks to scan.
    #[must_use]
    pub fn heap_blocks_total(&self) -> u64 {
        self.heap_blocks_total.load(Ordering::Relaxed)
    }

    /// Returns the number of heap blocks examined.
    #[must_use]
    pub fn heap_blocks_done(&self) -> u64 {
        self.heap_blocks_done.load(Ordering::Relaxed)
    }

    /// Returns the number of indexes to process.
    #[must_use]
    pub fn index_total(&self) -> u64 {
        self.index_total.load(Ordering::Relaxed)
    }

    /// Returns the number of indexes processed.
    #[must_use]
    pub fn index_done(&self) -> u64 {
        self.index_done.load(Ordering::Relaxed)
    }

    /// Returns the number of dead tuple identifiers collected.
    #[must_use]
    pub fn dead_tids(&self) -> u64 {
        self.dead_tids.load(Ordering::Relaxed)
    }

    /// Returns the bytes attributed to dead tuples.
    #[must_use]
    pub fn dead_bytes(&self) -> u64 {
        self.dead_bytes.load(Ordering::Relaxed)
    }

    /// Copies every counter into a plain snapshot.
    #[must_use]
    pub fn snapshot(&self) -> VacuumProgressSnapshot {
        VacuumProgressSnapshot {
            phase: self.phase(),
            heap_blocks_total: self.heap_blocks_total(),
            heap_blocks_done: self.heap_blocks_done(),
            index_total: self.index_total(),
            index_done: self.index_done(),
            dead_tids: self.dead_tids(),
            dead_bytes: self.dead_bytes(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{VacuumPhase, VacuumProgress};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn phases_roundtrip_through_atomics() {
        let progress = VacuumProgress::new();
        assert_eq!(progress.phase(), VacuumPhase::ScanningHeap);
        for phase in [
            VacuumPhase::VacuumingIndexes,
            VacuumPhase::TruncatingHeap,
            VacuumPhase::Done,
        ] {
            progress.set_phase(phase);
            assert_eq!(progress.phase(), phase);
        }
        assert_eq!(VacuumPhase::from_u8(9), VacuumPhase::Done);
        assert_eq!(VacuumPhase::ScanningHeap.to_string(), "scanning heap");
    }

    #[test]
    fn counters_are_updated_and_read_from_another_thread() {
        let progress = Arc::new(VacuumProgress::new());
        let reader = {
            let progress = Arc::clone(&progress);
            thread::spawn(move || {
                for _ in 0..1_000 {
                    if progress.phase() == VacuumPhase::TruncatingHeap {
                        return progress.snapshot();
                    }
                    thread::sleep(Duration::from_millis(1));
                }
                progress.snapshot()
            })
        };
        progress.begin_heap(10);
        for _ in 0..10 {
            progress.heap_block_done();
        }
        progress.finish_heap();
        progress.begin_indexes(2);
        progress.index_finished();
        progress.index_finished();
        progress.record_dead(3, 300);
        progress.set_phase(VacuumPhase::TruncatingHeap);
        let snapshot = reader.join().unwrap();
        assert_eq!(snapshot.phase, VacuumPhase::TruncatingHeap);
        assert_eq!(snapshot.heap_blocks_total, 10);
        assert_eq!(snapshot.heap_blocks_done, 10);
        assert_eq!(snapshot.heap_fraction(), 1.0);
        assert_eq!(snapshot.index_total, 2);
        assert_eq!(snapshot.index_done, 2);
        assert_eq!(snapshot.index_fraction(), 1.0);
        assert_eq!(snapshot.dead_tids, 3);
        assert_eq!(snapshot.dead_bytes, 300);
    }
}
