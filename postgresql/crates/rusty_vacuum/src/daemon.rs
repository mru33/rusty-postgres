//! The autovacuum daemon.
//!
//! [`AutoVacuumDaemon`] owns a background launcher thread. The thread waits on
//! a [`Condvar`] for at most `autovacuum_naptime`, then runs one scheduling
//! cycle: it lists tables through [`CatalogProvider`], reads counters from
//! [`TableStatsSource`], merges per-table reloptions, orders candidates in a
//! priority queue, and dispatches at most `max_workers` of them through
//! [`VacuumDriver`].
//!
//! Workers report through [`VacuumProgress`], honour a shared cancel flag and
//! a per-table cost delay, and write their decisions back to the catalog.
//! [`AutoVacuumDaemon::progress_rows`] and
//! [`AutoVacuumDaemon::table_stats_rows`] expose
//! `pg_stat_progress_vacuum`- and `pg_stat_all_tables`-style rows.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use rusty_mvcc::TransactionId;

use crate::autovacuum::{
    AutoVacuumAction, AutoVacuumConfig, AutoVacuumTableStats, CatalogProvider, TableActivity,
    TableEntry, TableRelOptions,
};
use crate::bloat::VacuumRecord;
use crate::driver::{VacuumDriver, VacuumOptions, VacuumParams};
use crate::error::VacuumError;
use crate::horizon::xid_age;
use crate::index_vacuum::IndexTid;
use crate::progress::{VacuumPhase, VacuumProgress};

/// A source of per-table activity counters for the daemon.
pub trait TableStatsSource: Send + Sync {
    /// Returns the latest counters of `table_id`, or `None` when the table is
    /// unknown.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError`] when the counters cannot be read.
    fn table_stats(&self, table_id: u32) -> Result<Option<TableActivity>, VacuumError>;
}

/// An in-memory [`TableStatsSource`] for tests and standalone callers.
#[derive(Debug, Default)]
pub struct MemoryTableStatsSource {
    entries: Mutex<BTreeMap<u32, TableActivity>>,
}

impl MemoryTableStatsSource {
    /// Creates an empty source.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores the counters of one table.
    pub fn insert(&self, activity: TableActivity) {
        lock(&self.entries).insert(activity.table_id, activity);
    }

    /// Removes the counters of one table.
    pub fn remove(&self, table_id: u32) -> Option<TableActivity> {
        lock(&self.entries).remove(&table_id)
    }

    /// Number of tables with counters.
    #[must_use]
    pub fn len(&self) -> usize {
        lock(&self.entries).len()
    }

    /// Returns `true` when no table is tracked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        lock(&self.entries).is_empty()
    }
}

impl TableStatsSource for MemoryTableStatsSource {
    fn table_stats(&self, table_id: u32) -> Result<Option<TableActivity>, VacuumError> {
        Ok(lock(&self.entries).get(&table_id).cloned())
    }
}

/// Sort key of an autovacuum candidate.
///
/// Larger values are more urgent, mirroring PostgreSQL's ordering: an
/// emergency (wraparound) table comes first, then the oldest `relfrozenxid`,
/// then the largest weighted change score.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct AutoVacuumPriority {
    /// Whether wraparound protection forced this table.
    pub emergency: bool,
    /// Age of the table's `relfrozenxid`.
    pub age: u32,
    /// Dead tuples, inserts and changes weighted by their multipliers.
    pub dead_score: u64,
}

/// One relation selected for maintenance.
#[derive(Debug, Clone, PartialEq)]
pub struct AutoVacuumJob {
    /// Relation identifier.
    pub table_id: u32,
    /// Database that owns the relation.
    pub database_id: u32,
    /// Actions to perform.
    pub actions: Vec<AutoVacuumAction>,
    /// Ordering key.
    pub priority: AutoVacuumPriority,
    /// Counters that triggered the task.
    pub activity: TableActivity,
    /// Reloptions stored for the relation.
    pub reloptions: TableRelOptions,
    /// Cost delay the worker applies.
    pub cost_delay: Duration,
    /// Driver options derived from the actions.
    pub vacuum_options: VacuumOptions,
}

impl AutoVacuumJob {
    /// Returns `true` when wraparound protection forced this job.
    #[must_use]
    pub fn emergency(&self) -> bool {
        self.priority.emergency
    }
}

#[derive(Debug)]
struct QueuedJob(AutoVacuumJob);

