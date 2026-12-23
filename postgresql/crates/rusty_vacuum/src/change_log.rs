//! Bounded change log for online table rewrites.
//!
//! While a shadow copy of a relation is being built, concurrent DML is captured
//! as [`Change`] values. A [`ChangeSource`] (implemented by the server or heap
//! trigger layer) hands them to [`ChangeLog`], which keeps a bounded in-memory
//! buffer and spills older entries to a file when the buffer budget is
//! exceeded.
//!
//! Entries keep their arrival order: spilled entries are older than the
//! in-memory ones, so [`ChangeLog::drain_all`] replays the log in capture
//! order. A zero budget means "unlimited" and never spills.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};

use rusty_heap::tuple::{decode_tuple, encode_tuple};
use rusty_mvcc::HeapTupleHeader;
use rusty_types::Datum;

use crate::error::VacuumError;
use crate::index_vacuum::IndexTid;

/// Suffix of the change-log file beside a relation.
pub const CHANGE_LOG_SUFFIX: &str = ".changelog";
/// Default budget of the in-memory change buffer.
pub const DEFAULT_CHANGE_LOG_BUDGET: usize = 64 * 1024;

const INSERT_TAG: u8 = 0;
const UPDATE_TAG: u8 = 1;
const DELETE_TAG: u8 = 2;
const CHANGE_BASE_SIZE: usize = 48;

/// One captured row change.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// A row was inserted at `tid`.
    Insert {
        /// Tuple identifier of the new row.
        tid: IndexTid,
        /// Header of the new row.
        header: HeapTupleHeader,
        /// Attribute values of the new row.
        values: Vec<Datum>,
    },
    /// A row at `old_tid` was replaced by a row at `new_tid`.
    ///
    /// A changed primary key is represented the same way: the old row
    /// disappears and the new row appears.
    Update {
        /// Tuple identifier of the replaced row.
        old_tid: IndexTid,
        /// Tuple identifier of the replacement row.
        new_tid: IndexTid,
        /// Header of the replacement row.
        header: HeapTupleHeader,
        /// Attribute values of the replacement row.
        values: Vec<Datum>,
    },
    /// A row at `tid` was deleted.
    Delete {
        /// Tuple identifier of the deleted row.
        tid: IndexTid,
    },
}

impl Change {
    /// Returns the tuple identifier the change creates or removes last.
    #[must_use]
    pub fn tid(&self) -> IndexTid {
        match self {
            Self::Insert { tid, .. } | Self::Delete { tid } => *tid,
            Self::Update { new_tid, .. } => *new_tid,
        }
    }

    fn estimated_size(&self) -> usize {
        let values = match self {
            Self::Insert { values, .. } | Self::Update { values, .. } => values
                .iter()
                .map(|datum| match datum {
                    Datum::Text(text) => text.len(),
                    Datum::Bytea(bytes) => bytes.len(),
                    _ => 16,
                })
                .sum(),
            Self::Delete { .. } => 0,
        };
        CHANGE_BASE_SIZE + values
    }
}

/// Where captured changes come from.
///
/// The server or heap trigger layer implements this by draining its own
/// per-relation capture buffer.
pub trait ChangeSource {
    /// Removes and returns every change captured since the last call, in
    /// commit order.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError`] when the capture buffer cannot be read.
    fn drain_changes(&mut self) -> Result<Vec<Change>, VacuumError>;
}

/// An in-memory [`ChangeSource`] for tests and standalone callers.
#[derive(Debug, Default)]
pub struct MemoryChangeSource {
    changes: VecDeque<Change>,
}

impl MemoryChangeSource {
    /// Creates an empty source.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends one captured change.
    pub fn push(&mut self, change: Change) {
        self.changes.push_back(change);
    }

    /// Number of pending changes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.changes.len()
    }

    /// Returns `true` when no change is pending.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }
}

impl ChangeSource for MemoryChangeSource {
    fn drain_changes(&mut self) -> Result<Vec<Change>, VacuumError> {
        Ok(self.changes.drain(..).collect())
    }
}

/// Counters describing how a [`ChangeLog`] held its entries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChangeLogStats {
    /// Entries currently held in memory.
    pub memory_entries: u64,
    /// Entries written to the spill file.
    pub spilled_entries: u64,
    /// Number of spill batches written.
    pub spill_batches: u64,
    /// Bytes written to the spill file.
    pub spill_bytes: u64,
    /// Memory budget in bytes (zero means unlimited).
    pub budget_bytes: usize,
}

/// An ordered change buffer that spills to disk past its memory budget.
#[derive(Debug)]
pub struct ChangeLog {
    path: PathBuf,
    budget_bytes: usize,
    memory: VecDeque<Change>,
    memory_bytes: usize,
    spilled: u64,
    spill_batches: u64,
    spill_bytes: u64,
}

