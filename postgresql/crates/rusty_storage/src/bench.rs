//! Micro-benchmarks for the sharded buffer pool.
//!
//! [`run_benchmarks`] measures random and sequential buffer hits, dirty-page
//! flush throughput and sharded scaling. The numbers are wall-clock estimates
//! meant for relative comparison, not for regression thresholds.

use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::buffer::{BufferPool, BufferTag};
use crate::error::StorageError;
use crate::page::Page;

/// Work sizes for one benchmark run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BenchConfig {
    /// Operations per measurement.
    pub iterations: usize,
}

impl Default for BenchConfig {
    fn default() -> Self {
        Self { iterations: 20_000 }
    }
}

/// Scaling measurement for one thread count.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScalingRow {
    /// Number of worker threads.
    pub threads: usize,
    /// Completed buffer operations per second.
    pub ops_per_sec: f64,
}

/// Results of one benchmark run.
#[derive(Debug, Clone, PartialEq)]
pub struct BenchReport {
    /// Random-access buffer hits per second.
    pub random_hits_per_sec: f64,
    /// Sequential buffer hits per second.
    pub sequential_hits_per_sec: f64,
    /// Dirty pages flushed per second.
    pub flush_pages_per_sec: f64,
    /// Sharded scaling at one, two, four and eight threads.
    pub scaling: Vec<ScalingRow>,
}

impl BenchReport {
    /// Renders the report as a plain-text table.
    #[must_use]
    pub fn render(&self) -> String {
        let mut table = String::new();
        table.push_str("benchmark                 value\n");
        table.push_str("------------------------- ------------------\n");
        let _ = writeln!(
            table,
            "random buffer hits        {:>12.0} ops/s",
            self.random_hits_per_sec
        );
        let _ = writeln!(
            table,
            "sequential buffer hits    {:>12.0} ops/s",
            self.sequential_hits_per_sec
        );
        let _ = writeln!(
            table,
            "dirty flush               {:>12.0} pages/s",
            self.flush_pages_per_sec
        );
        for row in &self.scaling {
            let _ = writeln!(
                table,
                "sharded scaling {:>2} thr  {:>12.0} ops/s",
                row.threads, row.ops_per_sec
            );
        }
        table
    }
}

/// One `fsync`/`fdatasync` measurement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncBenchRow {
    /// `"fsync"` or `"fdatasync"`.
    pub primitive: &'static str,
    /// `"append"` (file grows) or `"overwrite"` (same size).
    pub mode: &'static str,
    /// Median latency.
    pub p50: Duration,
    /// 99th-percentile latency.
    pub p99: Duration,
}

impl SyncBenchRow {
    fn render(&self) -> String {
        format!(
            "{:<10} {:<10} p50 {:>10} us  p99 {:>10} us",
            self.primitive,
            self.mode,
            self.p50.as_micros(),
            self.p99.as_micros()
        )
    }
}

fn percentile(mut samples: Vec<Duration>, fraction: f64) -> Duration {
    if samples.is_empty() {
        return Duration::ZERO;
    }
    samples.sort_unstable();
    let index = ((samples.len() - 1) as f64 * fraction).round() as usize;
    samples[index]
}

fn sync_samples(
    path: &PathBuf,
    mode: &'static str,
    datsync: bool,
    iterations: usize,
) -> Vec<Duration> {
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(path)
        .expect("benchmark file");
    let block = [0x5Au8; 8192];
    let mut samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        if mode == "append" {
            file.seek(SeekFrom::End(0)).expect("seek end");
        } else {
            file.seek(SeekFrom::Start(0)).expect("seek start");
        }
        file.write_all(&block).expect("benchmark write");
        let start = Instant::now();
        if datsync {
            rusty_sys::fdatasync(file.as_raw_fd()).expect("fdatasync");
        } else {
            rusty_sys::fsync(file.as_raw_fd()).expect("fsync");
        }
        samples.push(start.elapsed());
    }
    samples
}

/// Measures `fsync` against `fdatasync` for appends and in-place overwrites.
///
/// Appending changes the file size, so `fdatasync` may have to flush the same
/// metadata as `fsync`; overwriting a fixed-size file is where the two usually
/// diverge.  Run this on the target filesystem and compare p50/p99 rather than
/// assuming one is cheaper.
#[must_use]
pub fn sync_benchmark(iterations: usize) -> Vec<SyncBenchRow> {
    let iterations = iterations.max(1);
    let base = std::env::temp_dir().join(format!(
        "rusty-sync-bench-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| time.as_nanos())
            .unwrap_or(0)
    ));
    let mut rows = Vec::new();
    for mode in ["append", "overwrite"] {
        for (primitive, datsync) in [("fsync", false), ("fdatasync", true)] {
            let path = base.with_extension(format!("{mode}-{primitive}"));
            let samples = sync_samples(&path, mode, datsync, iterations);
            rows.push(SyncBenchRow {
                primitive,
                mode,
                p50: percentile(samples.clone(), 0.5),
                p99: percentile(samples, 0.99),
            });
            let _ = std::fs::remove_file(&path);
        }
    }
    rows
}

/// Renders a sync benchmark as a table with a short interpretation note.
#[must_use]
pub fn render_sync_benchmark(rows: &[SyncBenchRow]) -> String {
    let mut table = String::from("sync benchmark\n");
    for row in rows {
        table.push_str(&row.render());
        table.push('\n');
    }
    table.push_str(
        "note: appends update size metadata, so fdatasync may not be cheaper; measure both.\n",
    );
    table
}