impl PartialEq for QueuedJob {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for QueuedJob {}

impl PartialOrd for QueuedJob {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueuedJob {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0
            .priority
            .cmp(&other.0.priority)
            .then_with(|| other.0.table_id.cmp(&self.0.table_id))
    }
}

/// Builds the maintenance candidates for every table.
///
/// Tables are listed with [`AutoVacuumConfig::for_table`] applied to their
/// reloptions, counters come from `stats` (falling back to the catalog's
/// activity snapshot), and candidates are returned in scheduling order:
/// databases take turns, and within a database higher
/// [`AutoVacuumPriority`] wins.
///
/// # Errors
///
/// Returns [`VacuumError`] when the counters cannot be read.
pub fn plan_autovacuum(
    config: &AutoVacuumConfig,
    tables: &[TableEntry],
    stats: &dyn TableStatsSource,
    now: TransactionId,
) -> Result<Vec<AutoVacuumJob>, VacuumError> {
    let mut per_database: BTreeMap<u32, BinaryHeap<QueuedJob>> = BTreeMap::new();
    for entry in tables {
        let activity = match stats.table_stats(entry.activity.table_id)? {
            Some(activity) => activity,
            None => entry.activity.clone(),
        };
        let effective = config.for_table(&entry.reloptions);
        let actions = effective.actions_for(&activity, now);
        if actions.is_empty() {
            continue;
        }
        let emergency = effective.freeze_needed(&activity, now);
        let priority = AutoVacuumPriority {
            emergency,
            age: xid_age(activity.relfrozenxid, now),
            dead_score: dead_score(&effective, &activity),
        };
        let vacuum_options = VacuumOptions::default()
            .with_relfrozenxid(activity.relfrozenxid)
            .with_dead_tid_budget(config.dead_tid_budget)
            .with_analyze(actions.contains(&AutoVacuumAction::Analyze))
            .with_aggressive_freeze(emergency || actions.contains(&AutoVacuumAction::Freeze));
        let job = AutoVacuumJob {
            table_id: entry.activity.table_id,
            database_id: entry.database_id,
            actions,
            priority,
            activity,
            reloptions: entry.reloptions.clone(),
            cost_delay: entry.reloptions.cost_delay.unwrap_or(effective.cost_delay),
            vacuum_options,
        };
        per_database
            .entry(entry.database_id)
            .or_default()
            .push(QueuedJob(job));
    }

    let mut ordered = Vec::new();
    while !per_database.is_empty() {
        let mut empty = Vec::new();
        for (database_id, heap) in &mut per_database {
            if let Some(job) = heap.pop() {
                ordered.push(job.0);
            }
            if heap.is_empty() {
                empty.push(*database_id);
            }
        }
        for database_id in empty {
            per_database.remove(&database_id);
        }
    }
    Ok(ordered)
}

fn dead_score(config: &AutoVacuumConfig, activity: &TableActivity) -> u64 {
    activity
        .dead_tuples
        .saturating_mul(config.vacuum_multiplier)
        .saturating_add(
            activity
                .inserts_since_vacuum
                .saturating_mul(config.insert_multiplier),
        )
        .saturating_add(
            activity
                .modifications_since_analyze
                .saturating_mul(config.analyze_multiplier),
        )
}

/// Counters kept by the daemon.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AutoVacuumDaemonStats {
    /// Scheduling cycles completed.
    pub cycles: u64,
    /// Catalog entries examined.
    pub tables_examined: u64,
    /// Candidate jobs planned.
    pub jobs_planned: u64,
    /// Emergency jobs planned.
    pub emergency_jobs: u64,
    /// Worker jobs started.
    pub jobs_started: u64,
    /// Worker jobs completed.
    pub jobs_completed: u64,
    /// Worker jobs that failed.
    pub jobs_failed: u64,
    /// Worker jobs cancelled.
    pub jobs_cancelled: u64,
    /// Highest number of workers seen at once.
    pub peak_workers: u64,
    /// Milliseconds spent in cost delays.
    pub cost_delay_millis: u64,
}

/// One `pg_stat_progress_vacuum` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VacuumProgressRow {
    /// Process running the vacuum.
    pub pid: u32,
    /// Database id.
    pub datid: u32,
    /// Relation id.
    pub relid: u32,
    /// Current phase.
    pub phase: VacuumPhase,
    /// Heap blocks the vacuum will process.
    pub heap_blks_total: u64,
    /// Heap blocks scanned.
    pub heap_blks_scanned: u64,
    /// Heap blocks cleaned up.
    pub heap_blks_vacuumed: u64,
    /// Indexes processed.
    pub index_vacuum_count: u64,
    /// Capacity of the dead tuple space.
    pub max_dead_tuples: u64,
    /// Dead tuples currently recorded.
    pub num_dead_tuples: u64,
}

impl VacuumProgressRow {
    /// Returns the PostgreSQL phase name for this row.
    #[must_use]
    pub fn phase_name(&self) -> &'static str {
        match self.phase {
            VacuumPhase::ScanningHeap => "scanning heap",
            VacuumPhase::VacuumingIndexes => "vacuuming indexes",
            VacuumPhase::TruncatingHeap => "truncating heap",
            VacuumPhase::Done => "performing final cleanup",
        }
    }
}

/// One `pg_stat_all_tables` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableStatsRow {
    /// Relation id.
    pub relid: u32,
    /// End of the last manual vacuum.
    pub last_vacuum: Option<SystemTime>,
    /// End of the last autovacuum.
    pub last_autovacuum: Option<SystemTime>,
    /// End of the last manual analyze.
    pub last_analyze: Option<SystemTime>,
    /// End of the last autoanalyze.
    pub last_autoanalyze: Option<SystemTime>,
    /// Estimated live tuples.
    pub n_live_tup: u64,
    /// Estimated dead tuples.
    pub n_dead_tup: u64,
    /// Manual vacuum count.
    pub vacuum_count: u64,
    /// Autovacuum count.
    pub autovacuum_count: u64,
    /// Manual analyze count.
    pub analyze_count: u64,
    /// Autoanalyze count.
    pub autoanalyze_count: u64,
}

