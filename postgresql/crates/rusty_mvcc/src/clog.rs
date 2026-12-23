//! The commit log (`pg_xact`).
//!
//! Every transaction id has a two-bit status stored four to a byte:
//!
//! | bits | [`TransactionStatus`] |
//! |------|-----------------------|
//! | 0 | `InProgress` |
//! | 1 | `Committed` |
//! | 2 | `Aborted` |
//! | 3 | `SubCommitted` |
//!
//! Statuses are grouped into 8 KiB pages (32 768 xids per page), and pages into
//! SLRU-style segments of [`CLOG_PAGES_PER_SEGMENT`] pages (1 048 576 xids per
//! segment). Each segment is one [`rusty_storage::RelationFile`] named `0000`,
//! `0001`, ... in the commit log directory, which is exactly PostgreSQL's
//! `pg_xact` layout.
//!
//! Persistence is explicit: [`Clog::set_status`] only updates the buffer pool.
//! [`Clog::checkpoint`] writes every dirty page and *then* fsyncs each touched
//! segment, so a crash leaves either the old or the new complete page on disk.
//! [`Clog::truncate`] drops segments below a floor once the vacuum horizon
//! proves nobody needs them.

use std::fmt;
use std::path::Path;
use std::sync::Mutex;

use crate::error::MvccError;
use crate::slru::{DEFAULT_SLRU_SLOTS, SLRU_PAYLOAD_SIZE, SlruBuffer, SlruPage, SlruStats};
use crate::xid::TransactionId;

/// Number of transaction statuses stored in one byte.
pub const CLOG_XACTS_PER_BYTE: u32 = 4;
/// Number of transaction statuses stored in one page.
pub const CLOG_XACTS_PER_PAGE: u32 = SLRU_PAYLOAD_SIZE as u32 * CLOG_XACTS_PER_BYTE;
/// Number of pages in one SLRU segment.
pub const CLOG_PAGES_PER_SEGMENT: u32 = 32;
/// Number of transaction statuses stored in one SLRU segment.
pub const CLOG_XACTS_PER_SEGMENT: u32 = CLOG_XACTS_PER_PAGE * CLOG_PAGES_PER_SEGMENT;

/// The outcome of a transaction as recorded in the commit log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum TransactionStatus {
    /// The transaction has not finished (or the status was never written).
    #[default]
    InProgress = 0,
    /// The transaction committed.
    Committed = 1,
    /// The transaction aborted or rolled back.
    Aborted = 2,
    /// A subtransaction committed but its parent has not committed yet.
    SubCommitted = 3,
}

impl TransactionStatus {
    /// Decodes the two-bit representation.
    #[must_use]
    pub const fn from_bits(bits: u8) -> Self {
        match bits & 0b11 {
            0 => Self::InProgress,
            1 => Self::Committed,
            2 => Self::Aborted,
            _ => Self::SubCommitted,
        }
    }

    /// Returns the two-bit representation.
    #[must_use]
    pub const fn bits(self) -> u8 {
        self as u8
    }

    /// Returns `true` for [`TransactionStatus::Committed`].
    #[must_use]
    pub const fn is_committed(self) -> bool {
        matches!(self, Self::Committed)
    }

    /// Returns `true` for [`TransactionStatus::Aborted`].
    #[must_use]
    pub const fn is_aborted(self) -> bool {
        matches!(self, Self::Aborted)
    }
}

impl fmt::Display for TransactionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InProgress => "in progress",
            Self::Committed => "committed",
            Self::Aborted => "aborted",
            Self::SubCommitted => "sub-committed",
        })
    }
}

/// Returns the page that stores `xid`.
#[must_use]
pub const fn xid_page(xid: TransactionId) -> u32 {
    xid.as_u32() / CLOG_XACTS_PER_PAGE
}

/// Returns the SLRU segment that stores `xid`.
#[must_use]
pub const fn xid_segment(xid: TransactionId) -> u32 {
    xid_page(xid) / CLOG_PAGES_PER_SEGMENT
}

