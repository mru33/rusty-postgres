//! Parallel apply for logical replication.
//!
//! [`ParallelApply`] owns a queue of committed transactions and a fixed pool of
//! worker threads.  Each worker has its own [`ApplySink`], so independent
//! transactions run concurrently while conflicting ones serialize.
//!
//! # Dependencies
//!
//! Every change contributes a [`DependencyKey`]: the relation OID by default,
//! or a row key when a primary key is registered with
//! [`ParallelApplyHandle::set_primary_key`].  A transaction records the
//! previous transaction sequence for each key and cannot start until those
//! predecessors finish.  Transactions with disjoint keys therefore run in
//! parallel, and transactions touching the same key run in commit order.
//!
//! # Apply horizon
//!
//! Completions are recorded by sequence number.  [`ParallelApplyHandle::confirmed_flush_lsn`]
//! only advances through a contiguous prefix of the sequence, so an early
//! commit never hides an earlier unfinished transaction.
//!
//! # Ordering guarantee
//!
//! Writes that share a dependency key are applied in ascending commit LSN
//! order.  When two workers conflict on a unique constraint across different
//! keys, the outcome follows [`ConflictStrategy`] per worker; the last writer
//! is the one with the greatest commit LSN.
//!
//! # Memory
//!
//! A queued transaction stays in memory until the queue reaches
//! [`ParallelApplyConfig::queue_byte_budget`].  Past that, transactions are
//! spilled to `spill_dir` and reloaded by the worker that dequeues them.  Spill
//! files are removed on apply, on abort, and on shutdown.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rusty_storage::crc32c;
use rusty_wal::Lsn;

use crate::error::ReplicationError;
use crate::logical_client::{ApplyResult, ApplySink, SinkChange, SinkColumn};

/// Default per-worker memory budget.
pub const DEFAULT_WORKER_MEMORY_BUDGET: usize = 8 * 1024 * 1024;

/// Default queue memory budget.
pub const DEFAULT_QUEUE_BYTE_BUDGET: usize = 32 * 1024 * 1024;

/// Default wait for apply progress.
pub const DEFAULT_APPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// Configuration for [`ParallelApply`].
#[derive(Clone, Debug)]
pub struct ParallelApplyConfig {
    /// Workers that apply transactions concurrently.
    pub max_parallel_apply_workers: usize,
    /// Cap on workers applying synchronous transactions at once.
    pub max_sync_workers: usize,
    /// Memory a single worker may use for one transaction.
    pub worker_memory_budget: usize,
    /// Memory the queue may hold before spilling.
    pub queue_byte_budget: usize,
    /// Directory for spilled transactions.
    pub spill_dir: PathBuf,
}

impl ParallelApplyConfig {
    /// Creates a configuration for `workers` parallel apply workers.
    pub fn new(max_parallel_apply_workers: usize) -> Self {
        let workers = max_parallel_apply_workers.max(1);
        Self {
            max_parallel_apply_workers: workers,
            max_sync_workers: 2,
            worker_memory_budget: DEFAULT_WORKER_MEMORY_BUDGET,
            queue_byte_budget: DEFAULT_QUEUE_BYTE_BUDGET,
            spill_dir: std::env::temp_dir(),
        }
    }

    /// Sets the synchronous worker cap.
    pub fn with_max_sync_workers(mut self, max_sync_workers: usize) -> Self {
        self.max_sync_workers = max_sync_workers.max(1);
        self
    }

    /// Sets the per-worker memory budget.
    pub fn with_worker_memory_budget(mut self, bytes: usize) -> Self {
        self.worker_memory_budget = bytes;
        self
    }

    /// Sets the queue memory budget.
    pub fn with_queue_byte_budget(mut self, bytes: usize) -> Self {
        self.queue_byte_budget = bytes;
        self
    }

    /// Sets the spill directory.
    pub fn with_spill_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.spill_dir = dir.into();
        self
    }
}

/// A dependency between transactions.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DependencyKey {
    /// The whole relation.
    Relation(u32),
    /// One row identified by primary key values.
    Row {
        /// Relation OID.
        relation_id: u32,
        /// Primary key column names and values.
        values: Vec<(String, Option<String>)>,
    },
}

/// A committed transaction handed to the parallel applier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplyTransaction {
    /// Transaction id.
    pub xid: u32,
    /// LSN of the commit record.
    pub commit_lsn: Lsn,
    /// LSN just past the commit record.
    pub end_lsn: Lsn,
    /// Commit time in microseconds since PostgreSQL's epoch.
    pub commit_time: i64,
    /// Origin name, if any.
    pub origin: Option<String>,
    /// Whether this transaction is synchronous.
    pub synchronous: bool,
    /// Row changes in order.
    pub changes: Vec<SinkChange>,
    /// Truncation operations in order.
    pub truncations: Vec<Vec<u32>>,
}

impl ApplyTransaction {
    /// Creates an empty transaction.
    pub fn new(xid: u32, commit_lsn: Lsn, end_lsn: Lsn) -> Self {
        Self {
            xid,
            commit_lsn,
            end_lsn,
            commit_time: 0,
            origin: None,
            synchronous: false,
            changes: Vec::new(),
            truncations: Vec::new(),
        }
    }

    /// Sets the commit time.
    pub fn with_commit_time(mut self, commit_time: i64) -> Self {
        self.commit_time = commit_time;
        self
    }

    /// Sets the origin.
    pub fn with_origin(mut self, origin: impl Into<String>) -> Self {
        self.origin = Some(origin.into());
        self
    }

    /// Marks the transaction synchronous.
    pub fn with_synchronous(mut self, synchronous: bool) -> Self {
        self.synchronous = synchronous;
        self
    }

    /// Sets the changes.
    pub fn with_changes(mut self, changes: Vec<SinkChange>) -> Self {
        self.changes = changes;
        self
    }

    /// Adds a change.
    pub fn push_change(&mut self, change: SinkChange) {
        self.changes.push(change);
    }

    /// Adds a truncation.
    pub fn push_truncation(&mut self, relation_ids: Vec<u32>) {
        self.truncations.push(relation_ids);
    }

    /// Approximate memory used by the transaction body.
    pub fn memory_size(&self) -> usize {
        let changes: usize = self.changes.iter().map(change_size).sum();
        let truncations: usize = self.truncations.iter().map(|ids| 8 + ids.len() * 4).sum();
        64 + changes + truncations
    }

