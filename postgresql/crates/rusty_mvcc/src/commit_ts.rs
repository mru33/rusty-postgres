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

use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::MvccError;
use crate::slru::{DEFAULT_SLRU_SLOTS, SLRU_PAYLOAD_SIZE, SlruBuffer, SlruPage, SlruStats};
use crate::xid::TransactionId;

/// Timestamp slots per SLRU page.
pub const COMMIT_TS_SLOTS_PER_PAGE: u32 = SLRU_PAYLOAD_SIZE as u32 / 8;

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

struct CommitTsInner {
    buffer: SlruBuffer<SlruPage>,
    last: Option<(TransactionId, u64)>,
    last_loaded: bool,
}

impl CommitTsInner {
    fn write(&mut self, xid: TransactionId, raw: u64) -> Result<(), MvccError> {
        let page = xid.as_u32() / COMMIT_TS_SLOTS_PER_PAGE;
        let index = (xid.as_u32() % COMMIT_TS_SLOTS_PER_PAGE) as usize;
        if page < self.buffer.floor() {
            return Err(MvccError::InvalidXid(xid));
        }
        let mut pin = self.buffer.pin(page)?;
        let start = index * 8;
        pin.as_mut_slice()[start..start + 8].copy_from_slice(&raw.to_le_bytes());
        Ok(())
    }

    fn read(&mut self, xid: TransactionId) -> CommitTimestamp {
        let page = xid.as_u32() / COMMIT_TS_SLOTS_PER_PAGE;
        let index = (xid.as_u32() % COMMIT_TS_SLOTS_PER_PAGE) as usize;
        if page < self.buffer.floor() {
            return CommitTimestamp::InProgress;
        }
        let Ok(Some(pin)) = self.buffer.pin_existing(page) else {
            return CommitTimestamp::InProgress;
        };
        let start = index * 8;
        let bytes = pin.as_slice();
        let raw = u64::from_le_bytes([
            bytes[start],
            bytes[start + 1],
            bytes[start + 2],
            bytes[start + 3],
            bytes[start + 4],
            bytes[start + 5],
            bytes[start + 6],
            bytes[start + 7],
        ]);
        decode(raw)
    }

    fn scan(&mut self) -> usize {
        let mut count = 0usize;
        let mut last: Option<(TransactionId, u64)> = None;
        let pages = self.buffer.stored_pages().unwrap_or_default();
        for page in pages {
            let Ok(Some(pin)) = self.buffer.pin_existing(page) else {
                continue;
            };
            for (index, chunk) in pin.as_slice().chunks_exact(8).enumerate() {
                let raw = u64::from_le_bytes([
                    chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
                ]);
                if raw == 0 {
                    continue;
                }
                count += 1;
                if let CommitTimestamp::Committed(micros) = decode(raw) {
                    let xid = TransactionId::from_u32(
                        page.saturating_mul(COMMIT_TS_SLOTS_PER_PAGE)
                            .saturating_add(u32::try_from(index).unwrap_or(u32::MAX)),
                    );
                    let newer = match last {
                        None => true,
                        Some((last_xid, last_micros)) => {
                            micros > last_micros
                                || (micros == last_micros && xid.as_u32() > last_xid.as_u32())
                        }
                    };
                    if newer {
                        last = Some((xid, micros));
                    }
                }
            }
        }
        self.last = last;
        self.last_loaded = true;
        count
    }
}

/// Commit and abort timestamps stored per transaction id.
pub struct CommitTimestampStore {
    inner: Mutex<CommitTsInner>,
}

impl std::fmt::Debug for CommitTimestampStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommitTimestampStore")
            .finish_non_exhaustive()
    }
}