/// Returns the file name of an SLRU segment, e.g. `0000` or `000A`.
#[must_use]
pub fn segment_name(segment: u32) -> String {
    format!("{segment:04X}")
}

/// Hook invoked instead of [`RelationFile::fsync`] during
/// [`Clog::checkpoint`].
///
/// Tests use it to count syncs or inject a failure. The default is a real
/// `fsync`.
pub use crate::slru::SyncHook;

fn page_of(raw: u32) -> u32 {
    raw / CLOG_XACTS_PER_PAGE
}

fn decode(buf: &[u8], raw: u32) -> TransactionStatus {
    let index = (raw % CLOG_XACTS_PER_PAGE) as usize;
    let byte = buf[index / 4];
    let shift = u32::try_from(index % 4).unwrap_or(0) * 2;
    TransactionStatus::from_bits(shift_byte(byte, shift))
}

fn encode(buf: &mut [u8], raw: u32, status: TransactionStatus) {
    let index = (raw % CLOG_XACTS_PER_PAGE) as usize;
    let shift = u32::try_from(index % 4).unwrap_or(0) * 2;
    let mask = 0b11 << shift;
    buf[index / 4] = (buf[index / 4] & !mask) | (status.bits() << shift);
}

fn shift_byte(byte: u8, shift: u32) -> u8 {
    (byte >> shift) & 0b11
}

/// The commit log.
///
/// It can be purely in memory ([`Clog::in_memory`]) or backed by a directory of
/// segment files ([`Clog::open`]). Pages live in a bounded SLRU buffer pool;
/// the file is the durable copy.
pub struct Clog {
    buffer: Mutex<SlruBuffer<SlruPage>>,
}

impl fmt::Debug for Clog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let buffer = crate::lock(&self.buffer);
        f.debug_struct("Clog").field("buffer", &*buffer).finish()
    }
}