    fn dependency_keys(&self, primary_keys: &HashMap<u32, Vec<String>>) -> Vec<DependencyKey> {
        let mut keys = Vec::new();
        for change in &self.changes {
            match change {
                SinkChange::Insert { relation_id, tuple } => {
                    keys.push(row_key(*relation_id, tuple, primary_keys));
                }
                SinkChange::Update {
                    relation_id,
                    old,
                    new,
                } => {
                    if let Some(old) = old {
                        keys.push(row_key(*relation_id, old, primary_keys));
                    }
                    keys.push(row_key(*relation_id, new, primary_keys));
                }
                SinkChange::Delete { relation_id, old } => {
                    keys.push(row_key(*relation_id, old, primary_keys));
                }
                SinkChange::Sequence { sequence_id, .. } => {
                    keys.push(DependencyKey::Relation(*sequence_id));
                }
                SinkChange::Message { .. } => {}
            }
        }
        for relation_ids in &self.truncations {
            for relation_id in relation_ids {
                keys.push(DependencyKey::Relation(*relation_id));
            }
        }
        keys.sort();
        keys.dedup();
        keys
    }
}

fn row_key(
    relation_id: u32,
    tuple: &[SinkColumn],
    primary_keys: &HashMap<u32, Vec<String>>,
) -> DependencyKey {
    let Some(names) = primary_keys.get(&relation_id) else {
        return DependencyKey::Relation(relation_id);
    };
    let mut values = Vec::with_capacity(names.len());
    for name in names {
        match tuple.iter().find(|column| &column.name == name) {
            Some(column) => values.push((name.clone(), column.value.clone())),
            None => return DependencyKey::Relation(relation_id),
        }
    }
    DependencyKey::Row {
        relation_id,
        values,
    }
}

fn change_size(change: &SinkChange) -> usize {
    let tuple_size = |tuple: &[SinkColumn]| -> usize {
        tuple
            .iter()
            .map(|column| 16 + column.name.len() + column.value.as_ref().map_or(0, String::len))
            .sum()
    };
    let base = match change {
        SinkChange::Insert { tuple, .. } => tuple_size(tuple),
        SinkChange::Update { old, new, .. } => {
            old.as_ref().map_or(0, |old| tuple_size(old)) + tuple_size(new)
        }
        SinkChange::Delete { old, .. } => tuple_size(old),
        SinkChange::Message { prefix, content } => prefix.len() + content.len(),
        SinkChange::Sequence { .. } => 48,
    };
    32 + base
}

/// Snapshot of parallel apply counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ParallelApplyStats {
    /// Worker threads in the pool.
    pub workers: usize,
    /// Transactions submitted.
    pub transactions_queued: u64,
    /// Transactions fully applied.
    pub transactions_applied: u64,
    /// Conflicts reported by worker sinks.
    pub conflicts: u64,
    /// Largest observed WAL lag in bytes.
    pub max_lag: u64,
    /// Bytes currently held by the queue.
    pub queue_bytes: usize,
    /// Transactions spilled to disk.
    pub spill_count: u64,
}

/// A shared handle used by the client-side sink to feed the queue.
#[derive(Clone)]
pub struct ParallelApplyHandle {
    inner: Arc<Shared>,
}

impl ParallelApplyHandle {
    /// Submits a transaction, returning its sequence number.
    ///
    /// # Errors
    ///
    /// Returns the first worker error, or an I/O error when spilling fails.
    pub fn submit(&self, transaction: ApplyTransaction) -> Result<u64, ReplicationError> {
        let mut state = self.inner.state.lock().expect("parallel apply mutex");
        if let Some(error) = &state.error {
            return Err(ReplicationError::Client(error.clone()));
        }
        let keys = transaction.dependency_keys(&state.primary_keys);
        let deps: Vec<(DependencyKey, u64)> = keys
            .iter()
            .filter_map(|key| {
                state
                    .last_seq_for_key
                    .get(key)
                    .map(|previous| (key.clone(), *previous))
            })
            .collect();
        let bytes = transaction.memory_size();
        let body = TransactionBody {
            changes: transaction.changes.clone(),
            truncations: transaction.truncations.clone(),
        };
        let over_worker_budget =
            self.inner.worker_memory_budget > 0 && bytes > self.inner.worker_memory_budget;
        let over_queue_budget = self.inner.queue_byte_budget > 0
            && state.stats.queue_bytes + bytes > self.inner.queue_byte_budget;
        let payload = if over_worker_budget || over_queue_budget {
            let path = next_spill_path(&self.inner.spill_dir);
            write_spill(&path, &body)?;
            state.stats.spill_count += 1;
            Payload::Spilled(path)
        } else {
            state.stats.queue_bytes += bytes;
            Payload::Memory(body)
        };
        let seq = state.next_seq;
        state.next_seq += 1;
        for key in &keys {
            state.last_seq_for_key.insert(key.clone(), seq);
        }
        state.stats.transactions_queued += 1;
        state.stats.max_lag = state.stats.max_lag.max(
            transaction
                .end_lsn
                .as_u64()
                .saturating_sub(state.confirmed_flush.as_u64()),
        );
        state.entries.push_back(QueuedTransaction {
            seq,
            xid: transaction.xid,
            commit_lsn: transaction.commit_lsn,
            end_lsn: transaction.end_lsn,
            commit_time: transaction.commit_time,
            synchronous: transaction.synchronous,
            keys,
            deps,
            payload,
            bytes,
        });
        self.inner.changed.notify_all();
        Ok(seq)
    }

    /// Registers primary key columns for row-level dependencies.
    pub fn set_primary_key(&self, relation_id: u32, columns: Vec<String>) {
        let mut state = self.inner.state.lock().expect("parallel apply mutex");
        state.primary_keys.insert(relation_id, columns);
    }

    /// The contiguous applied LSN.
    pub fn confirmed_flush_lsn(&self) -> Lsn {
        self.inner
            .state
            .lock()
            .expect("parallel apply mutex")
            .confirmed_flush
    }

    /// Waits until every transaction up to `target` is applied.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::SyncRepTimeout`] on timeout and the first
    /// worker error when a transaction failed.
    pub fn wait_for_lsn(&self, target: Lsn, timeout: Duration) -> Result<Lsn, ReplicationError> {
        let deadline = Instant::now() + timeout;
        let mut state = self.inner.state.lock().expect("parallel apply mutex");
        loop {
            if let Some(error) = &state.error {
                return Err(ReplicationError::Client(error.clone()));
            }
            if state.confirmed_flush >= target {
                return Ok(state.confirmed_flush);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(ReplicationError::SyncRepTimeout { target });
            }
            let (guard, result) = self
                .inner
                .changed
                .wait_timeout(state, deadline - now)
                .expect("parallel apply mutex");
            state = guard;
            if result.timed_out() && state.confirmed_flush < target && state.error.is_none() {
                return Err(ReplicationError::SyncRepTimeout { target });
            }
        }
    }

