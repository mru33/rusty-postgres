//! Bounded, thread-safe allocation profiling.
//!
//! A [`Profiler`] records how many allocations and bytes come from each source
//! location. Recording is gated by an atomic flag, so a disabled profiler costs
//! one relaxed load. Counters are per callsite and updated with atomics, while
//! the callsite map is split into shards so unrelated callsites do not contend
//! on one lock.
//!
//! The callsite map is bounded. Once `capacity` distinct callsites have been
//! inserted, further callsites are charged to the overflow bucket at
//! [`OVERFLOW_LOCATION`]. The bucket keeps totals accurate at the cost of
//! losing the individual location.

use std::collections::HashMap;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

/// Number of independently locked callsite shards.
const SHARD_COUNT: usize = 16;

/// Callsite capacity used by [`Profiler::global`].
const DEFAULT_CAPACITY: usize = 1024;

/// Location charged when the callsite map is full.
///
/// Its file name is `"<overflow>"` and its line and column are zero.
pub const OVERFLOW_LOCATION: Location = Location {
    file: "<overflow>",
    line: 0,
    column: 0,
};

/// A source location recorded for an allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Location {
    /// Source file name.
    pub file: &'static str,
    /// One-based source line.
    pub line: u32,
    /// One-based source column.
    pub column: u32,
}

impl From<&'static std::panic::Location<'static>> for Location {
    fn from(location: &'static std::panic::Location<'static>) -> Self {
        Self {
            file: location.file(),
            line: location.line(),
            column: location.column(),
        }
    }
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}:{}", self.file, self.line, self.column)
    }
}

/// Aggregated statistics for one callsite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallsiteStats {
    /// Source location that produced the allocations.
    pub location: Location,
    /// Number of allocations recorded at the location.
    pub allocations: usize,
    /// Total bytes allocated at the location.
    pub bytes: usize,
    /// Largest single allocation seen at the location.
    pub peak_bytes: usize,
}

impl CallsiteStats {
    /// Returns the mean allocation size, or `0.0` when nothing was recorded.
    #[must_use]
    pub fn average(&self) -> f64 {
        if self.allocations == 0 {
            0.0
        } else {
            self.bytes as f64 / self.allocations as f64
        }
    }
}

/// Atomic counters for one callsite.
struct CallsiteCounters {
    location: Location,
    allocations: AtomicUsize,
    bytes: AtomicUsize,
    peak_bytes: AtomicUsize,
}

impl CallsiteCounters {
    fn new(location: Location) -> Self {
        Self {
            location,
            allocations: AtomicUsize::new(0),
            bytes: AtomicUsize::new(0),
            peak_bytes: AtomicUsize::new(0),
        }
    }

    fn record(&self, bytes: usize) {
        self.allocations.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
        self.peak_bytes.fetch_max(bytes, Ordering::Relaxed);
    }

    fn stats(&self) -> CallsiteStats {
        CallsiteStats {
            location: self.location,
            allocations: self.allocations.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
            peak_bytes: self.peak_bytes.load(Ordering::Relaxed),
        }
    }

    fn reset(&self) {
        self.allocations.store(0, Ordering::Relaxed);
        self.bytes.store(0, Ordering::Relaxed);
        self.peak_bytes.store(0, Ordering::Relaxed);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn shard_index(location: Location) -> usize {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    location.hash(&mut hasher);
    hasher.finish() as usize % SHARD_COUNT
}

/// A bounded, thread-safe allocation profiler.
///
/// See the module documentation for the overflow policy and the sharding
/// strategy.
pub struct Profiler {
    capacity: usize,
    enabled: AtomicBool,
    entries: AtomicUsize,
    shards: [Mutex<HashMap<Location, Arc<CallsiteCounters>>>; SHARD_COUNT],
    overflow: Arc<CallsiteCounters>,
}

impl fmt::Debug for Profiler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Profiler")
            .field("capacity", &self.capacity)
            .field("enabled", &self.is_enabled())
            .field("callsites", &self.entries.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl Profiler {
    /// Creates a profiler that tracks at most `capacity` distinct callsites.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            enabled: AtomicBool::new(true),
            entries: AtomicUsize::new(0),
            shards: std::array::from_fn(|_| Mutex::new(HashMap::new())),
            overflow: Arc::new(CallsiteCounters::new(OVERFLOW_LOCATION)),
        }
    }

    /// Returns the process-wide profiler.
    #[must_use]
    pub fn global() -> &'static Self {
        static GLOBAL: OnceLock<Profiler> = OnceLock::new();
        GLOBAL.get_or_init(|| Profiler::new(DEFAULT_CAPACITY))
    }

