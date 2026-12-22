//! Group commit with completion tokens.
//!
//! One writer thread owns the WAL file.  Sessions enqueue a record and get a
//! [`Completion`] token back immediately; they then wait on a condition
//! variable until the published `durable_lsn` covers their record.  The writer
//! drains a bounded batch, appends it, performs one `fdatasync` barrier and
//! only then publishes `durable_lsn` and wakes the waiters.  A token can never
//! be acknowledged before the sync that covers it.
//!
//! The queue is bounded by entry count and byte count so a slow disk applies
//! backpressure to producers instead of growing memory without limit.

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use crate::error::WalError;
use crate::lsn::Lsn;
use crate::record::WalRecord;
use crate::writer::{WalConfig, WalWriter};

/// Limits for the group-commit pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GroupCommitConfig {
    /// Maximum records written before one barrier.
    pub max_batch_entries: usize,
    /// Maximum bytes written before one barrier.
    pub max_batch_bytes: usize,
    /// Maximum records waiting in the queue.
    pub max_queue_entries: usize,
    /// Maximum bytes waiting in the queue.
    pub max_queue_bytes: usize,
}

impl Default for GroupCommitConfig {
    fn default() -> Self {
        Self {
            max_batch_entries: 64,
            max_batch_bytes: 1024 * 1024,
            max_queue_entries: 1024,
            max_queue_bytes: 8 * 1024 * 1024,
        }
    }
}

impl GroupCommitConfig {
    fn validate(self) -> Result<Self, WalError> {
        if self.max_batch_entries == 0
            || self.max_batch_bytes == 0
            || self.max_queue_entries == 0
            || self.max_queue_bytes == 0
        {
            return Err(WalError::InvalidConfig(
                "group commit limits must be non-zero".to_string(),
            ));
        }
        Ok(self)
    }
}

/// A snapshot of group-commit activity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupCommitStats {
    /// Highest LSN known durable.
    pub durable_lsn: Lsn,
    /// Highest LSN reserved for a queued or written record.
    pub reserved_lsn: Lsn,
    /// Number of sync barriers completed.
    pub barriers: u64,
    /// Total records committed.
    pub entries: u64,
    /// Records covered by each barrier, in completion order.
    pub entries_per_barrier: Vec<u64>,
}

struct Pending {
    record: WalRecord,
    end_lsn: Lsn,
    bytes: usize,
}

struct SharedState {
    queue: VecDeque<Pending>,
    queued_bytes: usize,
    reserved_lsn: Lsn,
    durable_lsn: Lsn,
    error: Option<String>,
    closed: bool,
    barriers: u64,
    entries: u64,
    entries_per_barrier: Vec<u64>,
    config: GroupCommitConfig,
}

struct Shared {
    state: Mutex<SharedState>,
    condvar: Condvar,
}

/// A one-shot completion token for a queued record.
pub struct Completion {
    lsn: Lsn,
    shared: Arc<Shared>,
}

impl Completion {
    /// The end LSN of the record this token covers.
    pub fn lsn(&self) -> Lsn {
        self.lsn
    }

    /// Waits until the record is durable and returns the published durable
    /// LSN, which is at least [`Completion::lsn`].
    pub fn wait(self) -> Result<Lsn, WalError> {
        let mut guard = lock_shared(&self.shared);
        loop {
            if guard.durable_lsn >= self.lsn {
                return Ok(guard.durable_lsn);
            }
            if let Some(error) = &guard.error {
                return Err(WalError::Io(io::Error::other(error.clone())));
            }
            guard = wait_shared(&self.shared, guard);
        }
    }
}

impl std::fmt::Debug for Completion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Completion")
            .field("lsn", &self.lsn)
            .finish()
    }
}

/// Owns the writer thread and hands out completion tokens.
pub struct GroupCommitWriter {
    shared: Arc<Shared>,
    handle: Option<JoinHandle<()>>,
}

impl GroupCommitWriter {
    /// Starts a writer thread on a fresh WAL in `dir`.
    ///
    /// Segments are sealed so each barrier only has to sync the current
    /// segment.
    pub fn start(
        dir: impl AsRef<std::path::Path>,
        wal_config: WalConfig,
        group_config: GroupCommitConfig,
    ) -> Result<Self, WalError> {
        let wal = WalWriter::create(dir, wal_config.with_sealing(true))?;
        Self::with_writer(wal, group_config)
    }

    /// Starts a writer thread that owns an already opened [`WalWriter`].
    pub fn with_writer(wal: WalWriter, group_config: GroupCommitConfig) -> Result<Self, WalError> {
        let config = group_config.validate()?;
        let shared = Arc::new(Shared {
            state: Mutex::new(SharedState {
                queue: VecDeque::new(),
                queued_bytes: 0,
                reserved_lsn: wal.write_lsn(),
                durable_lsn: wal.flushed_lsn(),
                error: None,
                closed: false,
                barriers: 0,
                entries: 0,
                entries_per_barrier: Vec::new(),
                config,
            }),
            condvar: Condvar::new(),
        });
        let thread_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("rusty-wal-writer".to_string())
            .spawn(move || writer_loop(wal, thread_shared))?;
        Ok(Self {
            shared,
            handle: Some(handle),
        })
    }