impl Clog {
    /// Creates an empty in-memory commit log.
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            buffer: Mutex::new(SlruBuffer::in_memory(DEFAULT_SLRU_SLOTS)),
        }
    }

    /// Opens (or creates) a commit log stored in `dir`.
    ///
    /// Pages are loaded on demand through the SLRU buffer pool.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Io`] when the directory or a segment cannot be
    /// accessed and [`MvccError::Corrupt`] when a segment file is malformed.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, MvccError> {
        Ok(Self {
            buffer: Mutex::new(SlruBuffer::open(dir, DEFAULT_SLRU_SLOTS)?),
        })
    }

    /// Returns `true` when this commit log is backed by files.
    #[must_use]
    pub fn is_file_backed(&self) -> bool {
        crate::lock(&self.buffer).is_file_backed()
    }

    /// Returns the number of cached pages.
    #[must_use]
    pub fn cached_pages(&self) -> usize {
        crate::lock(&self.buffer).stats().resident
    }

    /// Returns the number of pages changed since the last checkpoint.
    #[must_use]
    pub fn dirty_pages(&self) -> usize {
        crate::lock(&self.buffer).dirty_pages()
    }

    /// Returns the first page this commit log still tracks.
    ///
    /// Reads below it report [`TransactionStatus::Committed`]: truncation is
    /// only allowed once every snapshot is past those ids and tuples have been
    /// frozen, so a late read must not resurrect them as "in progress".
    #[must_use]
    pub fn oldest_page(&self) -> u32 {
        crate::lock(&self.buffer).floor()
    }

    /// Returns how many pages have been written to disk so far.
    #[must_use]
    pub fn writes(&self) -> u64 {
        crate::lock(&self.buffer).stats().writes
    }

    /// Returns how many segment syncs have been performed so far.
    #[must_use]
    pub fn syncs(&self) -> u64 {
        crate::lock(&self.buffer).stats().syncs
    }

    /// Returns the number of open segment files.
    #[must_use]
    pub fn segment_count(&self) -> usize {
        crate::lock(&self.buffer).segment_count()
    }

    /// Returns the buffer pool statistics.
    #[must_use]
    pub fn stats(&self) -> SlruStats {
        crate::lock(&self.buffer).stats()
    }

    /// Installs a hook used instead of `fsync` by [`Clog::checkpoint`].
    pub fn set_sync_hook(&self, hook: Option<SyncHook>) {
        crate::lock(&self.buffer).set_sync_hook(hook);
    }

    /// Returns the status recorded for `xid`.
    ///
    /// A page that fails its checksum is reported as
    /// [`TransactionStatus::InProgress`]; use [`Clog::stats`] or a direct
    /// buffer read to observe the corruption.
    #[must_use]
    pub fn get_status(&self, xid: TransactionId) -> TransactionStatus {
        let mut buffer = crate::lock(&self.buffer);
        let page = page_of(xid.as_u32());
        if page < buffer.floor() {
            return TransactionStatus::Committed;
        }
        match buffer.pin_existing(page) {
            Ok(Some(pin)) => decode(pin.as_slice(), xid.as_u32()),
            Ok(None) => TransactionStatus::InProgress,
            Err(_) => TransactionStatus::InProgress,
        }
    }

    /// Records `status` for `xid` in memory.
    ///
    /// The change becomes durable only after [`Clog::checkpoint`] or
    /// [`Clog::flush`].
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::InvalidXid`] when `xid` is below the truncation
    /// floor.
    pub fn set_status(
        &self,
        xid: TransactionId,
        status: TransactionStatus,
    ) -> Result<(), MvccError> {
        let mut buffer = crate::lock(&self.buffer);
        let page = page_of(xid.as_u32());
        if page < buffer.floor() {
            return Err(MvccError::InvalidXid(xid));
        }
        let mut pin = buffer.pin(page)?;
        encode(pin.as_mut_slice(), xid.as_u32(), status);
        Ok(())
    }

    /// Writes every dirty page and fsyncs each touched segment.
    ///
    /// Writes happen before any sync, so a failed sync leaves the pages marked
    /// dirty and the caller can retry.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Io`] when a write or sync fails and
    /// [`MvccError::Corrupt`] when internal bookkeeping is inconsistent.
    pub fn checkpoint(&self) -> Result<(), MvccError> {
        crate::lock(&self.buffer).checkpoint()
    }

    /// Group-commit barrier: flushes dirty pages, fsyncs the touched segments
    /// and records `lsn` as durable.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Clog::checkpoint`].
    pub fn flush(&self, lsn: u64) -> Result<(), MvccError> {
        crate::lock(&self.buffer).flush(lsn)
    }

    /// Returns the durable-LSN watermark recorded by [`Clog::flush`].
    #[must_use]
    pub fn flushed_lsn(&self) -> u64 {
        crate::lock(&self.buffer).flushed_lsn()
    }

    /// Discards every page older than the page containing `before` and removes
    /// the corresponding segment files.
    ///
    /// Returns the number of cached pages that were dropped. Reads for ids
    /// below the new floor report [`TransactionStatus::Committed`] and writes
    /// fail with [`MvccError::InvalidXid`]. The caller is responsible for
    /// having frozen every tuple that could still reference those ids.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Unsupported`] while any buffer page is pinned and
    /// [`MvccError::Io`] when a segment file cannot be removed.
    pub fn truncate(&self, before: TransactionId) -> Result<u64, MvccError> {
        let keep_page = page_of(before.as_u32());
        crate::lock(&self.buffer).truncate(keep_page)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CLOG_XACTS_PER_PAGE, CLOG_XACTS_PER_SEGMENT, Clog, TransactionStatus, segment_name,
        xid_page, xid_segment,
    };
    use crate::error::MvccError;
    use crate::xid::TransactionId;
    use rusty_storage::StorageError;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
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
            std::fs::create_dir_all(&path).expect("create temporary directory");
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
    fn statuses_roundtrip_in_memory() {
        let clog = Clog::in_memory();
        let statuses = [
            TransactionStatus::Committed,
            TransactionStatus::Aborted,
            TransactionStatus::SubCommitted,
            TransactionStatus::InProgress,
        ];
        for (offset, status) in statuses.into_iter().enumerate() {
            clog.set_status(xid(100 + offset as u32), status).unwrap();
        }
        for (offset, status) in statuses.into_iter().enumerate() {
            assert_eq!(clog.get_status(xid(100 + offset as u32)), status);
        }
    }

    #[test]
    fn statuses_survive_buffer_eviction() {
        let clog = Clog::in_memory();
        let mut expected = Vec::new();
        for page in 0..40u32 {
            let xid = xid(page * CLOG_XACTS_PER_PAGE + 7);
            let status = match page % 4 {
                0 => TransactionStatus::Committed,
                1 => TransactionStatus::Aborted,
                2 => TransactionStatus::SubCommitted,
                _ => TransactionStatus::InProgress,
            };
            clog.set_status(xid, status).unwrap();
            expected.push((xid, status));
        }
        for (xid, status) in expected {
            assert_eq!(clog.get_status(xid), status);
        }
        assert!(clog.stats().evictions > 0);
    }

    #[test]
    fn sync_hook_runs_under_concurrency() {
        let dir = TempDir::new("clog_concurrent_hook");
        let clog = Clog::open(dir.path()).unwrap();
        let syncs = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&syncs);
        clog.set_sync_hook(Some(Box::new(move |_file| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })));
        let clog = Arc::new(clog);
        let mut joins = Vec::new();
        for thread in 0..8u32 {
            let clog = Arc::clone(&clog);
            joins.push(std::thread::spawn(move || {
                for index in 0..50u32 {
                    let xid = xid(thread * 1000 + index);
                    clog.set_status(xid, TransactionStatus::Committed).unwrap();
                    assert_eq!(clog.get_status(xid), TransactionStatus::Committed);
                }
                clog.checkpoint().unwrap();
            }));
        }
        for join in joins {
            join.join().unwrap();
        }
        assert!(syncs.load(Ordering::SeqCst) > 0);
    }

    #[test]
    fn concurrent_status_updates_are_serialized() {
        let clog = Arc::new(Mutex::new(Clog::in_memory()));
        let threads = 8u32;
        let per_thread = 100u32;
        let mut joins = Vec::new();
        for thread in 0..threads {
            let clog = Arc::clone(&clog);
            joins.push(std::thread::spawn(move || {
                for index in 0..per_thread {
                    let xid = xid(thread * 1000 + index);
                    let status = if (thread + index) % 2 == 0 {
                        TransactionStatus::Committed
                    } else {
                        TransactionStatus::Aborted
                    };
                    clog.lock().unwrap().set_status(xid, status).unwrap();
                    assert_eq!(clog.lock().unwrap().get_status(xid), status);
                }
            }));
        }
        for join in joins {
            join.join().unwrap();
        }
        let clog = clog.lock().unwrap();
        for thread in 0..threads {
            for index in 0..per_thread {
                let xid = xid(thread * 1000 + index);
                let expected = if (thread + index) % 2 == 0 {
                    TransactionStatus::Committed
                } else {
                    TransactionStatus::Aborted
                };
                assert_eq!(clog.get_status(xid), expected);
            }
        }
    }

    #[test]
    fn statuses_share_a_byte_without_interference() {
        let clog = Clog::in_memory();
        let base = 400;
        clog.set_status(xid(base), TransactionStatus::Committed)
            .unwrap();
        clog.set_status(xid(base + 1), TransactionStatus::Aborted)
            .unwrap();
        clog.set_status(xid(base + 2), TransactionStatus::SubCommitted)
            .unwrap();
        clog.set_status(xid(base + 3), TransactionStatus::InProgress)
            .unwrap();
        assert_eq!(clog.get_status(xid(base)), TransactionStatus::Committed);
        assert_eq!(clog.get_status(xid(base + 1)), TransactionStatus::Aborted);
        assert_eq!(
            clog.get_status(xid(base + 2)),
            TransactionStatus::SubCommitted
        );
        assert_eq!(
            clog.get_status(xid(base + 3)),
            TransactionStatus::InProgress
        );
        assert_eq!(
            clog.get_status(xid(base + 4)),
            TransactionStatus::InProgress
        );
    }

    #[test]
    fn default_status_is_in_progress() {
        let clog = Clog::in_memory();
        assert_eq!(clog.get_status(xid(7)), TransactionStatus::InProgress);
        assert_eq!(
            clog.get_status(TransactionId::INVALID),
            TransactionStatus::InProgress
        );
    }

    #[test]
    fn page_and_segment_math() {
        assert_eq!(CLOG_XACTS_PER_PAGE, 32_752);
        assert_eq!(CLOG_XACTS_PER_SEGMENT, 1_048_064);
        assert_eq!(xid_page(xid(0)), 0);
        assert_eq!(xid_page(xid(CLOG_XACTS_PER_PAGE - 1)), 0);
        assert_eq!(xid_page(xid(CLOG_XACTS_PER_PAGE)), 1);
        assert_eq!(xid_segment(xid(0)), 0);
        assert_eq!(xid_segment(xid(CLOG_XACTS_PER_SEGMENT)), 1);
        assert_eq!(segment_name(0), "0000");
        assert_eq!(segment_name(10), "000A");
    }

    #[test]
    fn status_bits_match_postgresql() {
        assert_eq!(TransactionStatus::InProgress.bits(), 0);
        assert_eq!(TransactionStatus::Committed.bits(), 1);
        assert_eq!(TransactionStatus::Aborted.bits(), 2);
        assert_eq!(TransactionStatus::SubCommitted.bits(), 3);
        assert_eq!(
            TransactionStatus::from_bits(0b1110),
            TransactionStatus::Aborted
        );
        assert!(TransactionStatus::Committed.is_committed());
        assert!(TransactionStatus::Aborted.is_aborted());
        assert_eq!(TransactionStatus::default(), TransactionStatus::InProgress);
    }

    #[test]
    fn persistence_across_reopen() {
        let dir = TempDir::new("clog_reopen");
        {
            let clog = Clog::open(dir.path()).unwrap();
            clog.set_status(xid(5), TransactionStatus::Committed)
                .unwrap();
            clog.set_status(xid(6), TransactionStatus::Aborted).unwrap();
            clog.set_status(xid(1_048_576), TransactionStatus::SubCommitted)
                .unwrap();
            clog.checkpoint().unwrap();
            assert_eq!(clog.dirty_pages(), 0);
        }
        let clog = Clog::open(dir.path()).unwrap();
        assert_eq!(clog.get_status(xid(5)), TransactionStatus::Committed);
        assert_eq!(clog.get_status(xid(6)), TransactionStatus::Aborted);
        assert_eq!(
            clog.get_status(xid(1_048_576)),
            TransactionStatus::SubCommitted
        );
        assert_eq!(clog.get_status(xid(7)), TransactionStatus::InProgress);
    }

    #[test]
    fn uncheckpointed_changes_are_lost() {
        let dir = TempDir::new("clog_crash");
        {
            let clog = Clog::open(dir.path()).unwrap();
            clog.set_status(xid(5), TransactionStatus::Committed)
                .unwrap();
            assert_eq!(clog.dirty_pages(), 1);
            // Dropped without a checkpoint: nothing was written or synced.
        }
        let clog = Clog::open(dir.path()).unwrap();
        assert_eq!(clog.get_status(xid(5)), TransactionStatus::InProgress);
    }

    #[test]
    fn sync_hook_runs_once_per_dirty_segment() {
        let dir = TempDir::new("clog_hook");
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let clog = Clog::open(dir.path()).unwrap();
        clog.set_sync_hook(Some(Box::new(move |_file| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })));
        clog.set_status(xid(5), TransactionStatus::Committed)
            .unwrap();
        clog.set_status(xid(1_048_576), TransactionStatus::Aborted)
            .unwrap();
        clog.checkpoint().unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "one sync per touched segment"
        );
        assert_eq!(clog.syncs(), 2);
        assert_eq!(clog.writes(), 2);
    }

    #[test]
    fn sync_hook_failure_keeps_pages_dirty() {
        let dir = TempDir::new("clog_hook_fail");
        let clog = Clog::open(dir.path()).unwrap();
        clog.set_sync_hook(Some(Box::new(|_file| {
            Err(StorageError::Io(std::io::Error::other("sync failed")))
        })));
        clog.set_status(xid(5), TransactionStatus::Committed)
            .unwrap();
        let err = clog.checkpoint().unwrap_err();
        assert!(matches!(err, MvccError::Io(_)));
        assert_eq!(clog.dirty_pages(), 1);
        // The write itself happened, so the page is on disk even though the
        // sync reported failure.
        clog.set_sync_hook(None);
        clog.checkpoint().unwrap();
        assert_eq!(clog.dirty_pages(), 0);
    }

    #[test]
    fn truncate_discards_old_pages_and_segments() {
        let dir = TempDir::new("clog_truncate");
        let clog = Clog::open(dir.path()).unwrap();
        clog.set_status(xid(5), TransactionStatus::Committed)
            .unwrap();
        clog.set_status(xid(1_048_576), TransactionStatus::Aborted)
            .unwrap();
        clog.checkpoint().unwrap();
        assert!(dir.path().join("0000").exists());

        let dropped = clog.truncate(xid(1_048_576)).unwrap();
        assert_eq!(dropped, 1);
        assert!(!dir.path().join("0000").exists());
        assert!(dir.path().join("0001").exists());
        assert_eq!(clog.oldest_page(), 32);

        // Below the floor reads are treated as committed, writes are rejected.
        assert_eq!(clog.get_status(xid(5)), TransactionStatus::Committed);
        assert!(matches!(
            clog.set_status(xid(5), TransactionStatus::Aborted),
            Err(MvccError::InvalidXid(_))
        ));
        assert_eq!(clog.get_status(xid(1_048_576)), TransactionStatus::Aborted);
    }

    #[test]
    fn truncation_floor_survives_reopen() {
        let dir = TempDir::new("clog_floor");
        {
            let clog = Clog::open(dir.path()).unwrap();
            clog.set_status(xid(5), TransactionStatus::Committed)
                .unwrap();
            clog.checkpoint().unwrap();
            assert_eq!(clog.truncate(xid(CLOG_XACTS_PER_PAGE)).unwrap(), 1);
            assert_eq!(clog.oldest_page(), 1);
        }
        let clog = Clog::open(dir.path()).unwrap();
        assert_eq!(clog.oldest_page(), 1);
        assert_eq!(clog.get_status(xid(5)), TransactionStatus::Committed);
    }

    #[test]
    fn truncate_is_idempotent_and_monotonic() {
        let clog = Clog::in_memory();
        clog.set_status(xid(5), TransactionStatus::Committed)
            .unwrap();
        assert_eq!(clog.truncate(xid(CLOG_XACTS_PER_PAGE)).unwrap(), 1);
        assert_eq!(clog.truncate(xid(50)).unwrap(), 0);
        assert_eq!(clog.oldest_page(), 1);
    }

    #[test]
    fn checkpoint_without_changes_is_a_noop() {
        let dir = TempDir::new("clog_noop");
        let clog = Clog::open(dir.path()).unwrap();
        clog.checkpoint().unwrap();
        assert_eq!(clog.syncs(), 0);
        assert_eq!(clog.writes(), 0);
        assert_eq!(clog.segment_count(), 0);
    }

    #[test]
    fn in_memory_checkpoint_clears_dirty_pages() {
        let clog = Clog::in_memory();
        clog.set_status(xid(1), TransactionStatus::Committed)
            .unwrap();
        assert_eq!(clog.dirty_pages(), 1);
        clog.checkpoint().unwrap();
        assert_eq!(clog.dirty_pages(), 0);
        assert_eq!(clog.get_status(xid(1)), TransactionStatus::Committed);
    }

    #[test]
    fn segment_files_use_slru_naming() {
        let dir = TempDir::new("clog_names");
        let clog = Clog::open(dir.path()).unwrap();
        clog.set_status(xid(1_048_576), TransactionStatus::Committed)
            .unwrap();
        clog.checkpoint().unwrap();
        let metadata = std::fs::metadata(dir.path().join("0001")).unwrap();
        assert_eq!(metadata.len(), rusty_storage::PAGE_SIZE as u64);
    }
}
