//! Per-transaction commit timestamps (`pg_commit_ts`).
//!
//! Each transaction id owns one 8-byte slot in an SLRU:
//!
//! | stored value | meaning |
//! |--------------|---------|
//! | `0` | no outcome recorded (in progress, or never committed) |
//! | `1` | the transaction aborted |
//! | `n >= 2` | the transaction committed at `n - 2` microseconds since the Unix epoch |
//!
//! [`CommitTimestampStore::commit_timestamp`] therefore returns
//! [`CommitTimestamp::InProgress`] for running or unknown xids,
//! [`CommitTimestamp::Aborted`] for rolled-back ones and
//! [`CommitTimestamp::Committed`] with the recorded time for committed ones.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_storage::PAGE_SIZE;

use crate::error::MvccError;
use crate::slru::Slru;
use crate::xid::TransactionId;

/// Timestamp slots per SLRU page.
pub const COMMIT_TS_SLOTS_PER_PAGE: u32 = PAGE_SIZE as u32 / 8;

const ABORTED: u64 = 1;
const COMMITTED_BIAS: u64 = 2;

/// The recorded outcome of a transaction for timestamp purposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommitTimestamp {
    /// The transaction committed at this many microseconds since the Unix
    /// epoch.
    Committed(u64),
    /// The transaction aborted.
    Aborted,
    /// No outcome was recorded: the transaction is running or unknown.
    InProgress,
}

impl CommitTimestamp {
    /// Returns the commit time in microseconds, if committed.
    #[must_use]
    pub const fn as_micros(self) -> Option<u64> {
        match self {
            Self::Committed(micros) => Some(micros),
            Self::Aborted | Self::InProgress => None,
        }
    }

    /// Returns `true` for [`CommitTimestamp::Committed`].
    #[must_use]
    pub const fn is_committed(self) -> bool {
        matches!(self, Self::Committed(_))
    }

    /// Returns `true` for [`CommitTimestamp::Aborted`].
    #[must_use]
    pub const fn is_aborted(self) -> bool {
        matches!(self, Self::Aborted)
    }

    /// Returns `true` for [`CommitTimestamp::InProgress`].
    #[must_use]
    pub const fn is_in_progress(self) -> bool {
        matches!(self, Self::InProgress)
    }
}

/// Returns the current time in microseconds since the Unix epoch.
#[must_use]
pub fn current_time_micros() -> u64 {
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros();
    u64::try_from(micros).unwrap_or(u64::MAX)
}

fn encode_commit(micros: u64) -> Result<u64, MvccError> {
    micros.checked_add(COMMITTED_BIAS).ok_or(MvccError::Wrap)
}

fn decode(raw: u64) -> CommitTimestamp {
    match raw {
        0 => CommitTimestamp::InProgress,
        ABORTED => CommitTimestamp::Aborted,
        _ => CommitTimestamp::Committed(raw - COMMITTED_BIAS),
    }
}

/// Commit and abort timestamps stored per transaction id.
#[derive(Debug)]
pub struct CommitTimestampStore {
    slru: Slru,
    entries: BTreeMap<TransactionId, u64>,
}

impl CommitTimestampStore {
    /// Creates an empty in-memory store.
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            slru: Slru::in_memory(),
            entries: BTreeMap::new(),
        }
    }

    /// Opens (or creates) a file-backed store in `dir`.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError`] when the directory cannot be read.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, MvccError> {
        let slru = Slru::open(dir)?;
        let mut store = Self {
            slru,
            entries: BTreeMap::new(),
        };
        store.reload();
        Ok(store)
    }

    fn reload(&mut self) {
        self.entries.clear();
        let pages: Vec<(u32, Box<[u8]>)> = self
            .slru
            .pages()
            .iter()
            .map(|(&page, bytes)| (page, bytes.clone()))
            .collect();
        for (page, bytes) in pages {
            for (index, chunk) in bytes.chunks_exact(8).enumerate() {
                let raw = u64::from_le_bytes([
                    chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
                ]);
                if raw == 0 {
                    continue;
                }
                let xid = page
                    .saturating_mul(COMMIT_TS_SLOTS_PER_PAGE)
                    .saturating_add(u32::try_from(index).unwrap_or(u32::MAX));
                self.entries.insert(TransactionId::from_u32(xid), raw);
            }
        }
    }

    fn write(&mut self, xid: TransactionId, raw: u64) -> Result<(), MvccError> {
        let page = xid.as_u32() / COMMIT_TS_SLOTS_PER_PAGE;
        let index = (xid.as_u32() % COMMIT_TS_SLOTS_PER_PAGE) as usize;
        let bytes = self.slru.page_mut(page)?;
        let start = index * 8;
        bytes[start..start + 8].copy_from_slice(&raw.to_le_bytes());
        self.entries.insert(xid, raw);
        Ok(())
    }

    /// Records that `xid` committed at `micros` microseconds since the Unix
    /// epoch.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Wrap`] for an unrepresentable timestamp and
    /// [`MvccError::Corrupt`] below the truncation floor.
    pub fn record_commit(&mut self, xid: TransactionId, micros: u64) -> Result<(), MvccError> {
        let raw = encode_commit(micros)?;
        self.write(xid, raw)
    }

    /// Records a commit at the current time.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`CommitTimestampStore::record_commit`].
    pub fn record_commit_now(&mut self, xid: TransactionId) -> Result<(), MvccError> {
        self.record_commit(xid, current_time_micros())
    }

    /// Records that `xid` aborted.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Corrupt`] below the truncation floor.
    pub fn record_abort(&mut self, xid: TransactionId) -> Result<(), MvccError> {
        self.write(xid, ABORTED)
    }

    /// Returns the recorded outcome for `xid`.
    #[must_use]
    pub fn commit_timestamp(&self, xid: TransactionId) -> CommitTimestamp {
        self.entries
            .get(&xid)
            .copied()
            .map_or(CommitTimestamp::InProgress, decode)
    }

    /// Returns the number of recorded outcomes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when nothing is recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Persists dirty pages.
    ///
    /// # Errors
    ///
    /// Returns any I/O error from the underlying SLRU.
    pub fn checkpoint(&mut self) -> Result<(), MvccError> {
        self.slru.checkpoint()
    }

    /// Drops state below `before` and returns the number of pages discarded.
    ///
    /// # Errors
    ///
    /// Returns any I/O error from the underlying SLRU.
    pub fn truncate(&mut self, before: TransactionId) -> Result<u64, MvccError> {
        let keep_page = before.as_u32() / COMMIT_TS_SLOTS_PER_PAGE;
        let dropped = self.slru.truncate(keep_page)?;
        self.entries
            .retain(|xid, _| xid.as_u32() / COMMIT_TS_SLOTS_PER_PAGE >= keep_page);
        Ok(dropped)
    }
}