impl ChangeLog {
    /// Creates an empty log backed by `path` with `budget_bytes` of memory
    /// budget.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>, budget_bytes: usize) -> Self {
        Self {
            path: path.into(),
            budget_bytes,
            memory: VecDeque::new(),
            memory_bytes: 0,
            spilled: 0,
            spill_batches: 0,
            spill_bytes: 0,
        }
    }

    /// Appends one change, spilling the in-memory batch first when the budget
    /// would be exceeded.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError`] when the change cannot be encoded or the spill
    /// file cannot be written.
    pub fn append(&mut self, change: Change) -> Result<(), VacuumError> {
        let size = change.estimated_size();
        if self.budget_bytes > 0
            && !self.memory.is_empty()
            && self.memory_bytes.saturating_add(size) > self.budget_bytes
        {
            self.spill_memory()?;
        }
        self.memory_bytes = self.memory_bytes.saturating_add(size);
        self.memory.push_back(change);
        Ok(())
    }

    /// Total number of entries, in memory or spilled.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.spilled
            .saturating_add(u64::try_from(self.memory.len()).unwrap_or(u64::MAX))
    }

    /// Returns `true` when the log holds no entry.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns `true` once at least one batch was spilled.
    #[must_use]
    pub fn is_spilled(&self) -> bool {
        self.spill_batches > 0
    }

    /// Returns the spill file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the current counters.
    #[must_use]
    pub fn stats(&self) -> ChangeLogStats {
        ChangeLogStats {
            memory_entries: u64::try_from(self.memory.len()).unwrap_or(u64::MAX),
            spilled_entries: self.spilled,
            spill_batches: self.spill_batches,
            spill_bytes: self.spill_bytes,
            budget_bytes: self.budget_bytes,
        }
    }

    /// Removes and returns every entry in capture order.
    ///
    /// The spill file is removed and the log is reset.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError`] when the spill file cannot be read or decoded.
    pub fn drain_all(&mut self) -> Result<Vec<Change>, VacuumError> {
        let mut changes = VecDeque::new();
        if self.spilled > 0 {
            let mut reader = BufReader::new(File::open(&self.path)?);
            loop {
                let mut tag = [0u8; 1];
                match reader.read_exact(&mut tag) {
                    Ok(()) => changes.push_back(decode_change(&mut reader, tag[0])?),
                    Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => break,
                    Err(err) => return Err(err.into()),
                }
            }
        }
        changes.append(&mut self.memory);
        self.memory_bytes = 0;
        self.spilled = 0;
        self.spill_batches = 0;
        self.spill_bytes = 0;
        match std::fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        Ok(changes.into())
    }

    /// Drops every entry and removes the spill file.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError`] when the spill file cannot be removed.
    pub fn discard(&mut self) -> Result<(), VacuumError> {
        self.memory.clear();
        self.memory_bytes = 0;
        self.spilled = 0;
        self.spill_batches = 0;
        self.spill_bytes = 0;
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    fn spill_memory(&mut self) -> Result<(), VacuumError> {
        if self.memory.is_empty() {
            return Ok(());
        }
        let mut bytes = Vec::new();
        for change in &self.memory {
            bytes.extend_from_slice(&encode_change(change)?);
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        file.write_all(&bytes)?;
        file.flush()?;
        self.spilled = self
            .spilled
            .saturating_add(u64::try_from(self.memory.len()).unwrap_or(u64::MAX));
        self.spill_batches += 1;
        self.spill_bytes = self
            .spill_bytes
            .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        self.memory.clear();
        self.memory_bytes = 0;
        Ok(())
    }
}

impl Drop for ChangeLog {
    fn drop(&mut self) {
        let _ = self.discard();
    }
}

fn encode_change(change: &Change) -> Result<Vec<u8>, VacuumError> {
    let mut bytes = Vec::new();
    match change {
        Change::Insert {
            tid,
            header,
            values,
        } => {
            bytes.push(INSERT_TAG);
            bytes.extend_from_slice(&tid.raw().to_le_bytes());
            encode_tuple_payload(&mut bytes, header, values)?;
        }
        Change::Update {
            old_tid,
            new_tid,
            header,
            values,
        } => {
            bytes.push(UPDATE_TAG);
            bytes.extend_from_slice(&old_tid.raw().to_le_bytes());
            bytes.extend_from_slice(&new_tid.raw().to_le_bytes());
            encode_tuple_payload(&mut bytes, header, values)?;
        }
        Change::Delete { tid } => {
            bytes.push(DELETE_TAG);
            bytes.extend_from_slice(&tid.raw().to_le_bytes());
        }
    }
    Ok(bytes)
}

fn encode_tuple_payload(
    bytes: &mut Vec<u8>,
    header: &HeapTupleHeader,
    values: &[Datum],
) -> Result<(), VacuumError> {
    let tuple = encode_tuple(header, values)?;
    let length = u32::try_from(tuple.len())
        .map_err(|_| VacuumError::Config("change-log tuple exceeds u32".into()))?;
    bytes.extend_from_slice(&length.to_le_bytes());
    bytes.extend_from_slice(&tuple);
    Ok(())
}

fn decode_change(reader: &mut impl Read, tag: u8) -> Result<Change, VacuumError> {
    match tag {
        INSERT_TAG => {
            let tid = read_tid(reader)?;
            let (header, values) = read_tuple(reader)?;
            Ok(Change::Insert {
                tid,
                header,
                values,
            })
        }
        UPDATE_TAG => {
            let old_tid = read_tid(reader)?;
            let new_tid = read_tid(reader)?;
            let (header, values) = read_tuple(reader)?;
            Ok(Change::Update {
                old_tid,
                new_tid,
                header,
                values,
            })
        }
        DELETE_TAG => Ok(Change::Delete {
            tid: read_tid(reader)?,
        }),
        other => Err(VacuumError::Config(format!(
            "unknown change-log entry tag {other}"
        ))),
    }
}

fn read_tid(reader: &mut impl Read) -> Result<IndexTid, VacuumError> {
    let mut raw = [0u8; 8];
    reader.read_exact(&mut raw)?;
    Ok(IndexTid::new(u64::from_le_bytes(raw)))
}

fn read_tuple(reader: &mut impl Read) -> Result<(HeapTupleHeader, Vec<Datum>), VacuumError> {
    let mut length = [0u8; 4];
    reader.read_exact(&mut length)?;
    let length = usize::try_from(u32::from_le_bytes(length))
        .map_err(|_| VacuumError::Config("change-log tuple length exceeds usize".into()))?;
    let mut bytes = vec![0u8; length];
    reader.read_exact(&mut bytes)?;
    Ok(decode_tuple(&bytes)?)
}

#[cfg(test)]
mod tests {
    use super::{Change, ChangeLog, ChangeSource, MemoryChangeSource};
    use crate::index_vacuum::IndexTid;
    use crate::test_support::TempDir;
    use rusty_mvcc::{CommandId, HeapTupleHeader, TransactionId};
    use rusty_types::Datum;

    fn change(value: i32) -> Change {
        Change::Insert {
            tid: IndexTid::new(value as u64),
            header: HeapTupleHeader::new(TransactionId::from_u32(10), CommandId::FIRST),
            values: vec![Datum::Int4(value)],
        }
    }

    #[test]
    fn a_generous_budget_keeps_everything_in_memory() {
        let dir = TempDir::new("change_log_memory");
        let mut log = ChangeLog::new(dir.join("log"), 1 << 20);
        for value in 0..50 {
            log.append(change(value)).unwrap();
        }
        assert!(!log.is_spilled());
        assert_eq!(log.len(), 50);
        assert_eq!(log.stats().spilled_entries, 0);
        assert_eq!(log.drain_all().unwrap().len(), 50);
    }

    #[test]
    fn a_tiny_budget_spills_and_preserves_order() {
        let dir = TempDir::new("change_log_spill");
        let mut log = ChangeLog::new(dir.join("log"), 1);
        for value in 0..40 {
            log.append(change(value)).unwrap();
        }
        assert!(log.is_spilled());
        assert!(log.stats().spilled_entries > 0);
        assert!(log.path().exists());
        let drained = log.drain_all().unwrap();
        assert_eq!(drained.len(), 40);
        for (position, entry) in drained.iter().enumerate() {
            assert_eq!(entry.tid(), IndexTid::new(position as u64));
        }
        assert!(!log.path().exists());
    }

    #[test]
    fn discard_removes_the_spill_file() {
        let dir = TempDir::new("change_log_discard");
        let mut log = ChangeLog::new(dir.join("log"), 1);
        for value in 0..10 {
            log.append(change(value)).unwrap();
        }
        assert!(log.path().exists());
        log.discard().unwrap();
        assert!(!log.path().exists());
        assert!(log.is_empty());
    }

    #[test]
    fn memory_source_drains_in_order() {
        let mut source = MemoryChangeSource::new();
        source.push(change(1));
        source.push(change(2));
        assert_eq!(source.len(), 2);
        let drained = source.drain_changes().unwrap();
        assert_eq!(drained.len(), 2);
        assert!(source.is_empty());
    }
}