    /// Current counters.
    pub fn stats(&self) -> ParallelApplyStats {
        let state = self.inner.state.lock().expect("parallel apply mutex");
        ParallelApplyStats {
            workers: self.inner.workers,
            transactions_queued: state.stats.transactions_queued,
            transactions_applied: state.stats.transactions_applied,
            conflicts: state.stats.conflicts,
            max_lag: state.stats.max_lag,
            queue_bytes: state.stats.queue_bytes,
            spill_count: state.stats.spill_count,
        }
    }
}

/// A pool of worker threads applying queued transactions.
pub struct ParallelApply<S: ApplySink + Send + 'static> {
    inner: Arc<Shared>,
    handles: Vec<JoinHandle<()>>,
    workers: usize,
    _sink: std::marker::PhantomData<fn() -> S>,
}

impl<S: ApplySink + Send + 'static> ParallelApply<S> {
    /// Starts `config.max_parallel_apply_workers` workers.
    ///
    /// `sink_factory` is called once per worker so each thread gets its own
    /// sink (typically one database connection per worker).
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::Config`] for a zero worker count.
    pub fn start<F>(config: ParallelApplyConfig, sink_factory: F) -> Result<Self, ReplicationError>
    where
        F: Fn() -> S + Send + Sync + 'static,
    {
        if config.max_parallel_apply_workers == 0 {
            return Err(ReplicationError::Config(
                "parallel apply needs at least one worker".to_owned(),
            ));
        }
        let workers = config.max_parallel_apply_workers;
        let inner = Arc::new(Shared::new(&config));
        let factory = Arc::new(sink_factory);
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let shared = Arc::clone(&inner);
            let factory = Arc::clone(&factory);
            let handle = std::thread::spawn(move || {
                let mut sink = factory();
                worker_loop(&mut sink, &shared);
            });
            handles.push(handle);
        }
        Ok(Self {
            inner,
            handles,
            workers,
            _sink: std::marker::PhantomData,
        })
    }

    /// A cloneable handle for submitting work and observing progress.
    pub fn handle(&self) -> ParallelApplyHandle {
        ParallelApplyHandle {
            inner: Arc::clone(&self.inner),
        }
    }

    /// Number of worker threads.
    pub fn workers(&self) -> usize {
        self.workers
    }

    /// Waits until every submitted transaction is applied.
    ///
    /// # Errors
    ///
    /// Returns a worker error or [`ReplicationError::Timeout`] when the drain
    /// takes longer than [`DEFAULT_APPLY_TIMEOUT`].
    pub fn drain(&mut self) -> Result<(), ReplicationError> {
        let deadline = Instant::now() + DEFAULT_APPLY_TIMEOUT;
        let mut state = self.inner.state.lock().expect("parallel apply mutex");
        loop {
            if let Some(error) = &state.error {
                return Err(ReplicationError::Client(error.clone()));
            }
            if state.entries.is_empty() && state.in_flight == 0 {
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(ReplicationError::Timeout {
                    waited: DEFAULT_APPLY_TIMEOUT,
                });
            }
            let (guard, _) = self
                .inner
                .changed
                .wait_timeout(state, deadline - now)
                .expect("parallel apply mutex");
            state = guard;
        }
    }

    /// Stops the workers after draining the queue and removes leftover spills.
    ///
    /// # Errors
    ///
    /// Returns the first worker error, if any.
    pub fn shutdown(&mut self) -> Result<(), ReplicationError> {
        {
            let mut state = self.inner.state.lock().expect("parallel apply mutex");
            state.shutdown = true;
            self.inner.changed.notify_all();
        }
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
        let mut state = self.inner.state.lock().expect("parallel apply mutex");
        for entry in state.entries.drain(..) {
            if let Payload::Spilled(path) = entry.payload {
                let _ = fs::remove_file(path);
            }
        }
        match state.error.take() {
            Some(error) => Err(ReplicationError::Client(error)),
            None => Ok(()),
        }
    }
}

impl<S: ApplySink + Send + 'static> Drop for ParallelApply<S> {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

struct Shared {
    state: Mutex<QueueState>,
    changed: Condvar,
    workers: usize,
    max_sync_workers: usize,
    queue_byte_budget: usize,
    worker_memory_budget: usize,
    spill_dir: PathBuf,
}

impl Shared {
    fn new(config: &ParallelApplyConfig) -> Self {
        Self {
            state: Mutex::new(QueueState {
                entries: VecDeque::new(),
                next_seq: 1,
                last_seq_for_key: HashMap::new(),
                completed_through: HashMap::new(),
                applied_end: HashMap::new(),
                next_report: 1,
                confirmed_flush: Lsn::ZERO,
                in_flight: 0,
                sync_running: 0,
                error: None,
                shutdown: false,
                primary_keys: HashMap::new(),
                stats: StatsState::default(),
            }),
            changed: Condvar::new(),
            workers: config.max_parallel_apply_workers,
            max_sync_workers: config.max_sync_workers.max(1),
            queue_byte_budget: config.queue_byte_budget,
            worker_memory_budget: config.worker_memory_budget,
            spill_dir: config.spill_dir.clone(),
        }
    }

    fn finish(&self, entry: &QueuedTransaction, outcome: Result<u64, String>) {
        let mut state = self.state.lock().expect("parallel apply mutex");
        state.in_flight -= 1;
        if entry.synchronous {
            state.sync_running = state.sync_running.saturating_sub(1);
        }
        match outcome {
            Ok(conflicts) => {
                state.stats.transactions_applied += 1;
                state.stats.conflicts += conflicts;
                for key in &entry.keys {
                    let slot = state.completed_through.entry(key.clone()).or_insert(0);
                    if *slot < entry.seq {
                        *slot = entry.seq;
                    }
                }
                state.applied_end.insert(entry.seq, entry.end_lsn);
                loop {
                    let next = state.next_report;
                    let Some(lsn) = state.applied_end.remove(&next) else {
                        break;
                    };
                    state.confirmed_flush = state.confirmed_flush.max(lsn);
                    state.next_report += 1;
                }
                if entry.payload_was_memory() {
                    state.stats.queue_bytes = state.stats.queue_bytes.saturating_sub(entry.bytes);
                }
            }
            Err(error) => {
                if state.error.is_none() {
                    state.error = Some(error);
                }
            }
        }
        drop(state);
        self.changed.notify_all();
    }
}

#[derive(Default)]
struct StatsState {
    transactions_queued: u64,
    transactions_applied: u64,
    conflicts: u64,
    max_lag: u64,
    queue_bytes: usize,
    spill_count: u64,
}

struct QueueState {
    entries: VecDeque<QueuedTransaction>,
    next_seq: u64,
    last_seq_for_key: HashMap<DependencyKey, u64>,
    completed_through: HashMap<DependencyKey, u64>,
    applied_end: HashMap<u64, Lsn>,
    next_report: u64,
    confirmed_flush: Lsn,
    in_flight: usize,
    sync_running: usize,
    error: Option<String>,
    shutdown: bool,
    primary_keys: HashMap<u32, Vec<String>>,
    stats: StatsState,
}

impl QueueState {
    fn runnable_index(&self, max_sync_workers: usize) -> Option<usize> {
        self.entries.iter().position(|entry| {
            let sync_ok = !entry.synchronous || self.sync_running < max_sync_workers;
            sync_ok
                && entry.deps.iter().all(|(key, dependency)| {
                    self.completed_through.get(key).copied().unwrap_or(0) >= *dependency
                })
        })
    }
}

struct QueuedTransaction {
    seq: u64,
    xid: u32,
    commit_lsn: Lsn,
    end_lsn: Lsn,
    commit_time: i64,
    synchronous: bool,
    keys: Vec<DependencyKey>,
    deps: Vec<(DependencyKey, u64)>,
    payload: Payload,
    bytes: usize,
}

impl QueuedTransaction {
    fn payload_was_memory(&self) -> bool {
        matches!(self.payload, Payload::Memory(_))
    }
}

enum Payload {
    Memory(TransactionBody),
    Spilled(PathBuf),
}

struct TransactionBody {
    changes: Vec<SinkChange>,
    truncations: Vec<Vec<u32>>,
}

fn worker_loop<S: ApplySink>(sink: &mut S, shared: &Shared) {
    loop {
        let mut entry = {
            let mut state = shared.state.lock().expect("parallel apply mutex");
            loop {
                if state.error.is_some() {
                    return;
                }
                if let Some(index) = state.runnable_index(shared.max_sync_workers) {
                    let entry = state.entries.remove(index).expect("index is valid");
                    state.in_flight += 1;
                    if entry.synchronous {
                        state.sync_running += 1;
                    }
                    break entry;
                }
                if state.shutdown && state.entries.is_empty() && state.in_flight == 0 {
                    return;
                }
                state = shared.changed.wait(state).expect("parallel apply mutex");
            }
        };
        let body = match entry.payload.take() {
            Ok(body) => body,
            Err(error) => {
                shared.finish(&entry, Err(error.to_string()));
                continue;
            }
        };
        let outcome = apply_transaction(sink, &entry, &body);
        shared.finish(&entry, outcome);
    }
}

fn apply_transaction<S: ApplySink>(
    sink: &mut S,
    entry: &QueuedTransaction,
    body: &TransactionBody,
) -> Result<u64, String> {
    let mut conflicts = 0u64;
    sink.begin(entry.xid, entry.commit_time)
        .map_err(|error| error.to_string())?;
    for change in &body.changes {
        match sink.apply(change).map_err(|error| error.to_string())? {
            ApplyResult::Applied => {}
            ApplyResult::Conflict(_) => conflicts += 1,
        }
    }
    for relation_ids in &body.truncations {
        match sink
            .truncate(relation_ids)
            .map_err(|error| error.to_string())?
        {
            ApplyResult::Applied => {}
            ApplyResult::Conflict(_) => conflicts += 1,
        }
    }
    sink.commit_at(entry.xid, entry.commit_lsn, entry.end_lsn)
        .map_err(|error| error.to_string())?;
    Ok(conflicts)
}

impl Payload {
    fn take(&mut self) -> Result<TransactionBody, ReplicationError> {
        match self {
            Self::Memory(body) => Ok(std::mem::replace(
                body,
                TransactionBody {
                    changes: Vec::new(),
                    truncations: Vec::new(),
                },
            )),
            Self::Spilled(path) => {
                let body = read_spill(path)?;
                let _ = fs::remove_file(&path);
                Ok(body)
            }
        }
    }
}

fn next_spill_path(dir: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(
        "rusty_replication_apply_{}_{id}.spill",
        std::process::id()
    ))
}

const SPILL_MAGIC: [u8; 4] = *b"PAY1";

fn write_spill(path: &Path, body: &TransactionBody) -> Result<(), ReplicationError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut blob = Blob::new();
    blob.bytes.extend_from_slice(&SPILL_MAGIC);
    blob.u32(body.changes.len() as u32);
    for change in &body.changes {
        encode_change(&mut blob, change)?;
    }
    blob.u32(body.truncations.len() as u32);
    for relation_ids in &body.truncations {
        blob.u32(relation_ids.len() as u32);
        for relation_id in relation_ids {
            blob.u32(*relation_id);
        }
    }
    let crc = crc32c(&blob.bytes);
    blob.u32(crc);
    let mut file = fs::File::create(path)?;
    use std::io::Write;
    file.write_all(&blob.bytes)?;
    file.sync_all()?;
    Ok(())
}

fn read_spill(path: &Path) -> Result<TransactionBody, ReplicationError> {
    let bytes = fs::read(path)?;
    if bytes.len() < 4 {
        return Err(ReplicationError::corrupt("spill file is truncated"));
    }
    let (body, crc_bytes) = bytes.split_at(bytes.len() - 4);
    let stored = u32::from_le_bytes(
        crc_bytes
            .try_into()
            .map_err(|_| ReplicationError::corrupt("spill checksum is truncated"))?,
    );
    if crc32c(body) != stored {
        return Err(ReplicationError::corrupt("spill file checksum mismatch"));
    }
    let mut reader = BlobReader::new(body);
    if reader.take(4)? != SPILL_MAGIC {
        return Err(ReplicationError::corrupt("spill file magic mismatch"));
    }
    let count = reader.u32()? as usize;
    let mut changes = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        changes.push(decode_change(&mut reader)?);
    }
    let truncation_count = reader.u32()? as usize;
    let mut truncations = Vec::with_capacity(truncation_count.min(1024));
    for _ in 0..truncation_count {
        let relation_count = reader.u32()? as usize;
        let mut relation_ids = Vec::with_capacity(relation_count.min(1024));
        for _ in 0..relation_count {
            relation_ids.push(reader.u32()?);
        }
        truncations.push(relation_ids);
    }
    reader.finish()?;
    Ok(TransactionBody {
        changes,
        truncations,
    })
}

fn encode_change(blob: &mut Blob, change: &SinkChange) -> Result<(), ReplicationError> {
    match change {
        SinkChange::Insert { relation_id, tuple } => {
            blob.u8(1);
            blob.u32(*relation_id);
            encode_tuple(blob, tuple);
        }
        SinkChange::Update {
            relation_id,
            old,
            new,
        } => {
            blob.u8(2);
            blob.u32(*relation_id);
            match old {
                Some(old) => {
                    blob.u8(1);
                    encode_tuple(blob, old);
                }
                None => blob.u8(0),
            }
            encode_tuple(blob, new);
        }
        SinkChange::Delete { relation_id, old } => {
            blob.u8(3);
            blob.u32(*relation_id);
            encode_tuple(blob, old);
        }
        SinkChange::Message { prefix, content } => {
            blob.u8(4);
            blob.string(prefix);
            blob.bytes(content);
        }
        SinkChange::Sequence {
            sequence_id,
            transaction_state,
            last_value,
            increment,
            max_value,
            min_value,
            cache,
        } => {
            blob.u8(5);
            blob.u32(*sequence_id);
            blob.u8(*transaction_state);
            blob.i64(*last_value);
            blob.i64(*increment);
            blob.i64(*max_value);
            blob.i64(*min_value);
            blob.i64(*cache);
        }
    }
    Ok(())
}

fn decode_change(reader: &mut BlobReader<'_>) -> Result<SinkChange, ReplicationError> {
    Ok(match reader.u8()? {
        1 => SinkChange::Insert {
            relation_id: reader.u32()?,
            tuple: decode_tuple(reader)?,
        },
        2 => SinkChange::Update {
            relation_id: reader.u32()?,
            old: match reader.u8()? {
                0 => None,
                1 => Some(decode_tuple(reader)?),
                _ => return Err(ReplicationError::corrupt("invalid spill tuple flag")),
            },
            new: decode_tuple(reader)?,
        },
        3 => SinkChange::Delete {
            relation_id: reader.u32()?,
            old: decode_tuple(reader)?,
        },
        4 => SinkChange::Message {
            prefix: reader.string()?,
            content: reader.bytes()?,
        },
        5 => SinkChange::Sequence {
            sequence_id: reader.u32()?,
            transaction_state: reader.u8()?,
            last_value: reader.i64()?,
            increment: reader.i64()?,
            max_value: reader.i64()?,
            min_value: reader.i64()?,
            cache: reader.i64()?,
        },
        other => {
            return Err(ReplicationError::corrupt(format!(
                "unknown spilled change kind {other}"
            )));
        }
    })
}

fn encode_tuple(blob: &mut Blob, tuple: &[SinkColumn]) {
    blob.u32(tuple.len() as u32);
    for column in tuple {
        blob.string(&column.name);
        match &column.value {
            Some(value) => {
                blob.u32(value.len() as u32);
                blob.raw(value.as_bytes());
            }
            None => blob.u32(u32::MAX),
        }
    }
}

fn decode_tuple(reader: &mut BlobReader<'_>) -> Result<Vec<SinkColumn>, ReplicationError> {
    let count = reader.u32()? as usize;
    let mut tuple = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        let name = reader.string()?;
        let len = reader.u32()? as usize;
        let value = if len == usize::MAX {
            None
        } else {
            Some(
                std::str::from_utf8(reader.take(len)?)
                    .map_err(|_| ReplicationError::corrupt("spill string is not UTF-8"))?
                    .to_owned(),
            )
        };
        tuple.push(SinkColumn { name, value });
    }
    Ok(tuple)
}

struct Blob {
    bytes: Vec<u8>,
}

impl Blob {
    fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    fn raw(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }

    fn u8(&mut self, value: u8) {
        self.bytes.push(value);
    }

    fn u32(&mut self, value: u32) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn i64(&mut self, value: i64) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn string(&mut self, value: &str) {
        self.u32(value.len() as u32);
        self.raw(value.as_bytes());
    }

    fn bytes(&mut self, value: &[u8]) {
        self.u32(value.len() as u32);
        self.raw(value);
    }
}

struct BlobReader<'a> {
    data: &'a [u8],
}

impl<'a> BlobReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], ReplicationError> {
        if self.data.len() < len {
            return Err(ReplicationError::corrupt("spill file is truncated"));
        }
        let (head, tail) = self.data.split_at(len);
        self.data = tail;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, ReplicationError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, ReplicationError> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| ReplicationError::corrupt("truncated spill u32"))?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn i64(&mut self) -> Result<i64, ReplicationError> {
        let bytes: [u8; 8] = self
            .take(8)?
            .try_into()
            .map_err(|_| ReplicationError::corrupt("truncated spill i64"))?;
        Ok(i64::from_le_bytes(bytes))
    }

    fn string(&mut self) -> Result<String, ReplicationError> {
        let len = self.u32()? as usize;
        let bytes = self.take(len)?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| ReplicationError::corrupt("spill string is not UTF-8"))
    }

    fn bytes(&mut self) -> Result<Vec<u8>, ReplicationError> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }

    fn finish(&self) -> Result<(), ReplicationError> {
        if self.data.is_empty() {
            Ok(())
        } else {
            Err(ReplicationError::corrupt("trailing bytes in spill file"))
        }
    }
}

/// An [`ApplySink`] that forwards whole transactions to a [`ParallelApply`]
/// worker pool.
pub struct ParallelApplySink {
    handle: ParallelApplyHandle,
    current: Option<PendingApply>,
}

struct PendingApply {
    xid: u32,
    commit_time: i64,
    changes: Vec<SinkChange>,
    truncations: Vec<Vec<u32>>,
}

impl ParallelApplySink {
    /// Creates a sink feeding `handle`.
    pub fn new(handle: ParallelApplyHandle) -> Self {
        Self {
            handle,
            current: None,
        }
    }

    /// The queue handle.
    pub fn handle(&self) -> &ParallelApplyHandle {
        &self.handle
    }
}

impl ApplySink for ParallelApplySink {
    fn begin(&mut self, xid: u32, commit_time: i64) -> Result<(), ReplicationError> {
        self.current = Some(PendingApply {
            xid,
            commit_time,
            changes: Vec::new(),
            truncations: Vec::new(),
        });
        Ok(())
    }

    fn apply(&mut self, change: &SinkChange) -> Result<ApplyResult, ReplicationError> {
        let current = self.current.as_mut().ok_or_else(|| {
            ReplicationError::protocol("change outside a transaction in parallel apply sink")
        })?;
        current.changes.push(change.clone());
        Ok(ApplyResult::Applied)
    }

    fn truncate(&mut self, relation_ids: &[u32]) -> Result<ApplyResult, ReplicationError> {
        match self.current.as_mut() {
            Some(current) => current.truncations.push(relation_ids.to_vec()),
            None => {
                let mut transaction = ApplyTransaction::new(0, Lsn::ZERO, Lsn::ZERO);
                transaction.push_truncation(relation_ids.to_vec());
                self.handle.submit(transaction)?;
            }
        }
        Ok(ApplyResult::Applied)
    }

    fn commit_at(
        &mut self,
        xid: u32,
        commit_lsn: Lsn,
        end_lsn: Lsn,
    ) -> Result<(), ReplicationError> {
        let pending = self.current.take().ok_or_else(|| {
            ReplicationError::protocol("commit without a transaction in parallel apply sink")
        })?;
        if pending.xid != xid {
            return Err(ReplicationError::protocol(format!(
                "commit for xid {xid} but buffered xid {}",
                pending.xid
            )));
        }
        self.handle.submit(ApplyTransaction {
            xid,
            commit_lsn,
            end_lsn,
            commit_time: pending.commit_time,
            origin: None,
            synchronous: false,
            changes: pending.changes,
            truncations: pending.truncations,
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Condvar, Mutex};
    use std::time::Duration;

    use rusty_wal::Lsn;

    use super::{ApplyTransaction, ParallelApply, ParallelApplyConfig, ParallelApplySink};
    use crate::error::ReplicationError;
    use crate::logical_client::{
        ApplyConflict, ApplyResult, ApplySink, ConflictKind, LogicalReplicationClient, SinkChange,
        SinkColumn,
    };
    use crate::pgoutput::{
        PgOutputMessage, RelationColumn, RelationMessage, TupleColumn, TupleData,
    };
    use crate::test_support::TempDir;

    #[derive(Default)]
    struct TestLog {
        running: AtomicUsize,
        max_running: AtomicUsize,
        order: Mutex<Vec<u32>>,
        commits: Mutex<Vec<(u32, Lsn)>>,
        blocked: Mutex<HashSet<u32>>,
        changed: Condvar,
    }

    impl TestLog {
        fn block(&self, relation_id: u32) {
            self.blocked.lock().unwrap().insert(relation_id);
        }

        fn release(&self, relation_id: u32) {
            self.blocked.lock().unwrap().remove(&relation_id);
            self.changed.notify_all();
        }

        fn wait_unblocked(&self, relation_id: u32) {
            let mut blocked = self.blocked.lock().unwrap();
            while blocked.contains(&relation_id) {
                blocked = self.changed.wait(blocked).unwrap();
            }
        }

        fn order(&self) -> Vec<u32> {
            self.order.lock().unwrap().clone()
        }
    }

    struct TestSink {
        log: Arc<TestLog>,
        conflicts: HashSet<u32>,
        errors: HashSet<u32>,
        barrier: Option<Arc<Barrier>>,
        delay: Option<Duration>,
    }

    impl ApplySink for TestSink {
        fn apply(&mut self, change: &SinkChange) -> Result<ApplyResult, ReplicationError> {
            let relation_id = change_relation(change);
            let running = self.log.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.log.max_running.fetch_max(running, Ordering::SeqCst);
            self.log.wait_unblocked(relation_id);
            if let Some(barrier) = &self.barrier {
                barrier.wait();
            }
            if let Some(delay) = self.delay {
                std::thread::sleep(delay);
            }
            self.log.order.lock().unwrap().push(relation_id);
            self.log.running.fetch_sub(1, Ordering::SeqCst);
            self.log.changed.notify_all();
            if self.errors.contains(&relation_id) {
                return Err(ReplicationError::Client("test error".to_owned()));
            }
            if self.conflicts.contains(&relation_id) {
                return Ok(ApplyResult::Conflict(ApplyConflict {
                    relation_id,
                    kind: ConflictKind::Other,
                    reason: "test conflict".to_owned(),
                }));
            }
            Ok(ApplyResult::Applied)
        }

        fn commit_at(
            &mut self,
            xid: u32,
            _commit_lsn: Lsn,
            end_lsn: Lsn,
        ) -> Result<(), ReplicationError> {
            self.log.commits.lock().unwrap().push((xid, end_lsn));
            Ok(())
        }
    }

    fn change_relation(change: &SinkChange) -> u32 {
        match change {
            SinkChange::Insert { relation_id, .. }
            | SinkChange::Update { relation_id, .. }
            | SinkChange::Delete { relation_id, .. } => *relation_id,
            SinkChange::Sequence { sequence_id, .. } => *sequence_id,
            SinkChange::Message { .. } => 0,
        }
    }

    fn transaction(xid: u32, relation_id: u32, commit: u64, end: u64) -> ApplyTransaction {
        ApplyTransaction::new(xid, Lsn::new(commit), Lsn::new(end)).with_changes(vec![
            SinkChange::Insert {
                relation_id,
                tuple: vec![SinkColumn {
                    name: "id".to_owned(),
                    value: Some(xid.to_string()),
                }],
            },
        ])
    }

    fn config(workers: usize) -> ParallelApplyConfig {
        ParallelApplyConfig::new(workers).with_spill_dir(std::env::temp_dir())
    }

    fn start(
        workers: usize,
        log: Arc<TestLog>,
        conflicts: &[u32],
        errors: &[u32],
    ) -> ParallelApply<TestSink> {
        let conflicts: HashSet<u32> = conflicts.iter().copied().collect();
        let errors: HashSet<u32> = errors.iter().copied().collect();
        ParallelApply::start(config(workers), move || TestSink {
            log: Arc::clone(&log),
            conflicts: conflicts.clone(),
            errors: errors.clone(),
            barrier: None,
            delay: None,
        })
        .unwrap()
    }

    #[test]
    fn independent_transactions_run_in_parallel() {
        let log = Arc::new(TestLog::default());
        let barrier = Arc::new(Barrier::new(2));
        let shared = Arc::clone(&log);
        let barrier_clone = Arc::clone(&barrier);
        let mut apply = ParallelApply::start(config(2), move || TestSink {
            log: Arc::clone(&shared),
            conflicts: HashSet::new(),
            errors: HashSet::new(),
            barrier: Some(Arc::clone(&barrier_clone)),
            delay: None,
        })
        .unwrap();
        let handle = apply.handle();
        handle.submit(transaction(1, 1, 10, 20)).unwrap();
        handle.submit(transaction(2, 2, 20, 30)).unwrap();
        handle
            .wait_for_lsn(Lsn::new(30), Duration::from_secs(2))
            .unwrap();
        assert!(log.max_running.load(Ordering::SeqCst) >= 2);
        apply.drain().unwrap();
    }

    #[test]
    fn dependent_transactions_serialize() {
        let log = Arc::new(TestLog::default());
        let shared = Arc::clone(&log);
        let mut apply = ParallelApply::start(config(4), move || TestSink {
            log: Arc::clone(&shared),
            conflicts: HashSet::new(),
            errors: HashSet::new(),
            barrier: None,
            delay: Some(Duration::from_millis(10)),
        })
        .unwrap();
        let handle = apply.handle();
        handle.submit(transaction(1, 1, 10, 20)).unwrap();
        handle.submit(transaction(2, 1, 20, 30)).unwrap();
        handle
            .wait_for_lsn(Lsn::new(30), Duration::from_secs(2))
            .unwrap();
        assert_eq!(log.max_running.load(Ordering::SeqCst), 1);
        assert_eq!(log.order(), [1, 1]);
        apply.drain().unwrap();
    }

    #[test]
    fn lsn_horizon_waits_for_earlier_transactions() {
        let log = Arc::new(TestLog::default());
        log.block(1);
        let shared = Arc::clone(&log);
        let mut apply = ParallelApply::start(config(2), move || TestSink {
            log: Arc::clone(&shared),
            conflicts: HashSet::new(),
            errors: HashSet::new(),
            barrier: None,
            delay: None,
        })
        .unwrap();
        let handle = apply.handle();
        handle.submit(transaction(1, 1, 10, 20)).unwrap();
        handle.submit(transaction(2, 2, 20, 30)).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(handle.confirmed_flush_lsn(), Lsn::ZERO);
        assert!(matches!(
            handle.wait_for_lsn(Lsn::new(30), Duration::from_millis(20)),
            Err(ReplicationError::SyncRepTimeout { .. })
        ));
        log.release(1);
        handle
            .wait_for_lsn(Lsn::new(30), Duration::from_secs(2))
            .unwrap();
        assert_eq!(handle.confirmed_flush_lsn(), Lsn::new(30));
        apply.drain().unwrap();
    }

    #[test]
    fn conflicts_are_counted_under_concurrency() {
        let log = Arc::new(TestLog::default());
        let mut apply = start(3, Arc::clone(&log), &[1, 2, 3], &[]);
        let handle = apply.handle();
        for xid in 1..=3 {
            handle
                .submit(transaction(xid, xid, xid as u64 * 10, xid as u64 * 10 + 5))
                .unwrap();
        }
        handle
            .wait_for_lsn(Lsn::new(35), Duration::from_secs(2))
            .unwrap();
        assert_eq!(handle.stats().conflicts, 3);
        apply.drain().unwrap();
    }

    #[test]
    fn worker_errors_surface() {
        let log = Arc::new(TestLog::default());
        let mut apply = start(2, Arc::clone(&log), &[], &[1]);
        let handle = apply.handle();
        handle.submit(transaction(1, 1, 10, 20)).unwrap();
        assert!(matches!(
            handle.wait_for_lsn(Lsn::new(20), Duration::from_secs(2)),
            Err(ReplicationError::Client(_))
        ));
        assert!(apply.shutdown().is_err());
    }

    #[test]
    fn same_row_dependencies_only_serialize_matching_keys() {
        let log = Arc::new(TestLog::default());
        let barrier = Arc::new(Barrier::new(2));
        let shared = Arc::clone(&log);
        let barrier_clone = Arc::clone(&barrier);
        let mut apply = ParallelApply::start(config(2), move || TestSink {
            log: Arc::clone(&shared),
            conflicts: HashSet::new(),
            errors: HashSet::new(),
            barrier: Some(Arc::clone(&barrier_clone)),
            delay: None,
        })
        .unwrap();
        let handle = apply.handle();
        handle.set_primary_key(1, vec!["id".to_owned()]);
        handle.submit(transaction(1, 1, 10, 20)).unwrap();
        handle.submit(transaction(2, 1, 20, 30)).unwrap();
        handle
            .wait_for_lsn(Lsn::new(30), Duration::from_secs(2))
            .unwrap();
        assert!(log.max_running.load(Ordering::SeqCst) >= 2);
        apply.drain().unwrap();
    }

    #[test]
    fn sync_worker_cap_limits_synchronous_transactions() {
        let log = Arc::new(TestLog::default());
        let shared = Arc::clone(&log);
        let config = config(4).with_max_sync_workers(1);
        let mut apply = ParallelApply::start(config, move || TestSink {
            log: Arc::clone(&shared),
            conflicts: HashSet::new(),
            errors: HashSet::new(),
            barrier: None,
            delay: Some(Duration::from_millis(5)),
        })
        .unwrap();
        let handle = apply.handle();
        handle
            .submit(transaction(1, 1, 10, 20).with_synchronous(true))
            .unwrap();
        handle
            .submit(transaction(2, 2, 20, 30).with_synchronous(true))
            .unwrap();
        handle
            .wait_for_lsn(Lsn::new(30), Duration::from_secs(2))
            .unwrap();
        assert_eq!(log.max_running.load(Ordering::SeqCst), 1);
        apply.drain().unwrap();
    }

    #[test]
    fn spill_and_cleanup_roundtrip() {
        let spill = TempDir::new("parallel_spill");
        let log = Arc::new(TestLog::default());
        log.block(1);
        let shared = Arc::clone(&log);
        let config = ParallelApplyConfig::new(1)
            .with_queue_byte_budget(1)
            .with_spill_dir(spill.path());
        let mut apply = ParallelApply::start(config, move || TestSink {
            log: Arc::clone(&shared),
            conflicts: HashSet::new(),
            errors: HashSet::new(),
            barrier: None,
            delay: None,
        })
        .unwrap();
        let handle = apply.handle();
        handle.submit(transaction(1, 1, 10, 20)).unwrap();
        for xid in 2..=10 {
            handle
                .submit(transaction(xid, xid, xid as u64 * 10, xid as u64 * 10 + 5))
                .unwrap();
        }
        assert!(handle.stats().spill_count > 0);
        assert!(std::fs::read_dir(spill.path()).unwrap().next().is_some());
        log.release(1);
        handle
            .wait_for_lsn(Lsn::new(105), Duration::from_secs(5))
            .unwrap();
        apply.drain().unwrap();
        assert!(std::fs::read_dir(spill.path()).unwrap().next().is_none());
    }

    #[test]
    fn shutdown_drains_the_queue() {
        let log = Arc::new(TestLog::default());
        let mut apply = start(2, Arc::clone(&log), &[], &[]);
        let handle = apply.handle();
        for xid in 1..=5 {
            handle
                .submit(transaction(xid, xid, xid as u64 * 10, xid as u64 * 10 + 5))
                .unwrap();
        }
        apply.shutdown().unwrap();
        assert_eq!(handle.stats().transactions_applied, 5);
        assert_eq!(log.order().len(), 5);
    }

    #[test]
    fn single_worker_matches_serial_order() {
        let log = Arc::new(TestLog::default());
        let mut apply = start(1, Arc::clone(&log), &[], &[]);
        let handle = apply.handle();
        let mut expected = Vec::new();
        for xid in 1..=4 {
            handle
                .submit(transaction(xid, xid, xid as u64 * 10, xid as u64 * 10 + 5))
                .unwrap();
            expected.push(xid);
        }
        apply.drain().unwrap();
        assert_eq!(log.order(), expected);
    }

    #[test]
    fn stats_report_workers_and_lag() {
        let log = Arc::new(TestLog::default());
        let mut apply = start(2, Arc::clone(&log), &[], &[]);
        let handle = apply.handle();
        assert_eq!(handle.stats().workers, 2);
        handle.submit(transaction(1, 1, 10, 100)).unwrap();
        apply.drain().unwrap();
        let stats = handle.stats();
        assert_eq!(stats.transactions_queued, 1);
        assert_eq!(stats.transactions_applied, 1);
        assert_eq!(stats.max_lag, 100);
        assert_eq!(stats.queue_bytes, 0);
    }

    #[test]
    fn wait_times_out_without_progress() {
        let log = Arc::new(TestLog::default());
        let apply = start(1, Arc::clone(&log), &[], &[]);
        let handle = apply.handle();
        assert!(matches!(
            handle.wait_for_lsn(Lsn::new(1), Duration::from_millis(10)),
            Err(ReplicationError::SyncRepTimeout { .. })
        ));
    }

    #[test]
    fn client_feeds_the_parallel_queue() {
        let log = Arc::new(TestLog::default());
        let shared = Arc::clone(&log);
        let mut apply = ParallelApply::start(config(2), move || TestSink {
            log: Arc::clone(&shared),
            conflicts: HashSet::new(),
            errors: HashSet::new(),
            barrier: None,
            delay: None,
        })
        .unwrap();
        let handle = apply.handle();
        let sink = ParallelApplySink::new(handle.clone());
        let mut client = LogicalReplicationClient::new(sink);
        client
            .handle(&PgOutputMessage::Relation(relation()))
            .unwrap();
        client
            .handle(&PgOutputMessage::Begin {
                final_lsn: Lsn::new(1),
                commit_time: 0,
                xid: 7,
            })
            .unwrap();
        client
            .handle(&PgOutputMessage::Insert {
                relation_id: 1,
                new: TupleData::new(vec![TupleColumn::Text(b"1".to_vec())]),
            })
            .unwrap();
        client
            .handle(&PgOutputMessage::Commit {
                flags: 0,
                commit_lsn: Lsn::new(10),
                end_lsn: Lsn::new(20),
                commit_time: 0,
            })
            .unwrap();
        handle
            .wait_for_lsn(Lsn::new(20), Duration::from_secs(2))
            .unwrap();
        assert_eq!(log.order(), [1]);
        apply.drain().unwrap();
    }

    fn relation() -> RelationMessage {
        RelationMessage {
            relation_id: 1,
            namespace: "public".to_owned(),
            name: "items".to_owned(),
            replica_identity: b'd',
            columns: vec![RelationColumn {
                flags: 1,
                name: "id".to_owned(),
                type_oid: 23,
                type_modifier: -1,
            }],
        }
    }

    #[test]
    fn error_cleanup_removes_spill_files() {
        let spill = TempDir::new("parallel_error_spill");
        let log = Arc::new(TestLog::default());
        log.block(1);
        let shared = Arc::clone(&log);
        let config = ParallelApplyConfig::new(1)
            .with_queue_byte_budget(1)
            .with_spill_dir(spill.path());
        let mut apply = ParallelApply::start(config, move || TestSink {
            log: Arc::clone(&shared),
            conflicts: HashSet::new(),
            errors: [1u32].into_iter().collect(),
            barrier: None,
            delay: None,
        })
        .unwrap();
        let handle = apply.handle();
        handle.submit(transaction(1, 1, 10, 20)).unwrap();
        for xid in 2..=6 {
            handle
                .submit(transaction(xid, xid, xid as u64 * 10, xid as u64 * 10 + 5))
                .unwrap();
        }
        assert!(handle.stats().spill_count > 0);
        assert!(std::fs::read_dir(spill.path()).unwrap().next().is_some());
        log.release(1);
        assert!(apply.shutdown().is_err());
        assert!(std::fs::read_dir(spill.path()).unwrap().next().is_none());
    }

    #[test]
    fn empty_shutdown_is_clean() {
        let log = Arc::new(TestLog::default());
        let mut apply = start(2, log, &[], &[]);
        apply.shutdown().unwrap();
    }

    #[test]
    fn same_key_transactions_apply_in_commit_order() {
        let log = Arc::new(TestLog::default());
        let mut apply = start(2, Arc::clone(&log), &[], &[]);
        let handle = apply.handle();
        handle.submit(transaction(1, 1, 10, 20)).unwrap();
        handle.submit(transaction(2, 1, 20, 30)).unwrap();
        handle.submit(transaction(3, 1, 30, 40)).unwrap();
        apply.drain().unwrap();
        assert_eq!(log.order(), [1, 1, 1]);
        let commits = log.commits.lock().unwrap().clone();
        assert_eq!(
            commits.iter().map(|(xid, _)| *xid).collect::<Vec<_>>(),
            [1, 2, 3]
        );
    }
}