    /// Queues a record and returns its completion token.
    ///
    /// Blocks while the queue is at its entry or byte limit.
    pub fn append(&self, record: WalRecord) -> Result<Completion, WalError> {
        let bytes = record.total_len();
        let mut guard = lock_shared(&self.shared);
        loop {
            if let Some(error) = &guard.error {
                return Err(WalError::Io(io::Error::other(error.clone())));
            }
            if guard.closed {
                return Err(WalError::Io(io::Error::other(
                    "group commit writer is shut down",
                )));
            }
            let config = guard.config;
            if guard.queue.len() < config.max_queue_entries
                && guard.queued_bytes + bytes <= config.max_queue_bytes
            {
                break;
            }
            guard = wait_shared(&self.shared, guard);
        }
        let start = guard.reserved_lsn;
        let end_lsn = start + bytes as u64;
        guard.reserved_lsn = end_lsn;
        guard.queued_bytes += bytes;
        guard.queue.push_back(Pending {
            record,
            end_lsn,
            bytes,
        });
        self.shared.condvar.notify_all();
        Ok(Completion {
            lsn: end_lsn,
            shared: Arc::clone(&self.shared),
        })
    }

    /// Queues a record and waits for it to become durable.
    pub fn append_and_wait(&self, record: WalRecord) -> Result<Lsn, WalError> {
        self.append(record)?.wait()
    }

    /// Highest LSN known durable.
    pub fn durable_lsn(&self) -> Lsn {
        lock_shared(&self.shared).durable_lsn
    }

    /// Highest LSN reserved for a queued record.
    pub fn reserved_lsn(&self) -> Lsn {
        lock_shared(&self.shared).reserved_lsn
    }

    /// Number of completed sync barriers.
    pub fn barriers(&self) -> u64 {
        lock_shared(&self.shared).barriers
    }

    /// Records covered by each barrier.
    pub fn entries_per_barrier(&self) -> Vec<u64> {
        lock_shared(&self.shared).entries_per_barrier.clone()
    }

    /// A snapshot of the group-commit counters.
    pub fn stats(&self) -> GroupCommitStats {
        let guard = lock_shared(&self.shared);
        GroupCommitStats {
            durable_lsn: guard.durable_lsn,
            reserved_lsn: guard.reserved_lsn,
            barriers: guard.barriers,
            entries: guard.entries,
            entries_per_barrier: guard.entries_per_barrier.clone(),
        }
    }

    /// Stops the writer after draining the queue.
    pub fn shutdown(mut self) -> Result<(), WalError> {
        self.stop();
        let guard = lock_shared(&self.shared);
        if let Some(error) = &guard.error {
            return Err(WalError::Io(io::Error::other(error.clone())));
        }
        Ok(())
    }

