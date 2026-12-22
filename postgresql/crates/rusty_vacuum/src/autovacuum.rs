//! Autovacuum: thresholds, a task queue and worker threads.
//!
//! [`AutoVacuumConfig`] holds the per-table thresholds: a base value plus a
//! fraction of the live tuple count, the same shape PostgreSQL uses for
//! `autovacuum_vacuum_threshold`, `autovacuum_vacuum_scale_factor`,
//! `autovacuum_analyze_threshold` and their insert variants. A
//! [`TableActivity`] snapshot is compared against them to decide whether a
//! relation needs vacuum, freezing or an analyze.
//!
//! [`AutoVacuum`] owns the shared [`AutoVacuumQueue`] and a pool of std worker
//! threads. Workers wait on the queue with a condvar for at most
//! [`AutoVacuumConfig::naptime`], take one task at a time, and exit promptly
//! when the shutdown flag is raised and the condvar is notified.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rusty_mvcc::TransactionId;

use crate::error::VacuumError;
use crate::horizon::xid_age;

/// Counters the launcher reads for one relation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableActivity {
    /// Identifier of the relation.
    pub table_id: u32,
    /// Tuples currently visible.
    pub live_tuples: u64,
    /// Tuples known to be dead.
    pub dead_tuples: u64,
    /// Rows changed since the last analyze.
    pub modifications_since_analyze: u64,
    /// Rows inserted since the last vacuum.
    pub inserts_since_vacuum: u64,
    /// The relation's `relfrozenxid`, used for wraparound protection.
    pub relfrozenxid: TransactionId,
}

impl TableActivity {
    /// Creates an activity snapshot with no counts.
    #[must_use]
    pub fn new(table_id: u32, relfrozenxid: TransactionId) -> Self {
        Self {
            table_id,
            live_tuples: 0,
            dead_tuples: 0,
            modifications_since_analyze: 0,
            inserts_since_vacuum: 0,
            relfrozenxid,
        }
    }

    /// Sets the live tuple count.
    #[must_use]
    pub fn with_live_tuples(mut self, live_tuples: u64) -> Self {
        self.live_tuples = live_tuples;
        self
    }

    /// Sets the dead tuple count.
    #[must_use]
    pub fn with_dead_tuples(mut self, dead_tuples: u64) -> Self {
        self.dead_tuples = dead_tuples;
        self
    }

    /// Sets the number of changes since the last analyze.
    #[must_use]
    pub fn with_modifications_since_analyze(mut self, modifications: u64) -> Self {
        self.modifications_since_analyze = modifications;
        self
    }

    /// Sets the number of inserts since the last vacuum.
    #[must_use]
    pub fn with_inserts_since_vacuum(mut self, inserts: u64) -> Self {
        self.inserts_since_vacuum = inserts;
        self
    }
}

/// Work the launcher asks a worker to do for one relation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AutoVacuumAction {
    /// Run a vacuum pass.
    Vacuum,
    /// Recompute planner statistics.
    Analyze,
    /// Force freezing for wraparound protection.
    Freeze,
}

/// One unit of work handed to a worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoVacuumTask {
    /// Relation the task applies to.
    pub table_id: u32,
    /// Actions to perform, in order.
    pub actions: Vec<AutoVacuumAction>,
    /// The activity snapshot that triggered the task.
    pub activity: TableActivity,
}

impl AutoVacuumTask {
    /// Returns `true` when the task includes `action`.
    #[must_use]
    pub fn includes(&self, action: AutoVacuumAction) -> bool {
        self.actions.contains(&action)
    }
}

/// Autovacuum thresholds and worker-pool settings.
#[derive(Debug, Clone, PartialEq)]
pub struct AutoVacuumConfig {
    /// How long an idle worker sleeps before looking at the queue again.
    pub naptime: Duration,
    /// Base dead-tuple count before vacuum (`autovacuum_vacuum_threshold`).
    pub vacuum_threshold: u64,
    /// Fraction of live tuples added to the vacuum threshold.
    pub vacuum_scale_factor: f64,
    /// Base change count before analyze (`autovacuum_analyze_threshold`).
    pub analyze_threshold: u64,
    /// Fraction of live tuples added to the analyze threshold.
    pub analyze_scale_factor: f64,
    /// Base insert count before vacuum (`autovacuum_vacuum_insert_threshold`).
    pub insert_threshold: u64,
    /// Fraction of live tuples added to the insert threshold.
    pub insert_scale_factor: f64,
    /// `relfrozenxid` age at which freezing is forced
    /// (`autovacuum_freeze_max_age`).
    pub freeze_max_age: u32,
    /// Upper bound on worker threads.
    pub max_workers: usize,
}