impl CommitTimestampStore {
    /// Creates an empty in-memory store.
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            inner: Mutex::new(CommitTsInner {
                buffer: SlruBuffer::in_memory(DEFAULT_SLRU_SLOTS),
                last: None,
                last_loaded: true,
            }),
        }
    }

    /// Opens (or creates) a file-backed store in `dir`.
    ///
    /// Pages are loaded on demand through the SLRU buffer pool.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError`] when the directory cannot be read.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, MvccError> {
        Ok(Self {
            inner: Mutex::new(CommitTsInner {
                buffer: SlruBuffer::open(dir, DEFAULT_SLRU_SLOTS)?,
                last: None,
                last_loaded: false,
            }),
        })
    }

    /// Records that `xid` committed at `micros` microseconds since the Unix
    /// epoch.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Wrap`] for an unrepresentable timestamp and
    /// [`MvccError::InvalidXid`] below the truncation floor.
    pub fn record_commit(&self, xid: TransactionId, micros: u64) -> Result<(), MvccError> {
        let raw = encode_commit(micros)?;
        let mut inner = crate::lock(&self.inner);
        inner.write(xid, raw)?;
        let newer = match inner.last {
            None => true,
            Some((last_xid, last_micros)) => {
                micros > last_micros || (micros == last_micros && xid.as_u32() > last_xid.as_u32())
            }
        };
        if newer {
            inner.last = Some((xid, micros));
        }
        inner.last_loaded = true;
        Ok(())
    }

    /// Records a commit at the current time.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`CommitTimestampStore::record_commit`].
    pub fn record_commit_now(&self, xid: TransactionId) -> Result<(), MvccError> {
        self.record_commit(xid, current_time_micros())
    }

    /// Records that `xid` aborted.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::InvalidXid`] below the truncation floor.
    pub fn record_abort(&self, xid: TransactionId) -> Result<(), MvccError> {
        crate::lock(&self.inner).write(xid, ABORTED)
    }

    /// Returns the recorded outcome for `xid`.
    #[must_use]
    pub fn commit_timestamp(&self, xid: TransactionId) -> CommitTimestamp {
        crate::lock(&self.inner).read(xid)
    }

    /// Returns the most recently committed transaction and its timestamp.
    ///
    /// Ties on the timestamp are broken by the larger xid. After a reopen the
    /// stored pages are scanned once to rebuild the marker.
    #[must_use]
    pub fn last_committed(&self) -> Option<(TransactionId, u64)> {
        let mut inner = crate::lock(&self.inner);
        if !inner.last_loaded {
            inner.scan();
        }
        inner.last
    }

    /// Returns the number of recorded outcomes.
    #[must_use]
    pub fn len(&self) -> usize {
        crate::lock(&self.inner).scan()
    }

    /// Returns `true` when nothing is recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns buffer pool statistics.
    #[must_use]
    pub fn stats(&self) -> SlruStats {
        crate::lock(&self.inner).buffer.stats()
    }

    /// Persists dirty pages.
    ///
    /// # Errors
    ///
    /// Returns any I/O error from the underlying SLRU.
    pub fn checkpoint(&self) -> Result<(), MvccError> {
        crate::lock(&self.inner).buffer.checkpoint()
    }

    /// Drops state below `before` and returns the number of pages discarded.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Unsupported`] while a page is pinned and any I/O
    /// error from the underlying SLRU.
    pub fn truncate(&self, before: TransactionId) -> Result<u64, MvccError> {
        let keep_page = before.as_u32() / COMMIT_TS_SLOTS_PER_PAGE;
        let mut inner = crate::lock(&self.inner);
        let dropped = inner.buffer.truncate(keep_page)?;
        inner.last = None;
        inner.last_loaded = false;
        Ok(dropped)
    }
}