#[derive(Debug, Default)]
struct DaemonState {
    shutdown: bool,
}

#[derive(Debug)]
struct ProgressEntry {
    progress: Arc<VacuumProgress>,
    database_id: u32,
    pid: u32,
    max_dead_tuples: u64,
}

#[derive(Debug, Default)]
struct TableMaintenanceRecord {
    record: VacuumRecord,
    live_tuples: u64,
    dead_tuples: u64,
    vacuum_count: u64,
    autovacuum_count: u64,
    analyze_count: u64,
    autoanalyze_count: u64,
}

#[derive(Debug)]
struct DaemonShared {
    state: Mutex<DaemonState>,
    wakeup: Condvar,
    cancel: Arc<AtomicBool>,
    stats: Mutex<AutoVacuumDaemonStats>,
    progress: Mutex<BTreeMap<u32, ProgressEntry>>,
    tables: Mutex<BTreeMap<u32, TableMaintenanceRecord>>,
    active_workers: AtomicUsize,
}

impl DaemonShared {
    fn new() -> Self {
        Self {
            state: Mutex::new(DaemonState::default()),
            wakeup: Condvar::new(),
            cancel: Arc::new(AtomicBool::new(false)),
            stats: Mutex::new(AutoVacuumDaemonStats::default()),
            progress: Mutex::new(BTreeMap::new()),
            tables: Mutex::new(BTreeMap::new()),
            active_workers: AtomicUsize::new(0),
        }
    }
}

/// The background autovacuum launcher.
pub struct AutoVacuumDaemon {
    config: AutoVacuumConfig,
    catalog: Arc<Mutex<Box<dyn CatalogProvider + Send>>>,
    stats_source: Arc<dyn TableStatsSource>,
    shared: Arc<DaemonShared>,
    handle: Option<JoinHandle<()>>,
}

impl AutoVacuumDaemon {
    /// Creates a daemon. Call [`start`](Self::start) to run it.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError::Config`] when the configuration is invalid.
    pub fn new(
        config: AutoVacuumConfig,
        catalog: Box<dyn CatalogProvider + Send>,
        stats_source: Arc<dyn TableStatsSource>,
    ) -> Result<Self, VacuumError> {
        config.validate()?;
        Ok(Self {
            config,
            catalog: Arc::new(Mutex::new(catalog)),
            stats_source,
            shared: Arc::new(DaemonShared::new()),
            handle: None,
        })
    }

    /// Returns the daemon configuration.
    #[must_use]
    pub fn config(&self) -> &AutoVacuumConfig {
        &self.config
    }

    /// Starts the launcher thread.
    ///
    /// # Errors
    ///
    /// Currently infallible; the signature leaves room for a caller that must
    /// reserve a worker slot before starting.
    pub fn start(&mut self) -> Result<(), VacuumError> {
        if self.handle.is_some() {
            return Ok(());
        }
        lock(&self.shared.state).shutdown = false;
        self.shared.cancel.store(false, AtomicOrdering::Release);
        let shared = Arc::clone(&self.shared);
        let config = self.config.clone();
        let catalog = Arc::clone(&self.catalog);
        let stats_source = Arc::clone(&self.stats_source);
        self.handle = Some(thread::spawn(move || {
            daemon_loop(shared, config, catalog, stats_source);
        }));
        Ok(())
    }