impl Default for AutoVacuumConfig {
    fn default() -> Self {
        Self {
            naptime: Duration::from_secs(60),
            vacuum_threshold: 50,
            vacuum_scale_factor: 0.2,
            analyze_threshold: 50,
            analyze_scale_factor: 0.1,
            insert_threshold: 1_000,
            insert_scale_factor: 0.1,
            freeze_max_age: 200_000_000,
            max_workers: 3,
        }
    }
}

impl AutoVacuumConfig {
    /// Returns a configuration with the default values.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Checks the configuration for unusable values.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError::Config`] when the worker count is zero, the
    /// naptime is zero or a scale factor is negative or not finite.
    pub fn validate(&self) -> Result<(), VacuumError> {
        if self.max_workers == 0 {
            return Err(VacuumError::Config(
                "autovacuum_max_workers must be at least 1".into(),
            ));
        }
        if self.naptime.is_zero() {
            return Err(VacuumError::Config(
                "autovacuum_naptime must be positive".into(),
            ));
        }
        let factors = [
            ("autovacuum_vacuum_scale_factor", self.vacuum_scale_factor),
            ("autovacuum_analyze_scale_factor", self.analyze_scale_factor),
            (
                "autovacuum_vacuum_insert_scale_factor",
                self.insert_scale_factor,
            ),
        ];
        for (name, value) in factors {
            if !value.is_finite() || value < 0.0 {
                return Err(VacuumError::Config(format!(
                    "{name} must be a finite non-negative number"
                )));
            }
        }
        Ok(())
    }

    /// The dead-tuple count that triggers a vacuum for a table with
    /// `live_tuples` rows.
    #[must_use]
    pub fn effective_vacuum_threshold(&self, live_tuples: u64) -> f64 {
        self.vacuum_threshold as f64 + self.vacuum_scale_factor * live_tuples as f64
    }

    /// The change count that triggers an analyze for a table with
    /// `live_tuples` rows.
    #[must_use]
    pub fn effective_analyze_threshold(&self, live_tuples: u64) -> f64 {
        self.analyze_threshold as f64 + self.analyze_scale_factor * live_tuples as f64
    }

    /// The insert count that triggers an insert-driven vacuum.
    #[must_use]
    pub fn effective_insert_threshold(&self, live_tuples: u64) -> f64 {
        self.insert_threshold as f64 + self.insert_scale_factor * live_tuples as f64
    }

    /// Returns `true` when the dead tuple count crosses the vacuum threshold.
    #[must_use]
    pub fn vacuum_needed(&self, activity: &TableActivity) -> bool {
        activity.dead_tuples as f64 >= self.effective_vacuum_threshold(activity.live_tuples)
    }

    /// Returns `true` when enough rows were inserted to justify a vacuum.
    #[must_use]
    pub fn insert_vacuum_needed(&self, activity: &TableActivity) -> bool {
        activity.inserts_since_vacuum as f64
            >= self.effective_insert_threshold(activity.live_tuples)
    }

    /// Returns `true` when enough rows changed to justify an analyze.
    #[must_use]
    pub fn analyze_needed(&self, activity: &TableActivity) -> bool {
        activity.modifications_since_analyze as f64
            >= self.effective_analyze_threshold(activity.live_tuples)
    }

    /// Returns `true` when `relfrozenxid` is old enough to force freezing.
    #[must_use]
    pub fn freeze_needed(&self, activity: &TableActivity, now: TransactionId) -> bool {
        xid_age(activity.relfrozenxid, now) >= self.freeze_max_age
    }

    /// Lists the actions a relation needs, empty when it needs none.
    #[must_use]
    pub fn actions_for(
        &self,
        activity: &TableActivity,
        now: TransactionId,
    ) -> Vec<AutoVacuumAction> {
        let mut actions = Vec::new();
        if self.vacuum_needed(activity) || self.insert_vacuum_needed(activity) {
            actions.push(AutoVacuumAction::Vacuum);
        }
        if self.freeze_needed(activity, now) {
            actions.push(AutoVacuumAction::Freeze);
        }
        if self.analyze_needed(activity) {
            actions.push(AutoVacuumAction::Analyze);
        }
        actions
    }
}

/// A first-in, first-out list of autovacuum tasks.
#[derive(Debug, Default)]
pub struct AutoVacuumQueue {
    tasks: VecDeque<AutoVacuumTask>,
}

impl AutoVacuumQueue {
    /// Creates an empty queue.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a task.
    pub fn push(&mut self, task: AutoVacuumTask) {
        self.tasks.push_back(task);
    }

