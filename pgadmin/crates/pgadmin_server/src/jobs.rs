//! Background backup and restore jobs.
//!
//! Jobs are per-user, bounded, and expose status, progress, errors and a
//! cancellation flag. JSON views never contain connection details or archive
//! contents.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::cancel::CancelFlag;
use crate::error::{Error, Result};
use crate::json::Value;

/// What a job does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    /// Create a database dump.
    Backup,
    /// Apply an uploaded archive.
    Restore,
}

impl JobKind {
    /// JSON representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Backup => "backup",
            Self::Restore => "restore",
        }
    }
}

/// Job lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    /// Accepted but not started.
    Queued,
    /// Work in progress.
    Running,
    /// Completed successfully.
    Done,
    /// Stopped with an error.
    Failed,
    /// Cancellation requested and acknowledged.
    Cancelled,
}

impl JobStatus {
    /// JSON representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Whether no further work will happen.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug)]
struct JobState {
    status: JobStatus,
    bytes: u64,
    total: Option<u64>,
    error: Option<String>,
    sqlstate: Option<String>,
    updated_at: u64,
}

/// One backup or restore job.
pub struct Job {
    id: String,
    kind: JobKind,
    user_id: u64,
    profile_id: u64,
    created_at: u64,
    cancel: CancelFlag,
    state: Mutex<JobState>,
}

impl Job {
    fn new(id: String, kind: JobKind, user_id: u64, profile_id: u64) -> Self {
        let now = unix_now();
        Self {
            id,
            kind,
            user_id,
            profile_id,
            created_at: now,
            cancel: CancelFlag::new(),
            state: Mutex::new(JobState {
                status: JobStatus::Queued,
                bytes: 0,
                total: None,
                error: None,
                sqlstate: None,
                updated_at: now,
            }),
        }
    }

    /// Job id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Job kind.
    pub fn kind(&self) -> JobKind {
        self.kind
    }

    /// Owning user id.
    pub fn user_id(&self) -> u64 {
        self.user_id
    }

    /// Profile the job targets.
    pub fn profile_id(&self) -> u64 {
        self.profile_id
    }

    /// Creation timestamp (Unix seconds).
    pub fn created_at(&self) -> u64 {
        self.created_at
    }

    /// Current status.
    pub fn status(&self) -> JobStatus {
        self.lock().status
    }

    /// Whether this job has finished.
    pub fn is_terminal(&self) -> bool {
        self.status().is_terminal()
    }

    /// The cancellation flag shared with the worker.
    pub fn cancel_flag(&self) -> &CancelFlag {
        &self.cancel
    }

    /// Whether cancellation was requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Moves a queued job to running.
    pub fn start(&self) {
        let mut state = self.lock();
        if state.status == JobStatus::Queued {
            state.status = JobStatus::Running;
            state.updated_at = unix_now();
        }
    }

    /// Updates progress while running.
    pub fn set_progress(&self, bytes: u64, total: Option<u64>) {
        let mut state = self.lock();
        if state.status == JobStatus::Running {
            state.bytes = bytes;
            if total.is_some() {
                state.total = total;
            }
            state.updated_at = unix_now();
        }
    }

    /// Marks a running job as done.
    pub fn succeed(&self) {
        let mut state = self.lock();
        if state.status == JobStatus::Running {
            state.status = JobStatus::Done;
            state.total = Some(state.bytes);
            state.updated_at = unix_now();
        }
    }

    /// Marks a running job as failed.
    pub fn fail(&self, message: &str, sqlstate: Option<&str>) {
        let mut state = self.lock();
        if state.status == JobStatus::Running {
            state.status = JobStatus::Failed;
            state.error = Some(message.to_owned());
            state.sqlstate = sqlstate.map(str::to_owned);
            state.updated_at = unix_now();
        }
    }

    /// Requests cancellation and marks the job cancelled.
    pub fn cancel(&self) {
        self.cancel.cancel();
        let mut state = self.lock();
        if matches!(state.status, JobStatus::Queued | JobStatus::Running) {
            state.status = JobStatus::Cancelled;
            state.updated_at = unix_now();
        }
    }

    /// Marks the job cancelled after the worker observed the flag.
    pub fn finish_cancelled(&self) {
        let mut state = self.lock();
        if !state.status.is_terminal() {
            state.status = JobStatus::Cancelled;
            state.updated_at = unix_now();
        }
    }