    /// Stops the launcher and joins it, cancelling any running worker.
    pub fn stop(&mut self) {
        self.shared.cancel.store(true, AtomicOrdering::Release);
        {
            let mut state = lock(&self.shared.state);
            state.shutdown = true;
            self.shared.wakeup.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    /// Wakes the launcher immediately instead of waiting for the naptime.
    pub fn wake(&self) {
        let state = lock(&self.shared.state);
        self.shared.wakeup.notify_all();
        drop(state);
    }

    /// Returns `true` while the launcher thread is running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.handle.is_some()
    }

    /// Returns a snapshot of the daemon counters.
    #[must_use]
    pub fn stats(&self) -> AutoVacuumDaemonStats {
        *lock(&self.shared.stats)
    }

    /// Returns one `pg_stat_progress_vacuum`-style row per running worker.
    #[must_use]
    pub fn progress_rows(&self) -> Vec<VacuumProgressRow> {
        lock(&self.shared.progress)
            .iter()
            .map(|(&relid, entry)| VacuumProgressRow {
                pid: entry.pid,
                datid: entry.database_id,
                relid,
                phase: entry.progress.phase(),
                heap_blks_total: entry.progress.heap_blocks_total(),
                heap_blks_scanned: entry.progress.heap_blocks_done(),
                heap_blks_vacuumed: entry.progress.heap_blocks_done(),
                index_vacuum_count: entry.progress.index_done(),
                max_dead_tuples: entry.max_dead_tuples,
                num_dead_tuples: entry.progress.dead_tids(),
            })
            .collect()
    }

    /// Returns one `pg_stat_all_tables`-style row per maintained relation.
    #[must_use]
    pub fn table_stats_rows(&self) -> Vec<TableStatsRow> {
        lock(&self.shared.tables)
            .iter()
            .map(|(&relid, record)| TableStatsRow {
                relid,
                last_vacuum: record.record.last_vacuum,
                last_autovacuum: record.record.last_autovacuum,
                last_analyze: record.record.last_analyze,
                last_autoanalyze: record.record.last_autoanalyze,
                n_live_tup: record.live_tuples,
                n_dead_tup: record.dead_tuples,
                vacuum_count: record.vacuum_count,
                autovacuum_count: record.autovacuum_count,
                analyze_count: record.analyze_count,
                autoanalyze_count: record.autoanalyze_count,
            })
            .collect()
    }
}

impl Drop for AutoVacuumDaemon {
    fn drop(&mut self) {
        self.stop();
    }
}

fn daemon_loop(
    shared: Arc<DaemonShared>,
    config: AutoVacuumConfig,
    catalog: Arc<Mutex<Box<dyn CatalogProvider + Send>>>,
    stats_source: Arc<dyn TableStatsSource>,
) {
    loop {
        run_cycle(&shared, &config, &catalog, &stats_source);
        let mut state = lock(&shared.state);
        if state.shutdown {
            break;
        }
        let (next, _) = shared
            .wakeup
            .wait_timeout(state, config.naptime)
            .unwrap_or_else(|err| err.into_inner());
        state = next;
        if state.shutdown {
            break;
        }
    }
}

fn run_cycle(
    shared: &Arc<DaemonShared>,
    config: &AutoVacuumConfig,
    catalog: &Arc<Mutex<Box<dyn CatalogProvider + Send>>>,
    stats_source: &Arc<dyn TableStatsSource>,
) {
    lock(&shared.stats).cycles += 1;
    let now = lock(catalog).current_xid();
    let tables = match lock(catalog).list_tables() {
        Ok(tables) => tables,
        Err(_) => {
            lock(&shared.stats).jobs_failed += 1;
            return;
        }
    };
    lock(&shared.stats).tables_examined += tables.len() as u64;
    let jobs = match plan_autovacuum(config, &tables, stats_source.as_ref(), now) {
        Ok(jobs) => jobs,
        Err(_) => {
            lock(&shared.stats).jobs_failed += 1;
            return;
        }
    };
    {
        let mut stats = lock(&shared.stats);
        stats.jobs_planned += jobs.len() as u64;
        stats.emergency_jobs += jobs.iter().filter(|job| job.emergency()).count() as u64;
    }
    let selected: Vec<AutoVacuumJob> = jobs.into_iter().take(config.max_workers).collect();
    thread::scope(|scope| {
        for job in selected {
            let shared = Arc::clone(shared);
            let catalog = Arc::clone(catalog);
            scope.spawn(move || run_job(&shared, &catalog, job));
        }
    });
}

fn run_job(
    shared: &Arc<DaemonShared>,
    catalog: &Arc<Mutex<Box<dyn CatalogProvider + Send>>>,
    job: AutoVacuumJob,
) {
    if shared.cancel.load(AtomicOrdering::Acquire) {
        lock(&shared.stats).jobs_cancelled += 1;
        return;
    }
    let active = shared.active_workers.fetch_add(1, AtomicOrdering::AcqRel) + 1;
    let _worker = WorkerSlot(shared);
    {
        let mut stats = lock(&shared.stats);
        stats.jobs_started += 1;
        stats.peak_workers = stats
            .peak_workers
            .max(u64::try_from(active).unwrap_or(u64::MAX));
    }
    let target = match lock(catalog).vacuum_target(job.table_id) {
        Ok(Some(target)) => target,
        Ok(None) => {
            lock(&shared.stats).jobs_failed += 1;
            return;
        }
        Err(_) => {
            lock(&shared.stats).jobs_failed += 1;
            return;
        }
    };
    let max_dead_tuples = if job.vacuum_options.dead_tid_budget == 0 {
        0
    } else {
        (job.vacuum_options.dead_tid_budget / std::mem::size_of::<IndexTid>()) as u64
    };
    let progress = Arc::new(VacuumProgress::new());
    lock(&shared.progress).insert(
        job.table_id,
        ProgressEntry {
            progress: Arc::clone(&progress),
            database_id: target.database_id,
            pid: std::process::id(),
            max_dead_tuples,
        },
    );
    let _progress = ProgressSlot {
        shared,
        table_id: job.table_id,
    };

    let slept = apply_cost_delay(shared, job.cost_delay);
    lock(&shared.stats).cost_delay_millis += u64::try_from(slept.as_millis()).unwrap_or(u64::MAX);
    if shared.cancel.load(AtomicOrdering::Acquire) {
        lock(&shared.stats).jobs_cancelled += 1;
        return;
    }

    let driver = VacuumDriver::new(&target.path, job.vacuum_options)
        .with_progress(Arc::clone(&progress))
        .with_cancel(Arc::clone(&shared.cancel));
    let params = VacuumParams::new(
        &target.snapshot,
        &target.clog,
        target.current_xid,
        target.oldest_xmin,
    );
    let result = driver.vacuum(&params);
    match result {
        Ok(outcome) => {
            let table_stats = AutoVacuumTableStats {
                table_id: job.table_id,
                live_tuples: job.activity.live_tuples,
                dead_tuples: job
                    .activity
                    .dead_tuples
                    .saturating_sub(outcome.stats.tuples_removed),
                actions: job.actions.clone(),
                queued: true,
            };
            let _ = lock(catalog).update_stats(&table_stats);
            let now = SystemTime::now();
            {
                let mut tables = lock(&shared.tables);
                let record = tables.entry(job.table_id).or_default();
                record.live_tuples = table_stats.live_tuples;
                record.dead_tuples = table_stats.dead_tuples;
                if job.actions.contains(&AutoVacuumAction::Analyze) {
                    record.record.record_autoanalyze(now);
                    record.autoanalyze_count += 1;
                }
                if job.actions.contains(&AutoVacuumAction::Vacuum)
                    || job.actions.contains(&AutoVacuumAction::Freeze)
                {
                    record.record.record_autovacuum(now);
                    record.autovacuum_count += 1;
                }
            }
            lock(&shared.stats).jobs_completed += 1;
        }
        Err(VacuumError::Config(message)) if message.contains("cancelled") => {
            lock(&shared.stats).jobs_cancelled += 1;
        }
        Err(_) => {
            lock(&shared.stats).jobs_failed += 1;
        }
    }
}

fn apply_cost_delay(shared: &DaemonShared, delay: Duration) -> Duration {
    let start = Instant::now();
    let deadline = start + delay;
    loop {
        if shared.cancel.load(AtomicOrdering::Acquire) {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep(
            deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(1)),
        );
    }
    start.elapsed()
}

struct WorkerSlot<'a>(&'a DaemonShared);

