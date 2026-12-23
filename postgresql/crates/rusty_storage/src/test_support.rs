//! Test-only helpers shared by the storage test modules.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::StorageError;
use crate::wal::{WalSink, WalWriterHandle};

/// A uniquely named temporary directory removed on drop.
pub(crate) struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// Creates a fresh directory named after `prefix`, the process and a
    /// monotonic counter.
    pub(crate) fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "rusty_storage_{prefix}_{}_{sequence}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temporary directory");
        Self { path }
    }

    /// Joins `name` onto the directory.
    pub(crate) fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    /// Returns the directory path.
    pub(crate) fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// One record appended to a [`RecordingWal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WalEntry {
    /// First LSN of the record.
    pub(crate) start: u64,
    /// LSN that makes the record durable.
    pub(crate) end: u64,
    /// Raw record payload.
    pub(crate) payload: Vec<u8>,
}

#[derive(Debug, Default)]
struct RecordingWalState {
    entries: Vec<WalEntry>,
    write_lsn: u64,
    durable_lsn: u64,
    flushes: Vec<u64>,
}

/// An in-memory [`WalSink`] that records every append and flush.
#[derive(Debug)]
pub(crate) struct RecordingWal {
    state: Mutex<RecordingWalState>,
}

impl RecordingWal {
    /// Creates an empty log.
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(RecordingWalState::default()),
        }
    }

    /// Returns a handle sharing this log.
    pub(crate) fn handle(self: &Arc<Self>) -> WalWriterHandle {
        WalWriterHandle::new(self.clone())
    }

    /// Returns the appended records in order.
    pub(crate) fn entries(&self) -> Vec<WalEntry> {
        self.state.lock().expect("wal state").entries.clone()
    }

    /// Returns the LSNs requested by flush calls.
    pub(crate) fn flushes(&self) -> Vec<u64> {
        self.state.lock().expect("wal state").flushes.clone()
    }

    /// Returns the durable LSN.
    pub(crate) fn durable(&self) -> u64 {
        self.state.lock().expect("wal state").durable_lsn
    }
}

impl Default for RecordingWal {
    fn default() -> Self {
        Self::new()
    }
}

impl WalSink for RecordingWal {
    fn append(&self, payload: &[u8]) -> Result<u64, StorageError> {
        let mut state = self.state.lock().expect("wal state");
        let start = state.write_lsn;
        let end = start
            .checked_add(payload.len() as u64)
            .ok_or_else(|| StorageError::Wal("WAL offset overflow".into()))?;
        state.write_lsn = end;
        state.entries.push(WalEntry {
            start,
            end,
            payload: payload.to_vec(),
        });
        Ok(end)
    }

    fn flush_upto(&self, lsn: u64) -> Result<u64, StorageError> {
        let mut state = self.state.lock().expect("wal state");
        if lsn > state.write_lsn {
            return Err(StorageError::Wal(format!(
                "cannot flush to {lsn}, WAL ends at {}",
                state.write_lsn
            )));
        }
        state.durable_lsn = state.durable_lsn.max(lsn);
        state.flushes.push(lsn);
        Ok(state.durable_lsn)
    }

    fn durable_lsn(&self) -> u64 {
        self.state.lock().expect("wal state").durable_lsn
    }

    fn write_lsn(&self) -> u64 {
        self.state.lock().expect("wal state").write_lsn
    }
}