    /// JSON view for the API.
    pub fn to_json(&self) -> Value {
        let state = self.lock();
        let percent = match (state.bytes, state.total) {
            (bytes, Some(total)) if total > 0 => Some((bytes.saturating_mul(100) / total).min(100)),
            _ if state.status == JobStatus::Done => Some(100),
            _ => None,
        };
        Value::object([
            ("id", Value::from(self.id.as_str())),
            ("kind", Value::from(self.kind.as_str())),
            ("user_id", Value::from(self.user_id)),
            ("profile_id", Value::from(self.profile_id)),
            ("status", Value::from(state.status.as_str())),
            ("bytes", Value::from(state.bytes)),
            (
                "total_bytes",
                match state.total {
                    Some(total) => Value::from(total),
                    None => Value::Null,
                },
            ),
            (
                "percent",
                match percent {
                    Some(percent) => Value::from(percent),
                    None => Value::Null,
                },
            ),
            (
                "error",
                match &state.error {
                    Some(error) => Value::from(error.as_str()),
                    None => Value::Null,
                },
            ),
            (
                "sqlstate",
                match &state.sqlstate {
                    Some(code) => Value::from(code.as_str()),
                    None => Value::Null,
                },
            ),
            ("created_at", Value::from(self.created_at)),
            ("updated_at", Value::from(state.updated_at)),
        ])
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, JobState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl std::fmt::Debug for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Job")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("user_id", &self.user_id)
            .field("status", &self.status())
            .finish()
    }
}

/// Bounded registry of jobs.
#[derive(Debug)]
pub struct JobManager {
    jobs: Mutex<Vec<Arc<Job>>>,
    max_per_user: usize,
    counter: AtomicU64,
}

impl JobManager {
    /// Creates a manager retaining at most `max_per_user` jobs per user.
    pub fn new(max_per_user: usize) -> Self {
        Self {
            jobs: Mutex::new(Vec::new()),
            max_per_user: max_per_user.max(1),
            counter: AtomicU64::new(1),
        }
    }

    /// Registers a new job, pruning old finished jobs for that user.
    pub fn create(&self, kind: JobKind, user_id: u64, profile_id: u64) -> Result<Arc<Job>> {
        let mut guard = self.lock();
        loop {
            let count = guard.iter().filter(|job| job.user_id == user_id).count();
            if count < self.max_per_user {
                break;
            }
            let oldest_finished = guard
                .iter()
                .enumerate()
                .filter(|(_, job)| job.user_id == user_id && job.is_terminal())
                .min_by_key(|(_, job)| job.created_at())
                .map(|(index, _)| index);
            match oldest_finished {
                Some(index) => {
                    guard.remove(index);
                }
                None => {
                    return Err(Error::new(
                        429,
                        "too many active jobs; wait for one to finish or cancel it",
                    ));
                }
            }
        }
        let sequence = self.counter.fetch_add(1, Ordering::Relaxed);
        let job = Arc::new(Job::new(
            format!("job-{sequence}-{}", crate::random::token(4)),
            kind,
            user_id,
            profile_id,
        ));
        guard.push(Arc::clone(&job));
        Ok(job)
    }

    /// Lists jobs newest-first, restricted to `user_id` unless `admin`.
    pub fn list(&self, user_id: u64, admin: bool) -> Vec<Arc<Job>> {
        let guard = self.lock();
        let mut jobs: Vec<Arc<Job>> = guard
            .iter()
            .filter(|job| admin || job.user_id == user_id)
            .cloned()
            .collect();
        jobs.reverse();
        jobs
    }

    /// Looks up one job with ownership enforcement.
    pub fn get(&self, id: &str, user_id: u64, admin: bool) -> Option<Arc<Job>> {
        self.lock()
            .iter()
            .find(|job| job.id == id && (admin || job.user_id == user_id))
            .cloned()
    }

    /// Cancels a job with ownership enforcement.
    pub fn cancel(&self, id: &str, user_id: u64, admin: bool) -> Option<Arc<Job>> {
        let job = self.get(id, user_id, admin)?;
        job.cancel();
        Some(job)
    }

    /// Total number of retained jobs.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether no jobs are retained.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Arc<Job>>> {
        self.jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_are_per_user_and_bounded() {
        let manager = JobManager::new(2);
        let first = manager.create(JobKind::Backup, 1, 10).expect("job");
        first.start();
        first.succeed();
        let second = manager.create(JobKind::Backup, 1, 10).expect("job");
        second.start();
        let third = manager.create(JobKind::Restore, 1, 10).expect("job");
        assert_eq!(manager.list(1, false).len(), 2);
        assert!(manager.get(first.id(), 1, false).is_none(), "oldest pruned");
        assert!(manager.get(third.id(), 1, false).is_some());
        assert!(manager.get(third.id(), 2, false).is_none());
        assert!(manager.get(third.id(), 2, true).is_some());

        second.start();
        assert_eq!(
            manager
                .create(JobKind::Backup, 1, 10)
                .expect_err("full")
                .status(),
            429
        );
    }

    #[test]
    fn cancel_updates_status_and_flag() {
        let manager = JobManager::new(4);
        let job = manager.create(JobKind::Backup, 1, 10).expect("job");
        job.start();
        let cancelled = manager.cancel(job.id(), 1, false).expect("cancel");
        assert!(cancelled.is_cancelled());
        assert_eq!(cancelled.status(), JobStatus::Cancelled);
        assert!(manager.cancel(job.id(), 2, false).is_none());
    }
}