impl Drop for WorkerSlot<'_> {
    fn drop(&mut self) {
        self.0.active_workers.fetch_sub(1, AtomicOrdering::AcqRel);
    }
}

struct ProgressSlot<'a> {
    shared: &'a DaemonShared,
    table_id: u32,
}

impl Drop for ProgressSlot<'_> {
    fn drop(&mut self) {
        lock(&self.shared.progress).remove(&self.table_id);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

#[cfg(test)]
mod tests {
    use super::{AutoVacuumDaemon, MemoryTableStatsSource, plan_autovacuum};
    use crate::autovacuum::{
        AutoVacuumAction, AutoVacuumConfig, AutoVacuumTableStats, CatalogProvider, TableActivity,
        TableEntry, TableRelOptions, VacuumTarget,
    };
    use crate::error::VacuumError;
    use crate::test_support::TempDir;
    use rusty_heap::HeapTable;
    use rusty_mvcc::{
        Clog, CommandId, HeapTupleHeader, Snapshot, TransactionId, TransactionStatus,
    };
    use rusty_types::Datum;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    fn xid(raw: u32) -> TransactionId {
        TransactionId::from_u32(raw)
    }

    fn cid(raw: u32) -> CommandId {
        CommandId::from_u32(raw)
    }

    fn visible_snapshot() -> Snapshot {
        Snapshot::new(xid(1), xid(100_000), Vec::new(), cid(100))
    }

    fn create_table(dir: &TempDir, name: &str) -> (PathBuf, Vec<(u32, TransactionStatus)>) {
        let path = dir.join(name);
        let table = HeapTable::create(&path).unwrap();
        table.set_toast_threshold(usize::MAX);
        let clog = Clog::in_memory();
        table
            .insert(HeapTupleHeader::new(xid(10), cid(0)), &[Datum::Int4(1)])
            .unwrap();
        let dead = table
            .insert(HeapTupleHeader::new(xid(11), cid(0)), &[Datum::Int4(2)])
            .unwrap();
        clog.set_status(xid(10), TransactionStatus::Committed)
            .unwrap();
        clog.set_status(xid(11), TransactionStatus::Committed)
            .unwrap();
        table.delete(dead, xid(20), cid(0)).unwrap();
        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();
        table.flush().unwrap();
        (
            path,
            vec![
                (10, TransactionStatus::Committed),
                (11, TransactionStatus::Committed),
                (20, TransactionStatus::Committed),
            ],
        )
    }

    struct MockCatalog {
        entries: Vec<TableEntry>,
        now: TransactionId,
        snapshot: Snapshot,
        oldest_xmin: TransactionId,
        targets: BTreeMap<u32, (PathBuf, Vec<(u32, TransactionStatus)>)>,
        updated: Arc<Mutex<Vec<AutoVacuumTableStats>>>,
    }

    impl MockCatalog {
        fn new(entries: Vec<TableEntry>, now: TransactionId) -> Self {
            Self {
                entries,
                now,
                snapshot: visible_snapshot(),
                oldest_xmin: xid(1000),
                targets: BTreeMap::new(),
                updated: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn add_target(
            &mut self,
            table_id: u32,
            path: PathBuf,
            statuses: Vec<(u32, TransactionStatus)>,
        ) {
            self.targets.insert(table_id, (path, statuses));
        }

        fn updated(&self) -> Arc<Mutex<Vec<AutoVacuumTableStats>>> {
            Arc::clone(&self.updated)
        }
    }

    impl CatalogProvider for MockCatalog {
        fn list_tables(&self) -> Result<Vec<TableEntry>, VacuumError> {
            Ok(self.entries.clone())
        }

        fn current_xid(&self) -> TransactionId {
            self.now
        }

        fn update_stats(&mut self, stats: &AutoVacuumTableStats) -> Result<(), VacuumError> {
            self.updated.lock().unwrap().push(stats.clone());
            Ok(())
        }

        fn vacuum_target(&self, table_id: u32) -> Result<Option<VacuumTarget>, VacuumError> {
            let Some((path, statuses)) = self.targets.get(&table_id) else {
                return Ok(None);
            };
            let clog = Clog::in_memory();
            for (raw, status) in statuses {
                clog.set_status(xid(*raw), *status)?;
            }
            Ok(Some(VacuumTarget {
                table_id,
                database_id: 1,
                path: path.clone(),
                snapshot: self.snapshot.clone(),
                clog,
                current_xid: TransactionId::INVALID,
                oldest_xmin: self.oldest_xmin,
            }))
        }
    }

    fn wait_for(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if predicate() {
                return true;
            }
            thread::sleep(Duration::from_millis(1));
        }
        predicate()
    }

    fn fast_config(max_workers: usize) -> AutoVacuumConfig {
        AutoVacuumConfig {
            naptime: Duration::from_millis(5),
            max_workers,
            ..AutoVacuumConfig::default()
        }
    }

    fn busy(table_id: u32) -> TableActivity {
        TableActivity::new(table_id, xid(900))
            .with_live_tuples(100)
            .with_dead_tuples(100)
    }

    #[test]
    fn daemon_starts_stops_and_wakes() {
        let dir = TempDir::new("daemon_lifecycle");
        let (path, statuses) = create_table(&dir, "heap");
        let mut catalog = MockCatalog::new(
            vec![TableEntry::new(TableActivity::new(1, xid(900)))],
            xid(1000),
        );
        catalog.add_target(1, path, statuses);
        let source = Arc::new(MemoryTableStatsSource::new());
        let config = AutoVacuumConfig {
            naptime: Duration::from_secs(3_600),
            max_workers: 1,
            ..AutoVacuumConfig::default()
        };
        let mut daemon = AutoVacuumDaemon::new(config, Box::new(catalog), source).unwrap();
        daemon.start().unwrap();
        assert!(daemon.is_running());
        assert!(wait_for(Duration::from_secs(5), || daemon.stats().cycles >= 1));
        let cycles = daemon.stats().cycles;
        daemon.wake();
        assert!(wait_for(Duration::from_secs(5), || daemon.stats().cycles > cycles));
        daemon.stop();
        assert!(!daemon.is_running());
        daemon.start().unwrap();
        daemon.stop();
    }

    #[test]
    fn priority_orders_emergency_then_age_then_score() {
        let source = MemoryTableStatsSource::new();
        source.insert(busy(1));
        source.insert(
            TableActivity::new(2, xid(900))
                .with_live_tuples(100)
                .with_dead_tuples(300),
        );
        source.insert(TableActivity::new(3, xid(1)).with_live_tuples(1));
        let entries = vec![
            TableEntry::new(busy(1)),
            TableEntry::new(busy(2)),
            TableEntry::new(TableActivity::new(3, xid(1))),
        ];
        let config = AutoVacuumConfig {
            vacuum_threshold: 0,
            vacuum_scale_factor: 0.0,
            freeze_max_age: 100,
            ..AutoVacuumConfig::default()
        };
        let jobs = plan_autovacuum(&config, &entries, &source, xid(1000)).unwrap();
        assert_eq!(jobs.len(), 3);
        assert_eq!(jobs[0].table_id, 3);
        assert!(jobs[0].emergency());
        assert_eq!(jobs[1].table_id, 2, "more dead tuples ranks higher");
        assert_eq!(jobs[2].table_id, 1);
        assert!(jobs[0].priority > jobs[1].priority);
    }

    #[test]
    fn reloptions_override_the_global_threshold() {
        let source = MemoryTableStatsSource::new();
        source.insert(
            TableActivity::new(1, xid(900))
                .with_live_tuples(10)
                .with_dead_tuples(10),
        );
        source.insert(
            TableActivity::new(2, xid(900))
                .with_live_tuples(10)
                .with_dead_tuples(10),
        );
        let entries = vec![
            TableEntry::new(TableActivity::new(1, xid(900))).with_reloptions(TableRelOptions {
                vacuum_threshold: Some(1),
                ..TableRelOptions::default()
            }),
            TableEntry::new(TableActivity::new(2, xid(900))),
        ];
        let config = AutoVacuumConfig {
            vacuum_threshold: 1000,
            vacuum_scale_factor: 0.0,
            ..AutoVacuumConfig::default()
        };
        let jobs = plan_autovacuum(&config, &entries, &source, xid(1000)).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].table_id, 1);
    }

    #[test]
    fn databases_take_turns_in_the_priority_queue() {
        let source = MemoryTableStatsSource::new();
        source.insert(
            TableActivity::new(1, xid(900))
                .with_live_tuples(10)
                .with_dead_tuples(50),
        );
        source.insert(
            TableActivity::new(2, xid(900))
                .with_live_tuples(10)
                .with_dead_tuples(50),
        );
        let entries = vec![
            TableEntry::new(TableActivity::new(1, xid(900))).with_database_id(1),
            TableEntry::new(TableActivity::new(2, xid(900))).with_database_id(2),
        ];
        let config = AutoVacuumConfig {
            vacuum_threshold: 0,
            vacuum_scale_factor: 0.0,
            ..AutoVacuumConfig::default()
        };
        let jobs = plan_autovacuum(&config, &entries, &source, xid(1000)).unwrap();
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].database_id, 1);
        assert_eq!(jobs[1].database_id, 2);
    }

    #[test]
    fn emergency_scheduling_forces_a_table() {
        let source = MemoryTableStatsSource::new();
        source.insert(TableActivity::new(1, xid(1)).with_live_tuples(10_000));
        let entries = vec![TableEntry::new(TableActivity::new(1, xid(1)))];
        let config = AutoVacuumConfig {
            freeze_max_age: 50,
            vacuum_threshold: u64::MAX,
            vacuum_scale_factor: 0.0,
            ..AutoVacuumConfig::default()
        };
        let jobs = plan_autovacuum(&config, &entries, &source, xid(100)).unwrap();
        assert_eq!(jobs.len(), 1);
        assert!(jobs[0].emergency());
        assert!(jobs[0].actions.contains(&AutoVacuumAction::Freeze));
        assert!(jobs[0].vacuum_options.aggressive_freeze);
    }

    #[test]
    fn daemon_vacuums_a_relation_through_the_driver() {
        let dir = TempDir::new("daemon_execute");
        let (path, statuses) = create_table(&dir, "heap");
        let mut catalog = MockCatalog::new(
            vec![TableEntry::new(
                TableActivity::new(1, xid(900))
                    .with_live_tuples(1)
                    .with_dead_tuples(100),
            )],
            xid(1000),
        );
        let updated = catalog.updated();
        catalog.add_target(1, path, statuses);
        let source = Arc::new(MemoryTableStatsSource::new());
        source.insert(
            TableActivity::new(1, xid(900))
                .with_live_tuples(1)
                .with_dead_tuples(100),
        );
        let mut daemon = AutoVacuumDaemon::new(fast_config(1), Box::new(catalog), source).unwrap();
        daemon.start().unwrap();
        assert!(wait_for(Duration::from_secs(10), || {
            daemon.stats().jobs_completed >= 1
        }));
        daemon.stop();
        assert!(!updated.lock().unwrap().is_empty());
        let rows = daemon.table_stats_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].relid, 1);
        assert_eq!(rows[0].autovacuum_count, 1);
        assert!(rows[0].last_autovacuum.is_some());
    }

    #[test]
    fn worker_pool_respects_max_workers() {
        let dir = TempDir::new("daemon_cap");
        let mut catalog = MockCatalog::new(Vec::new(), xid(1000));
        let source = Arc::new(MemoryTableStatsSource::new());
        for table_id in 1..=3 {
            let (path, statuses) = create_table(&dir, &format!("heap{table_id}"));
            catalog
                .entries
                .push(
                    TableEntry::new(busy(table_id)).with_reloptions(TableRelOptions {
                        cost_delay: Some(Duration::from_millis(20)),
                        ..TableRelOptions::default()
                    }),
                );
            catalog.add_target(table_id, path, statuses);
            source.insert(busy(table_id));
        }
        let mut daemon = AutoVacuumDaemon::new(fast_config(2), Box::new(catalog), source).unwrap();
        daemon.start().unwrap();
        assert!(wait_for(Duration::from_secs(15), || {
            daemon.stats().jobs_completed >= 3
        }));
        let stats = daemon.stats();
        assert!(stats.peak_workers >= 1);
        assert!(stats.peak_workers <= 2, "the pool is capped at max_workers");
        daemon.stop();
    }

    #[test]
    fn cost_delay_is_honored() {
        let dir = TempDir::new("daemon_delay");
        let (path, statuses) = create_table(&dir, "heap");
        let mut catalog = MockCatalog::new(
            vec![TableEntry::new(busy(1)).with_reloptions(TableRelOptions {
                cost_delay: Some(Duration::from_millis(25)),
                ..TableRelOptions::default()
            })],
            xid(1000),
        );
        catalog.add_target(1, path, statuses);
        let source = Arc::new(MemoryTableStatsSource::new());
        source.insert(busy(1));
        let mut daemon = AutoVacuumDaemon::new(fast_config(1), Box::new(catalog), source).unwrap();
        daemon.start().unwrap();
        assert!(wait_for(Duration::from_secs(10), || {
            daemon.stats().jobs_completed >= 1
        }));
        assert!(daemon.stats().cost_delay_millis >= 20);
        daemon.stop();
    }

    #[test]
    fn cancel_interrupts_a_running_job() {
        let dir = TempDir::new("daemon_cancel");
        let (path, statuses) = create_table(&dir, "heap");
        let mut catalog = MockCatalog::new(
            vec![TableEntry::new(busy(1)).with_reloptions(TableRelOptions {
                cost_delay: Some(Duration::from_millis(500)),
                ..TableRelOptions::default()
            })],
            xid(1000),
        );
        catalog.add_target(1, path, statuses);
        let source = Arc::new(MemoryTableStatsSource::new());
        source.insert(busy(1));
        let mut daemon = AutoVacuumDaemon::new(fast_config(1), Box::new(catalog), source).unwrap();
        daemon.start().unwrap();
        assert!(wait_for(Duration::from_secs(5), || {
            !daemon.progress_rows().is_empty()
        }));
        let start = Instant::now();
        daemon.stop();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(daemon.stats().jobs_cancelled >= 1);
        assert!(daemon.progress_rows().is_empty());
    }

    #[test]
    fn progress_rows_describe_a_running_vacuum() {
        let dir = TempDir::new("daemon_progress");
        let (path, statuses) = create_table(&dir, "heap");
        let mut catalog = MockCatalog::new(
            vec![TableEntry::new(busy(1)).with_reloptions(TableRelOptions {
                cost_delay: Some(Duration::from_millis(300)),
                ..TableRelOptions::default()
            })],
            xid(1000),
        );
        catalog.add_target(1, path, statuses);
        let source = Arc::new(MemoryTableStatsSource::new());
        source.insert(busy(1));
        let mut daemon = AutoVacuumDaemon::new(fast_config(1), Box::new(catalog), source).unwrap();
        daemon.start().unwrap();
        assert!(wait_for(Duration::from_secs(5), || {
            !daemon.progress_rows().is_empty()
        }));
        let rows = daemon.progress_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].relid, 1);
        assert_eq!(rows[0].datid, 1);
        assert_eq!(rows[0].phase_name(), "scanning heap");
        assert!(rows[0].max_dead_tuples > 0);
        daemon.stop();
    }

    #[test]
    fn table_stats_rows_record_autovacuum_and_autoanalyze() {
        let dir = TempDir::new("daemon_stats");
        let (path, statuses) = create_table(&dir, "heap");
        let activity = TableActivity::new(1, xid(900))
            .with_live_tuples(1)
            .with_dead_tuples(100)
            .with_modifications_since_analyze(10_000);
        let mut catalog = MockCatalog::new(vec![TableEntry::new(activity.clone())], xid(1000));
        catalog.add_target(1, path, statuses);
        let source = Arc::new(MemoryTableStatsSource::new());
        source.insert(activity);
        let config = AutoVacuumConfig {
            analyze_threshold: 0,
            analyze_scale_factor: 0.0,
            ..fast_config(1)
        };
        let mut daemon = AutoVacuumDaemon::new(config, Box::new(catalog), source).unwrap();
        daemon.start().unwrap();
        assert!(wait_for(Duration::from_secs(10), || {
            daemon.stats().jobs_completed >= 1
        }));
        daemon.stop();
        let rows = daemon.table_stats_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].autoanalyze_count, 1);
        assert!(rows[0].last_autoanalyze.is_some());
        assert!(rows[0].n_dead_tup < 100);
    }

    #[test]
    fn daemon_shuts_down_cleanly_under_load() {
        let dir = TempDir::new("daemon_load");
        let mut catalog = MockCatalog::new(Vec::new(), xid(1000));
        let source = Arc::new(MemoryTableStatsSource::new());
        for table_id in 1..=6 {
            let (path, statuses) = create_table(&dir, &format!("heap{table_id}"));
            catalog.entries.push(TableEntry::new(busy(table_id)));
            catalog.add_target(table_id, path, statuses);
            source.insert(busy(table_id));
        }
        let mut daemon = AutoVacuumDaemon::new(fast_config(2), Box::new(catalog), source).unwrap();
        daemon.start().unwrap();
        thread::sleep(Duration::from_millis(20));
        let start = Instant::now();
        daemon.stop();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(!daemon.is_running());
    }

    #[test]
    fn drop_stops_the_background_thread() {
        let dir = TempDir::new("daemon_drop");
        let (path, statuses) = create_table(&dir, "heap");
        let mut catalog = MockCatalog::new(vec![TableEntry::new(busy(1))], xid(1000));
        catalog.add_target(1, path, statuses);
        let source = Arc::new(MemoryTableStatsSource::new());
        source.insert(busy(1));
        let config = AutoVacuumConfig {
            naptime: Duration::from_secs(3_600),
            max_workers: 1,
            ..AutoVacuumConfig::default()
        };
        let start = Instant::now();
        {
            let mut daemon = AutoVacuumDaemon::new(config, Box::new(catalog), source).unwrap();
            daemon.start().unwrap();
        }
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
