//! Atomic transaction-id allocation in batches.
//!
//! [`XidGen`] hands out xids with a compare-and-swap over an [`AtomicU32`].
//! When the current batch is exhausted it reserves [`XID_BATCH_SIZE`] more ids
//! and persists the new high-water mark *before* any of them are handed out,
//! so a restart never reuses an id that might already be on disk.

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::error::MvccError;
use crate::watermark::WatermarkFile;
use crate::xid::TransactionId;

/// Number of transaction ids reserved at a time.
pub const XID_BATCH_SIZE: u32 = 64;

/// Lock-free (for the counter) transaction id allocator.
#[derive(Debug)]
pub struct XidGen {
    next: AtomicU32,
    end: AtomicU32,
    high_water: Mutex<WatermarkFile>,
}

impl XidGen {
    /// Creates an in-memory generator starting at `start`.
    ///
    /// Special ids are advanced to [`TransactionId::FIRST_NORMAL`].
    #[must_use]
    pub fn new(start: TransactionId) -> Self {
        let start = normalize(start.as_u32());
        Self {
            next: AtomicU32::new(start),
            end: AtomicU32::new(start),
            high_water: Mutex::new(WatermarkFile::in_memory(start)),
        }
    }

    /// Opens a generator whose reserved high-water mark is stored at `path`.
    ///
    /// A fresh file starts at `start`; an existing file resumes at the stored
    /// mark so reserved ids are never reused.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Corrupt`] when the watermark file is damaged and
    /// [`MvccError::Io`] when it cannot be read.
    pub fn open(path: impl AsRef<Path>, start: TransactionId) -> Result<Self, MvccError> {
        let watermark = WatermarkFile::open(path, 0)?;
        let stored = watermark.value();
        let base = if stored == 0 {
            normalize(start.as_u32())
        } else {
            normalize(stored.max(start.as_u32()))
        };
        Ok(Self {
            next: AtomicU32::new(base),
            end: AtomicU32::new(base),
            high_water: Mutex::new(watermark),
        })
    }

    /// Returns the next id that would be handed out.
    #[must_use]
    pub fn peek(&self) -> TransactionId {
        TransactionId::from_u32(self.next.load(Ordering::Acquire))
    }

    /// Returns the persisted high-water mark (the end of the last reservation).
    #[must_use]
    pub fn high_water(&self) -> u32 {
        crate::lock(&self.high_water).value()
    }

    /// Allocates the next transaction id.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError`] when a new batch cannot be persisted.
    pub fn next_xid(&self) -> Result<TransactionId, MvccError> {
        loop {
            let current = self.next.load(Ordering::Acquire);
            let end = self.end.load(Ordering::Acquire);
            if current < end {
                if self
                    .next
                    .compare_exchange_weak(
                        current,
                        current.wrapping_add(1),
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    if current < TransactionId::FIRST_NORMAL.as_u32() {
                        continue;
                    }
                    return Ok(TransactionId::from_u32(current));
                }
                continue;
            }
            self.reserve()?;
        }
    }

    fn reserve(&self) -> Result<(), MvccError> {
        let mut high_water = crate::lock(&self.high_water);
        if self.next.load(Ordering::Acquire) < self.end.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut base = normalize(self.end.load(Ordering::Acquire));
        if base == u32::MAX {
            base = TransactionId::FIRST_NORMAL.as_u32();
        }
        let end = base.saturating_add(XID_BATCH_SIZE);
        high_water.store(end)?;
        self.next.store(base, Ordering::Release);
        self.end.store(end, Ordering::Release);
        Ok(())
    }
}

fn normalize(raw: u32) -> u32 {
    if raw < TransactionId::FIRST_NORMAL.as_u32() {
        TransactionId::FIRST_NORMAL.as_u32()
    } else {
        raw
    }
}

#[cfg(test)]
mod tests {
    use super::{XID_BATCH_SIZE, XidGen};
    use crate::xid::TransactionId;
    use std::collections::BTreeSet;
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
    fn allocates_sequentially_and_reserves_batches() {
        let generator = XidGen::new(xid(100));
        assert_eq!(generator.peek(), xid(100));
        assert_eq!(generator.next_xid().unwrap(), xid(100));
        assert_eq!(generator.next_xid().unwrap(), xid(101));
        assert_eq!(generator.peek(), xid(102));
        assert_eq!(generator.high_water(), 100 + XID_BATCH_SIZE);
    }

    #[test]
    fn skips_special_ids() {
        let generator = XidGen::new(TransactionId::INVALID);
        assert_eq!(generator.next_xid().unwrap(), TransactionId::FIRST_NORMAL);
    }

    #[test]
    fn concurrent_allocation_is_unique_per_thread() {
        let generator = Arc::new(XidGen::new(xid(1000)));
        let threads = 8;
        let per_thread = 500;
        let mut joins = Vec::new();
        for _ in 0..threads {
            let generator = Arc::clone(&generator);
            joins.push(std::thread::spawn(move || {
                (0..per_thread)
                    .map(|_| generator.next_xid().unwrap())
                    .collect::<Vec<_>>()
            }));
        }
        let mut all = Vec::new();
        for join in joins {
            all.extend(join.join().unwrap());
        }
        assert_eq!(all.len(), threads * per_thread);
        let unique: BTreeSet<TransactionId> = all.into_iter().collect();
        assert_eq!(unique.len(), threads * per_thread);
    }

    #[test]
    fn high_water_survives_reopen() {
        let dir = TempDir::new("xidgen");
        let path = dir.path().join("xid_high_water");
        let last;
        {
            let generator = XidGen::open(&path, xid(100)).unwrap();
            last = generator.next_xid().unwrap();
            assert_eq!(generator.high_water(), 100 + XID_BATCH_SIZE);
        }
        let generator = XidGen::open(&path, xid(100)).unwrap();
        assert_eq!(generator.peek(), xid(100 + XID_BATCH_SIZE));
        let next = generator.next_xid().unwrap();
        assert!(last.is_older_than(next));
        assert_eq!(next, xid(100 + XID_BATCH_SIZE));
    }
}