    fn stop(&mut self) {
        {
            let mut guard = lock_shared(&self.shared);
            guard.closed = true;
            self.shared.condvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for GroupCommitWriter {
    fn drop(&mut self) {
        self.stop();
    }
}

fn writer_loop(mut wal: WalWriter, shared: Arc<Shared>) {
    loop {
        let batch = {
            let mut guard = lock_shared(&shared);
            loop {
                if guard.error.is_some() {
                    return;
                }
                if !guard.queue.is_empty() {
                    break;
                }
                if guard.closed {
                    return;
                }
                guard = wait_shared(&shared, guard);
            }
            let config = guard.config;
            let mut batch = Vec::new();
            let mut bytes = 0usize;
            while let Some(front) = guard.queue.front() {
                if !batch.is_empty()
                    && (batch.len() >= config.max_batch_entries
                        || bytes + front.bytes > config.max_batch_bytes)
                {
                    break;
                }
                let pending = guard.queue.pop_front().expect("front exists");
                bytes += pending.bytes;
                batch.push(pending);
            }
            guard.queued_bytes -= bytes;
            shared.condvar.notify_all();
            batch
        };

        let last_lsn = batch.last().expect("batch is non-empty").end_lsn;
        let mut result = Ok(());
        for pending in &batch {
            if let Err(err) = wal.append_record(&pending.record) {
                result = Err(err);
                break;
            }
        }
        if result.is_ok() {
            result = wal.flush_upto(last_lsn).map(|_| ());
        }

        let mut guard = lock_shared(&shared);
        match result {
            Ok(()) => {
                guard.durable_lsn = wal.write_lsn();
                guard.barriers += 1;
                guard.entries += batch.len() as u64;
                guard.entries_per_barrier.push(batch.len() as u64);
            }
            Err(err) => guard.error = Some(err.to_string()),
        }
        shared.condvar.notify_all();
        if guard.error.is_some() {
            return;
        }
    }
}

fn lock_shared(shared: &Shared) -> MutexGuard<'_, SharedState> {
    shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn wait_shared<'a>(
    shared: &'a Shared,
    guard: MutexGuard<'a, SharedState>,
) -> MutexGuard<'a, SharedState> {
    shared
        .condvar
        .wait(guard)
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::{GroupCommitConfig, GroupCommitWriter};
    use crate::error::WalError;
    use crate::lsn::Lsn;
    use crate::reader::WalReader;
    use crate::record::WalRecord;
    use crate::test_support::TempDir;
    use crate::timeline::TimelineId;
    use crate::writer::WalConfig;

    fn record(xid: u32, byte: u8) -> WalRecord {
        WalRecord::new(Lsn::ZERO, xid, 1, 0, vec![byte; 16])
    }

    fn payloads(dir: &TempDir) -> Vec<Vec<u8>> {
        let mut reader = WalReader::open(dir.path(), TimelineId::FIRST, 1024, Lsn::ZERO).unwrap();
        reader
            .records()
            .map(|record| record.unwrap().payload)
            .collect()
    }

    #[test]
    fn group_commit_writes_records_and_completions_observe_durable_lsn() {
        let dir = TempDir::new("group_basic");
        let writer = GroupCommitWriter::start(
            dir.path(),
            WalConfig::new(1024),
            GroupCommitConfig::default(),
        )
        .unwrap();
        let mut tokens = Vec::new();
        for i in 0..5u32 {
            tokens.push(writer.append(record(i, i as u8)).unwrap());
        }
        let mut token_lsns = Vec::new();
        for token in tokens {
            let lsn = token.lsn();
            let durable = token.wait().unwrap();
            assert!(durable >= lsn);
            token_lsns.push(lsn);
        }
        assert!(token_lsns.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(writer.durable_lsn() >= *token_lsns.last().unwrap());
        writer.shutdown().unwrap();
        assert_eq!(payloads(&dir).len(), 5);
    }

    #[test]
    fn concurrent_waiters_complete_and_are_counted() {
        let dir = TempDir::new("group_concurrent");
        let writer = GroupCommitWriter::start(
            dir.path(),
            WalConfig::new(1024),
            GroupCommitConfig::default(),
        )
        .unwrap();
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..16u32)
                .map(|i| {
                    let writer = &writer;
                    scope.spawn(move || {
                        let token = writer.append(record(i, i as u8)).unwrap();
                        let lsn = token.lsn();
                        let durable = token.wait().unwrap();
                        assert!(durable >= lsn);
                        lsn
                    })
                })
                .collect();
            let mut lsns: Vec<_> = handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect();
            lsns.sort();
            assert!(lsns.windows(2).all(|pair| pair[0] < pair[1]));
        });
        let stats = writer.stats();
        assert_eq!(stats.entries, 16);
        assert_eq!(stats.entries_per_barrier.iter().sum::<u64>(), 16);
        assert_eq!(stats.entries_per_barrier.len() as u64, stats.barriers);
        assert!(stats.barriers >= 1 && stats.barriers <= 16);
        writer.shutdown().unwrap();
        assert_eq!(payloads(&dir).len(), 16);
    }

    #[test]
    fn queue_bounds_apply_backpressure_without_losing_entries() {
        let dir = TempDir::new("group_bounds");
        let config = GroupCommitConfig {
            max_queue_entries: 2,
            max_queue_bytes: 96,
            max_batch_entries: 1,
            ..GroupCommitConfig::default()
        };
        let writer = GroupCommitWriter::start(dir.path(), WalConfig::new(1024), config).unwrap();
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..10u32)
                .map(|i| {
                    let writer = &writer;
                    scope.spawn(move || writer.append_and_wait(record(i, i as u8)).unwrap())
                })
                .collect();
            for handle in handles {
                handle.join().unwrap();
            }
        });
        let stats = writer.stats();
        assert_eq!(stats.entries, 10);
        assert_eq!(stats.entries_per_barrier, vec![1; 10]);
        writer.shutdown().unwrap();
    }

    #[test]
    fn shutdown_drains_pending_records() {
        let dir = TempDir::new("group_shutdown");
        let writer = GroupCommitWriter::start(
            dir.path(),
            WalConfig::new(1024),
            GroupCommitConfig::default(),
        )
        .unwrap();
        for i in 0..3u32 {
            writer.append(record(i, i as u8)).unwrap();
        }
        writer.shutdown().unwrap();
        assert_eq!(payloads(&dir).len(), 3);
    }

    #[test]
    fn completion_wait_after_shutdown_sees_durable_record() {
        let dir = TempDir::new("group_after_shutdown");
        let writer = GroupCommitWriter::start(
            dir.path(),
            WalConfig::new(1024),
            GroupCommitConfig::default(),
        )
        .unwrap();
        let token = writer.append(record(1, 0xAA)).unwrap();
        let lsn = token.lsn();
        writer.shutdown().unwrap();
        assert!(token.wait().unwrap() >= lsn);
    }

    #[test]
    fn invalid_group_commit_limits_are_rejected() {
        let dir = TempDir::new("group_invalid");
        let config = GroupCommitConfig {
            max_batch_entries: 0,
            ..GroupCommitConfig::default()
        };
        let err = match GroupCommitWriter::start(dir.path(), WalConfig::new(1024), config) {
            Ok(_) => panic!("invalid limits must be rejected"),
            Err(err) => err,
        };
        assert!(matches!(err, WalError::InvalidConfig(_)), "{err}");
    }
}