#[cfg(test)]
mod tests {
    use super::{CommitTimestamp, CommitTimestampStore, current_time_micros};
    use crate::xid::TransactionId;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn xid(raw: u32) -> TransactionId {
        TransactionId::from_u32(raw)
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "rusty_mvcc_{prefix}_{}_{sequence}_{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn records_commit_and_abort_outcomes() {
        let mut store = CommitTimestampStore::in_memory();
        assert_eq!(store.commit_timestamp(xid(10)), CommitTimestamp::InProgress);
        store.record_commit(xid(10), 1_234).unwrap();
        store.record_abort(xid(11)).unwrap();
        assert_eq!(
            store.commit_timestamp(xid(10)),
            CommitTimestamp::Committed(1_234)
        );
        assert_eq!(store.commit_timestamp(xid(11)), CommitTimestamp::Aborted);
        assert_eq!(store.commit_timestamp(xid(12)), CommitTimestamp::InProgress);
        assert_eq!(store.len(), 2);
        assert!(store.commit_timestamp(xid(10)).is_committed());
        assert!(store.commit_timestamp(xid(11)).is_aborted());
        assert!(store.commit_timestamp(xid(12)).is_in_progress());
    }

    #[test]
    fn timestamps_survive_reopen() {
        let dir = TempDir::new("commit_ts_reopen");
        {
            let mut store = CommitTimestampStore::open(dir.path()).unwrap();
            store.record_commit(xid(42), 9_999).unwrap();
            store.record_abort(xid(43)).unwrap();
            store.checkpoint().unwrap();
        }
        let store = CommitTimestampStore::open(dir.path()).unwrap();
        assert_eq!(
            store.commit_timestamp(xid(42)),
            CommitTimestamp::Committed(9_999)
        );
        assert_eq!(store.commit_timestamp(xid(43)), CommitTimestamp::Aborted);
        assert_eq!(store.commit_timestamp(xid(44)), CommitTimestamp::InProgress);
    }

    #[test]
    fn uncheckpointed_timestamps_are_lost() {
        let dir = TempDir::new("commit_ts_crash");
        {
            let mut store = CommitTimestampStore::open(dir.path()).unwrap();
            store.record_commit(xid(42), 1).unwrap();
        }
        let store = CommitTimestampStore::open(dir.path()).unwrap();
        assert_eq!(store.commit_timestamp(xid(42)), CommitTimestamp::InProgress);
    }

    #[test]
    fn truncate_drops_old_timestamps() {
        let mut store = CommitTimestampStore::in_memory();
        store.record_commit(xid(10), 5).unwrap();
        store
            .record_commit(xid(super::COMMIT_TS_SLOTS_PER_PAGE + 10), 6)
            .unwrap();
        let dropped = store
            .truncate(xid(super::COMMIT_TS_SLOTS_PER_PAGE))
            .unwrap();
        assert_eq!(dropped, 1);
        assert_eq!(store.commit_timestamp(xid(10)), CommitTimestamp::InProgress);
        assert_eq!(
            store.commit_timestamp(xid(super::COMMIT_TS_SLOTS_PER_PAGE + 10)),
            CommitTimestamp::Committed(6)
        );
    }

    #[test]
    fn current_time_is_reasonable() {
        let now = current_time_micros();
        assert!(now > 1_000_000);
        assert_eq!(CommitTimestamp::Committed(7).as_micros(), Some(7));
        assert_eq!(CommitTimestamp::Aborted.as_micros(), None);
    }
}