#[cfg(test)]
mod tests {
    use super::{CommitTimestamp, CommitTimestampStore, current_time_micros};
    use crate::xid::TransactionId;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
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
        let store = CommitTimestampStore::in_memory();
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
            let store = CommitTimestampStore::open(dir.path()).unwrap();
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
            let store = CommitTimestampStore::open(dir.path()).unwrap();
            store.record_commit(xid(42), 1).unwrap();
        }
        let store = CommitTimestampStore::open(dir.path()).unwrap();
        assert_eq!(store.commit_timestamp(xid(42)), CommitTimestamp::InProgress);
    }

    #[test]
    fn truncate_drops_old_timestamps() {
        let store = CommitTimestampStore::in_memory();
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
    fn last_committed_tracks_the_newest_timestamp() {
        let store = CommitTimestampStore::in_memory();
        assert_eq!(store.last_committed(), None);
        store.record_commit(xid(10), 100).unwrap();
        assert_eq!(store.last_committed(), Some((xid(10), 100)));
        store.record_commit(xid(11), 200).unwrap();
        assert_eq!(store.last_committed(), Some((xid(11), 200)));
        // Older timestamps and aborts do not move the marker backwards.
        store.record_commit(xid(12), 150).unwrap();
        store.record_abort(xid(13)).unwrap();
        assert_eq!(store.last_committed(), Some((xid(11), 200)));
    }

    #[test]
    fn last_committed_survives_reopen() {
        let dir = TempDir::new("commit_ts_last");
        {
            let store = CommitTimestampStore::open(dir.path()).unwrap();
            store.record_commit(xid(10), 100).unwrap();
            store.record_commit(xid(11), 300).unwrap();
            store.checkpoint().unwrap();
        }
        let store = CommitTimestampStore::open(dir.path()).unwrap();
        assert_eq!(store.last_committed(), Some((xid(11), 300)));
    }

    #[test]
    fn truncate_recomputes_last_committed() {
        let store = CommitTimestampStore::in_memory();
        store.record_commit(xid(10), 100).unwrap();
        store
            .record_commit(xid(super::COMMIT_TS_SLOTS_PER_PAGE + 10), 200)
            .unwrap();
        assert_eq!(
            store.last_committed(),
            Some((xid(super::COMMIT_TS_SLOTS_PER_PAGE + 10), 200))
        );
        store
            .truncate(xid(super::COMMIT_TS_SLOTS_PER_PAGE))
            .unwrap();
        assert_eq!(
            store.last_committed(),
            Some((xid(super::COMMIT_TS_SLOTS_PER_PAGE + 10), 200))
        );
        store
            .truncate(xid(super::COMMIT_TS_SLOTS_PER_PAGE * 2))
            .unwrap();
        assert_eq!(store.last_committed(), None);
    }

    #[test]
    fn many_timestamps_survive_buffer_eviction() {
        let store = CommitTimestampStore::in_memory();
        let mut expected = Vec::new();
        for page in 0..40u32 {
            let xid = xid(page * super::COMMIT_TS_SLOTS_PER_PAGE + 3);
            let micros = u64::from(page) + 1;
            store.record_commit(xid, micros).unwrap();
            expected.push((xid, micros));
        }
        for (xid, micros) in expected {
            assert_eq!(
                store.commit_timestamp(xid),
                CommitTimestamp::Committed(micros)
            );
        }
        assert!(store.stats().evictions > 0);
    }

    #[test]
    fn concurrent_timestamp_records() {
        let store = Arc::new(CommitTimestampStore::in_memory());
        let threads = 8u32;
        let per_thread = 100u32;
        let mut joins = Vec::new();
        for thread in 0..threads {
            let store = Arc::clone(&store);
            joins.push(std::thread::spawn(move || {
                for index in 0..per_thread {
                    let raw = thread * 1000 + index;
                    store.record_commit(xid(raw), u64::from(raw)).unwrap();
                }
            }));
        }
        for join in joins {
            join.join().unwrap();
        }
        for thread in 0..threads {
            for index in 0..per_thread {
                let raw = thread * 1000 + index;
                assert_eq!(
                    store.commit_timestamp(xid(raw)),
                    CommitTimestamp::Committed(u64::from(raw))
                );
            }
        }
    }

    #[test]
    fn current_time_is_reasonable() {
        let now = current_time_micros();
        assert!(now > 1_000_000);
        assert_eq!(CommitTimestamp::Committed(7).as_micros(), Some(7));
        assert_eq!(CommitTimestamp::Aborted.as_micros(), None);
    }
}