    /// Removes and returns the oldest task.
    pub fn pop(&mut self) -> Option<AutoVacuumTask> {
        self.tasks.pop_front()
    }

    /// Returns the number of queued tasks.
    #[must_use]
    pub fn len(&self) -> usize {
        self.tasks.len()
    }

    /// Returns `true` when the queue is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    /// Removes every queued task and returns them in order.
    pub fn drain(&mut self) -> Vec<AutoVacuumTask> {
        self.tasks.drain(..).collect()
    }
}

#[derive(Debug, Default)]
struct Shared {
    queue: Mutex<AutoVacuumQueue>,
    wakeup: Condvar,
    shutdown: AtomicBool,
}

/// The autovacuum launcher and its worker pool.
pub struct AutoVacuum {
    config: AutoVacuumConfig,
    shared: Arc<Shared>,
    completed: Arc<Mutex<Vec<AutoVacuumTask>>>,
    workers: Vec<JoinHandle<()>>,
}

impl AutoVacuum {
    /// Creates a launcher after validating `config`.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError::Config`] when the configuration is unusable.
    pub fn new(config: AutoVacuumConfig) -> Result<Self, VacuumError> {
        config.validate()?;
        Ok(Self {
            config,
            shared: Arc::new(Shared::default()),
            completed: Arc::new(Mutex::new(Vec::new())),
            workers: Vec::new(),
        })
    }

    /// Returns the configuration.
    #[must_use]
    pub fn config(&self) -> &AutoVacuumConfig {
        &self.config
    }

    /// Decides whether a relation needs work and, if so, queues a task.
    ///
    /// Returns the queued task, or `None` when the thresholds were not
    /// crossed.
    pub fn queue_table(
        &self,
        activity: &TableActivity,
        now: TransactionId,
    ) -> Option<AutoVacuumTask> {
        let actions = self.config.actions_for(activity, now);
        if actions.is_empty() {
            return None;
        }
        let task = AutoVacuumTask {
            table_id: activity.table_id,
            actions,
            activity: activity.clone(),
        };
        self.enqueue(task.clone());
        Some(task)
    }

    /// Appends a task and wakes one worker.
    pub fn enqueue(&self, task: AutoVacuumTask) {
        let mut queue = lock(&self.shared.queue);
        queue.push(task);
        drop(queue);
        self.shared.wakeup.notify_one();
    }

    /// Spawns [`AutoVacuumConfig::max_workers`] worker threads.
    ///
    /// Calling it again after workers have been started has no effect.
    pub fn start_workers(&mut self) {
        if !self.workers.is_empty() {
            return;
        }
        for _ in 0..self.config.max_workers {
            let shared = Arc::clone(&self.shared);
            let completed = Arc::clone(&self.completed);
            let naptime = self.config.naptime;
            self.workers.push(thread::spawn(move || {
                worker_loop(&shared, &completed, naptime)
            }));
        }
    }

    /// Number of running worker threads.
    #[must_use]
    pub fn worker_count(&self) -> usize {
        self.workers.len()
    }

    /// Number of tasks waiting in the queue.
    #[must_use]
    pub fn pending(&self) -> usize {
        lock(&self.shared.queue).len()
    }

    /// Tasks a worker has finished so far, in completion order.
    #[must_use]
    pub fn completed(&self) -> Vec<AutoVacuumTask> {
        lock(&self.completed).clone()
    }

    /// Returns `true` once shutdown was requested.
    #[must_use]
    pub fn is_shutdown(&self) -> bool {
        self.shared.shutdown.load(Ordering::Acquire)
    }

    /// Raises the shutdown flag, wakes every worker and joins them.
    pub fn shutdown(&mut self) {
        let guard = lock(&self.shared.queue);
        self.shared.shutdown.store(true, Ordering::Release);
        self.shared.wakeup.notify_all();
        drop(guard);
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

impl Drop for AutoVacuum {
    fn drop(&mut self) {
        if !self.workers.is_empty() {
            self.shutdown();
        }
    }
}

fn worker_loop(
    shared: &Arc<Shared>,
    completed: &Arc<Mutex<Vec<AutoVacuumTask>>>,
    naptime: Duration,
) {
    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            break;
        }
        let task = {
            let mut queue = lock(&shared.queue);
            if queue.is_empty() && !shared.shutdown.load(Ordering::Acquire) {
                let (next, _timeout) = shared
                    .wakeup
                    .wait_timeout(queue, naptime)
                    .unwrap_or_else(|err| err.into_inner());
                queue = next;
            }
            queue.pop()
        };
        match task {
            Some(task) => lock(completed).push(task),
            None if shared.shutdown.load(Ordering::Acquire) => break,
            None => {}
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}