    /// Returns the callsite capacity.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns whether recording is enabled.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Enables or disables recording.
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    /// Records one allocation of `bytes` at `location`.
    ///
    /// Returns immediately when profiling is disabled. Callsites beyond the
    /// configured capacity are charged to [`OVERFLOW_LOCATION`].
    pub fn record(&self, location: Location, bytes: usize) {
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        let shard = &self.shards[shard_index(location)];
        let counters = {
            let mut map = lock(shard);
            if let Some(counters) = map.get(&location) {
                Arc::clone(counters)
            } else if self.try_reserve_entry() {
                let counters = Arc::new(CallsiteCounters::new(location));
                map.insert(location, Arc::clone(&counters));
                counters
            } else {
                Arc::clone(&self.overflow)
            }
        };
        counters.record(bytes);
    }

    fn try_reserve_entry(&self) -> bool {
        let mut current = self.entries.load(Ordering::Relaxed);
        loop {
            if current >= self.capacity {
                return false;
            }
            match self.entries.compare_exchange_weak(
                current,
                current + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    /// Returns a snapshot of all recorded callsites, sorted by bytes descending.
    ///
    /// Ties are ordered by source location.
    #[must_use]
    pub fn snapshot(&self) -> Vec<CallsiteStats> {
        let mut stats = Vec::new();
        for shard in &self.shards {
            let counters: Vec<_> = lock(shard).values().cloned().collect();
            for counter in counters {
                let entry = counter.stats();
                if entry.allocations > 0 {
                    stats.push(entry);
                }
            }
        }
        let overflow = self.overflow.stats();
        if overflow.allocations > 0 {
            stats.push(overflow);
        }
        stats.sort_by(|a, b| {
            b.bytes
                .cmp(&a.bytes)
                .then_with(|| a.location.cmp(&b.location))
        });
        stats
    }

    /// Returns the `n` callsites with the largest byte totals.
    #[must_use]
    pub fn top_allocators(&self, n: usize) -> Vec<CallsiteStats> {
        let mut stats = self.snapshot();
        stats.truncate(n);
        stats
    }

    /// Clears every counter while keeping the configured capacity.
    ///
    /// Under concurrent recording a counter may still be updated just after
    /// the reset; callers that need a quiet window should stop allocation
    /// first.
    pub fn reset(&self) {
        for shard in &self.shards {
            lock(shard).clear();
        }
        self.entries.store(0, Ordering::Relaxed);
        self.overflow.reset();
    }

    /// Renders the snapshot in `MemoryContextStats` style.
    #[must_use]
    pub fn render(&self) -> String {
        use std::fmt::Write as _;

        let stats = self.snapshot();
        let total_bytes: usize = stats.iter().map(|entry| entry.bytes).sum();
        let total_allocations: usize = stats.iter().map(|entry| entry.allocations).sum();
        let peak = stats
            .iter()
            .map(|entry| entry.peak_bytes)
            .max()
            .unwrap_or(0);
        let mut output = String::new();
        let _ = writeln!(
            output,
            "MemoryContextStats(Profiler): {total_bytes} total in {total_allocations} allocations; peak {peak}; {} callsites",
            stats.len()
        );
        for entry in &stats {
            let _ = writeln!(
                output,
                "  MemoryContextStats({}): {} bytes in {} allocations; peak {}; avg {:.1}",
                entry.location,
                entry.bytes,
                entry.allocations,
                entry.peak_bytes,
                entry.average()
            );
        }
        output
    }

    /// Renders the snapshot as a compact fixed-width table.
    #[must_use]
    pub fn render_table(&self) -> String {
        use std::fmt::Write as _;

        let stats = self.snapshot();
        let mut output = String::new();
        let _ = writeln!(
            output,
            "{:<40} {:>8} {:>10} {:>10}",
            "callsite", "count", "bytes", "average"
        );
        for entry in &stats {
            let _ = writeln!(
                output,
                "{:<40} {:>8} {:>10} {:>10.1}",
                entry.location.to_string(),
                entry.allocations,
                entry.bytes,
                entry.average()
            );
        }
        output
    }
}

#[cfg(test)]
pub(crate) static PROFILE_TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
pub(crate) fn profile_test_guard() -> MutexGuard<'static, ()> {
    PROFILE_TEST_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::{Location, OVERFLOW_LOCATION, Profiler};
    use std::sync::{Arc, Barrier};
    use std::thread;

    const A: Location = Location {
        file: "a.rs",
        line: 10,
        column: 3,
    };
    const B: Location = Location {
        file: "b.rs",
        line: 20,
        column: 5,
    };
    const C: Location = Location {
        file: "c.rs",
        line: 30,
        column: 7,
    };

    #[test]
    fn records_per_callsite_counts_and_bytes() {
        let profiler = Profiler::new(16);
        profiler.record(A, 10);
        profiler.record(A, 20);
        let stats = profiler.snapshot();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].location, A);
        assert_eq!(stats[0].allocations, 2);
        assert_eq!(stats[0].bytes, 30);
        assert_eq!(stats[0].peak_bytes, 20);
        assert_eq!(stats[0].average(), 15.0);
    }