fn blank_page(tag: BufferTag) -> Result<Page, StorageError> {
    let mut page = Page::new();
    page.init();
    page.set_lsn(u64::from(tag.rel) << 32 | u64::from(tag.block));
    Ok(page)
}

fn retry<T>(mut op: impl FnMut() -> Result<T, StorageError>) -> T {
    loop {
        match op() {
            Ok(value) => return value,
            Err(StorageError::OutOfBuffers) => std::thread::yield_now(),
            Err(err) => panic!("unexpected buffer-pool error: {err}"),
        }
    }
}

fn ops_per_sec(operations: usize, elapsed: Duration) -> f64 {
    operations as f64 / elapsed.as_secs_f64().max(1e-9)
}

fn distinct_relations(pool: &BufferPool, count: usize) -> Vec<u32> {
    let mut seen = Vec::new();
    let mut relations = Vec::new();
    for rel in 1..=u32::MAX {
        let id = pool.read(BufferTag::new(rel, 0), blank_page).unwrap();
        let shard = id.shard_index();
        pool.unpin(id).unwrap();
        if !seen.contains(&shard) {
            seen.push(shard);
            relations.push(rel);
            if relations.len() == count {
                break;
            }
        }
    }
    relations
}

fn random_hits(iterations: usize) -> f64 {
    let pool = BufferPool::new(256);
    let relations = distinct_relations(&pool, 64);
    let start = Instant::now();
    let mut state = 0x9E37_79B9_u64;
    for _ in 0..iterations {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        let rel = relations[(state as usize) % relations.len()];
        let id = retry(|| pool.read(BufferTag::new(rel, 0), blank_page));
        pool.unpin(id).unwrap();
    }
    ops_per_sec(iterations, start.elapsed())
}

fn sequential_hits(iterations: usize) -> f64 {
    let pool = BufferPool::new(256);
    let relations = distinct_relations(&pool, 64);
    let start = Instant::now();
    for step in 0..iterations {
        let rel = relations[step % relations.len()];
        let id = retry(|| pool.read(BufferTag::new(rel, 0), blank_page));
        pool.unpin(id).unwrap();
    }
    ops_per_sec(iterations, start.elapsed())
}

fn flush_throughput(iterations: usize) -> f64 {
    let pool = BufferPool::new(256);
    let relations = distinct_relations(&pool, 64);
    let pages = iterations.clamp(1, 1024);
    for step in 0..pages {
        let tag = BufferTag::new(relations[step % relations.len()], step as u32);
        let id = retry(|| pool.write(tag, Page::new()));
        pool.unpin(id).unwrap();
    }
    let start = Instant::now();
    let flushed = pool.flush(|_, _| Ok(())).unwrap();
    ops_per_sec(flushed, start.elapsed())
}

fn scaling(iterations: usize) -> Vec<ScalingRow> {
    let mut rows = Vec::new();
    for threads in [1usize, 2, 4, 8] {
        let pool = Arc::new(BufferPool::new(512));
        let relations = distinct_relations(&pool, threads);
        let start = Instant::now();
        std::thread::scope(|scope| {
            for &rel in &relations {
                let pool = Arc::clone(&pool);
                scope.spawn(move || {
                    for _ in 0..iterations {
                        let tag = BufferTag::new(rel, 0);
                        let id = retry(|| pool.read(tag, blank_page));
                        pool.unpin(id).unwrap();
                    }
                });
            }
        });
        rows.push(ScalingRow {
            threads,
            ops_per_sec: ops_per_sec(threads * iterations, start.elapsed()),
        });
    }
    rows
}

/// Runs every benchmark once.
#[must_use]
pub fn run_benchmarks(config: BenchConfig) -> BenchReport {
    BenchReport {
        random_hits_per_sec: random_hits(config.iterations),
        sequential_hits_per_sec: sequential_hits(config.iterations),
        flush_pages_per_sec: flush_throughput(config.iterations),
        scaling: scaling(config.iterations),
    }
}

#[cfg(test)]
mod tests {
    use super::{BenchConfig, render_sync_benchmark, run_benchmarks, sync_benchmark};

    #[test]
    fn benchmark_smoke() {
        let report = run_benchmarks(BenchConfig { iterations: 32 });
        for value in [
            report.random_hits_per_sec,
            report.sequential_hits_per_sec,
            report.flush_pages_per_sec,
        ] {
            assert!(value.is_finite());
            assert!(value > 0.0);
        }
        assert_eq!(report.scaling.len(), 4);
        assert!(
            report
                .scaling
                .iter()
                .all(|row| row.ops_per_sec.is_finite() && row.ops_per_sec > 0.0)
        );
        let table = report.render();
        assert!(table.contains("random buffer hits"));
        assert!(table.contains("sharded scaling  8 thr"));
    }

    #[test]
    fn sync_benchmark_smoke() {
        let rows = sync_benchmark(2);
        assert_eq!(rows.len(), 4);
        for row in &rows {
            assert!(row.p50 <= row.p99, "{row:?}");
        }
        let table = render_sync_benchmark(&rows);
        assert!(table.contains("fsync"));
        assert!(table.contains("fdatasync"));
        assert!(table.contains("append"));
        assert!(table.contains("overwrite"));
        assert!(table.contains("may not be cheaper"));
    }
}
