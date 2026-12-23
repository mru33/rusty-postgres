//! Background compaction worker.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use rusty_mvcc::TransactionId;

use crate::error::TableError;
use crate::table::{ClogSnapshot, ColumnarTable, CompactionOptions, CompactionStats};

/// Counters kept by the compaction worker.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkerStats {
    /// Successful compaction runs.
    pub runs: u64,
    /// Failed compaction runs.
    pub failures: u64,
    /// Result of the last successful run.
    pub last: CompactionStats,
}

enum Command {
    Run {
        table: Arc<Mutex<ColumnarTable>>,
        horizon: TransactionId,
        statuses: ClogSnapshot,
        reply: Sender<Result<CompactionStats, String>>,
    },
    Stop,
}

/// A worker thread that compacts tables on request.
///
/// The table is shared through an `Arc<Mutex<..>>` so the worker can run while
/// the caller keeps other handles. `trigger` returns a receiver that yields the
/// result of that run, which makes tests deterministic without polling.
pub struct CompactionWorker {
    sender: Sender<Command>,
    handle: Option<JoinHandle<()>>,
    stats: Arc<Mutex<WorkerStats>>,
}

impl CompactionWorker {
    /// Starts a worker with default compaction options.
    pub fn start() -> Result<Self, TableError> {
        Self::start_with(CompactionOptions::default())
    }

    /// Starts a worker with explicit options.
    pub fn start_with(options: CompactionOptions) -> Result<Self, TableError> {
        let (sender, receiver) = mpsc::channel();
        let stats = Arc::new(Mutex::new(WorkerStats::default()));
        let thread_stats = Arc::clone(&stats);
        let handle = thread::Builder::new()
            .name("columnar-compaction".to_owned())
            .spawn(move || {
                while let Ok(command) = receiver.recv() {
                    match command {
                        Command::Stop => break,
                        Command::Run {
                            table,
                            horizon,
                            statuses,
                            reply,
                        } => {
                            let result = match table.lock() {
                                Ok(mut table) => table
                                    .compact_background(horizon, &statuses, &options)
                                    .map_err(|err| err.to_string()),
                                Err(_) => Err("table lock poisoned".to_owned()),
                            };
                            {
                                let mut stats = thread_stats
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                match &result {
                                    Ok(result) => {
                                        stats.runs += 1;
                                        stats.last = result.clone();
                                    }
                                    Err(_) => stats.failures += 1,
                                }
                            }
                            let _ = reply.send(result);
                        }
                    }
                }
            })?;
        Ok(Self {
            sender,
            handle: Some(handle),
            stats,
        })
    }

    /// Requests a compaction that folds the row store and merges parts.
    ///
    /// Without transaction statuses the worker uses a conservative horizon:
    /// only legacy deletes and aborted inserts are reclaimed.
    pub fn trigger(
        &self,
        table: Arc<Mutex<ColumnarTable>>,
    ) -> Result<Receiver<Result<CompactionStats, String>>, TableError> {
        self.trigger_with_status(table, TransactionId::FIRST_NORMAL, ClogSnapshot::new())
    }

    /// Requests a compaction with an explicit horizon and status snapshot.
    pub fn trigger_with_status(
        &self,
        table: Arc<Mutex<ColumnarTable>>,
        horizon: TransactionId,
        statuses: ClogSnapshot,
    ) -> Result<Receiver<Result<CompactionStats, String>>, TableError> {
        let (reply, receiver) = mpsc::channel();
        self.sender
            .send(Command::Run {
                table,
                horizon,
                statuses,
                reply,
            })
            .map_err(|_| TableError::corrupt("compaction worker is not running"))?;
        Ok(receiver)
    }

    /// Returns a copy of the worker counters.
    pub fn stats(&self) -> WorkerStats {
        self.stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Stops the worker and joins its thread.
    pub fn stop(&mut self) -> Result<(), TableError> {
        if let Some(handle) = self.handle.take() {
            let _ = self.sender.send(Command::Stop);
            handle
                .join()
                .map_err(|_| TableError::corrupt("compaction worker panicked"))?;
        }
        Ok(())
    }
}

impl Drop for CompactionWorker {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::{TableAm, TableOptions};
    use rusty_types::Datum;
    use std::time::Duration;

    #[test]
    fn worker_runs_a_trigger_and_stops() {
        let dir = std::env::temp_dir().join(format!(
            "rusty_columnar_worker_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        let mut table = ColumnarTable::create(&dir, 1, TableOptions::default()).expect("table");
        table
            .insert(&[vec![Datum::Int8(1)], vec![Datum::Int8(2)]])
            .expect("insert");
        let table = Arc::new(Mutex::new(table));
        let mut worker = CompactionWorker::start().expect("worker");
        let reply = worker.trigger(Arc::clone(&table)).expect("trigger");
        let result = reply
            .recv_timeout(Duration::from_secs(10))
            .expect("worker reply");
        assert!(result.is_ok());
        assert_eq!(worker.stats().runs, 1);
        worker.stop().expect("stop");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