    #[test]
    fn snapshot_sorts_by_bytes_descending() {
        let profiler = Profiler::new(16);
        profiler.record(A, 20);
        profiler.record(B, 30);
        profiler.record(C, 10);
        let stats = profiler.snapshot();
        assert_eq!(
            stats.iter().map(|entry| entry.location).collect::<Vec<_>>(),
            vec![B, A, C]
        );
    }

    #[test]
    fn top_allocators_limits_view() {
        let profiler = Profiler::new(16);
        profiler.record(A, 20);
        profiler.record(B, 30);
        profiler.record(C, 10);
        let top = profiler.top_allocators(2);
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].location, B);
        assert_eq!(top[1].location, A);
        assert!(profiler.top_allocators(0).is_empty());
        assert_eq!(profiler.top_allocators(99).len(), 3);
    }

    #[test]
    fn overflow_bucket_when_capacity_reached() {
        let profiler = Profiler::new(2);
        profiler.record(A, 1);
        profiler.record(B, 2);
        profiler.record(C, 3);
        profiler.record(C, 4);
        let stats = profiler.snapshot();
        assert_eq!(stats.len(), 3);
        let overflow = stats
            .iter()
            .find(|entry| entry.location == OVERFLOW_LOCATION)
            .expect("overflow bucket");
        assert_eq!(overflow.allocations, 2);
        assert_eq!(overflow.bytes, 7);
        assert_eq!(overflow.peak_bytes, 4);
        assert!(stats.iter().all(|entry| entry.location != C));
    }

    #[test]
    fn zero_capacity_sends_everything_to_overflow() {
        let profiler = Profiler::new(0);
        profiler.record(A, 5);
        let stats = profiler.snapshot();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].location, OVERFLOW_LOCATION);
        assert_eq!(stats[0].bytes, 5);
    }

    #[test]
    fn disabled_profiler_records_nothing() {
        let profiler = Profiler::new(16);
        profiler.set_enabled(false);
        assert!(!profiler.is_enabled());
        profiler.record(A, 100);
        assert!(profiler.snapshot().is_empty());
        profiler.set_enabled(true);
        profiler.record(A, 100);
        assert_eq!(profiler.snapshot().len(), 1);
    }

    #[test]
    fn reset_clears_stats() {
        let profiler = Profiler::new(16);
        profiler.record(A, 10);
        profiler.record(B, 20);
        profiler.reset();
        assert!(profiler.snapshot().is_empty());
        assert_eq!(profiler.capacity(), 16);

        profiler.record(C, 5);
        let stats = profiler.snapshot();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].location, C);
    }

    #[test]
    fn sharded_recording_from_many_threads() {
        let profiler = Arc::new(Profiler::new(64));
        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let profiler = Arc::clone(&profiler);
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                for _ in 0..100 {
                    profiler.record(A, 1);
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let stats = profiler.snapshot();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].allocations, 800);
        assert_eq!(stats[0].bytes, 800);
        assert_eq!(stats[0].peak_bytes, 1);
    }

    #[test]
    fn render_matches_golden_text() {
        let profiler = Profiler::new(8);
        profiler.record(A, 10);
        profiler.record(B, 30);
        profiler.record(C, 20);
        let expected = concat!(
            "MemoryContextStats(Profiler): 60 total in 3 allocations; peak 30; 3 callsites\n",
            "  MemoryContextStats(b.rs:20:5): 30 bytes in 1 allocations; peak 30; avg 30.0\n",
            "  MemoryContextStats(c.rs:30:7): 20 bytes in 1 allocations; peak 20; avg 20.0\n",
            "  MemoryContextStats(a.rs:10:3): 10 bytes in 1 allocations; peak 10; avg 10.0\n",
        );
        assert_eq!(profiler.render(), expected);
    }

    #[test]
    fn compact_table_matches_golden_text() {
        let profiler = Profiler::new(8);
        profiler.record(A, 10);
        profiler.record(B, 30);
        let expected = concat!(
            "callsite                                    count      bytes    average\n",
            "b.rs:20:5                                       1         30       30.0\n",
            "a.rs:10:3                                       1         10       10.0\n",
        );
        assert_eq!(profiler.render_table(), expected);
    }
}
