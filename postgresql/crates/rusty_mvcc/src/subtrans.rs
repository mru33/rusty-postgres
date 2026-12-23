//! `pg_subtrans`-style subtransaction parent lookup.
//!
//! Each transaction id has a 32-bit parent slot in an SLRU. Snapshots that
//! overflow their subxid list keep only top-level xids, and visibility then
//! resolves a subxid to its top-level parent transitively through this store.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Mutex;

use crate::error::MvccError;
use crate::slru::{DEFAULT_SLRU_SLOTS, SLRU_PAYLOAD_SIZE, SlruBuffer, SlruPage, SlruStats};
use crate::xid::TransactionId;

/// Parent slots per SLRU page.
pub const SUBTRANS_SLOTS_PER_PAGE: u32 = SLRU_PAYLOAD_SIZE as u32 / 4;

/// Maximum number of parent links a snapshot caches.
pub const SUBXID_CACHE_CAPACITY: usize = 64;

/// A bounded subxid-to-parent cache carried by a snapshot.
///
/// Recent subtransaction links are resolved here without touching the
/// subtransaction SLRU. Once [`SubxidCache::CAPACITY`] entries are stored the
/// cache is marked overflowed and further links stay in the SLRU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubxidCache {
    entries: BTreeMap<TransactionId, TransactionId>,
    capacity: usize,
    overflowed: bool,
}

impl SubxidCache {
    /// Entries stored by [`SubxidCache::new`].
    pub const CAPACITY: usize = SUBXID_CACHE_CAPACITY;

    /// Creates an empty cache with the default capacity.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(Self::CAPACITY)
    }

    /// Creates an empty cache with an explicit capacity.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            capacity,
            overflowed: false,
        }
    }

    /// Stores `child -> parent`.
    ///
    /// Returns `false` when the cache is full; the link then has to be read
    /// from the SLRU.
    pub fn insert(&mut self, child: TransactionId, parent: TransactionId) -> bool {
        if self.entries.contains_key(&child) {
            return true;
        }
        if self.entries.len() >= self.capacity {
            self.overflowed = true;
            return false;
        }
        self.entries.insert(child, parent);
        true
    }

    /// Returns the cached parent of `child`.
    #[must_use]
    pub fn get(&self, child: TransactionId) -> Option<TransactionId> {
        self.entries.get(&child).copied()
    }

    /// Returns the number of cached links.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no link is cached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the configured capacity.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns `true` when a link did not fit and lives only in the SLRU.
    #[must_use]
    pub fn overflowed(&self) -> bool {
        self.overflowed
    }

    /// Removes every link and the overflow marker.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.overflowed = false;
    }
}

impl Default for SubxidCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Stores child-to-parent transaction mappings.
///
/// Pages live in a bounded SLRU buffer pool; recent lookups are served from
/// the [`SubxidCache`] that snapshots carry.
#[derive(Debug)]
pub struct SubtransStore {
    buffer: Mutex<SlruBuffer<SlruPage>>,
}

impl SubtransStore {
    /// Creates an in-memory store.
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            buffer: Mutex::new(SlruBuffer::in_memory(DEFAULT_SLRU_SLOTS)),
        }
    }

    /// Opens (or creates) a file-backed store in `dir`.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError`] when the directory cannot be read or a segment is
    /// malformed.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, MvccError> {
        Ok(Self {
            buffer: Mutex::new(SlruBuffer::open(dir, DEFAULT_SLRU_SLOTS)?),
        })
    }

    /// Records that `child` has parent `parent`.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::InvalidXid`] when the slot is below the truncation
    /// floor.
    pub fn set_parent(&self, child: TransactionId, parent: TransactionId) -> Result<(), MvccError> {
        let page = child.as_u32() / SUBTRANS_SLOTS_PER_PAGE;
        let index = (child.as_u32() % SUBTRANS_SLOTS_PER_PAGE) as usize;
        let mut buffer = crate::lock(&self.buffer);
        if page < buffer.floor() {
            return Err(MvccError::InvalidXid(child));
        }
        let mut pin = buffer.pin(page)?;
        let start = index * 4;
        pin.as_mut_slice()[start..start + 4].copy_from_slice(&parent.as_u32().to_le_bytes());
        Ok(())
    }

    /// Returns the immediate parent of `child`, if one was recorded.
    #[must_use]
    pub fn parent(&self, child: TransactionId) -> Option<TransactionId> {
        let page = child.as_u32() / SUBTRANS_SLOTS_PER_PAGE;
        let index = (child.as_u32() % SUBTRANS_SLOTS_PER_PAGE) as usize;
        let mut buffer = crate::lock(&self.buffer);
        if page < buffer.floor() {
            return None;
        }
        let pin = buffer.pin_existing(page).ok().flatten()?;
        let start = index * 4;
        let bytes = pin.as_slice();
        let parent = u32::from_le_bytes([
            bytes[start],
            bytes[start + 1],
            bytes[start + 2],
            bytes[start + 3],
        ]);
        if parent == 0 {
            None
        } else {
            Some(TransactionId::from_u32(parent))
        }
    }

    /// Resolves `xid` to its top-level parent, following parents transitively.
    ///
    /// A cycle stops the walk and returns the last id, so this method never
    /// loops forever.
    #[must_use]
    pub fn top_parent(&self, xid: TransactionId) -> TransactionId {
        let mut current = xid;
        let mut seen = BTreeSet::new();
        while let Some(parent) = self.parent(current) {
            if !seen.insert(current) {
                break;
            }
            current = parent;
        }
        current
    }

    /// Like [`SubtransStore::top_parent`], but reports a cycle as corruption.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Corrupt`] when the parent links form a cycle.
    pub fn try_top_parent(&self, xid: TransactionId) -> Result<TransactionId, MvccError> {
        let mut current = xid;
        let mut seen = BTreeSet::new();
        while let Some(parent) = self.parent(current) {
            if !seen.insert(current) {
                return Err(MvccError::Corrupt(format!(
                    "cycle in subtransaction parents at {current}"
                )));
            }
            current = parent;
        }
        Ok(current)
    }

    /// Persists dirty pages.
    ///
    /// # Errors
    ///
    /// Returns any I/O error from the underlying SLRU.
    pub fn checkpoint(&self) -> Result<(), MvccError> {
        crate::lock(&self.buffer).checkpoint()
    }

    /// Drops state below `before` and returns the number of pages discarded.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Unsupported`] while a page is pinned and any I/O
    /// error from the underlying SLRU.
    pub fn truncate(&self, before: TransactionId) -> Result<u64, MvccError> {
        let keep_page = before.as_u32() / SUBTRANS_SLOTS_PER_PAGE;
        crate::lock(&self.buffer).truncate(keep_page)
    }

    /// Returns the first page still tracked.
    #[must_use]
    pub fn oldest_page(&self) -> u32 {
        crate::lock(&self.buffer).floor()
    }

    /// Returns the number of recorded parent links.
    ///
    /// This streams the stored pages through the buffer; it does not keep an
    /// in-memory entry per xid.
    #[must_use]
    pub fn len(&self) -> usize {
        let mut buffer = crate::lock(&self.buffer);
        let Ok(pages) = buffer.stored_pages() else {
            return 0;
        };
        let mut count = 0usize;
        for page in pages {
            if let Ok(Some(pin)) = buffer.pin_existing(page) {
                for chunk in pin.as_slice().chunks_exact(4) {
                    if u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) != 0 {
                        count += 1;
                    }
                }
            }
        }
        count
    }

    /// Returns `true` when no parent links are recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns buffer pool statistics.
    #[must_use]
    pub fn stats(&self) -> SlruStats {
        crate::lock(&self.buffer).stats()
    }
}

#[cfg(test)]
mod tests {
    use super::SubtransStore;
    use crate::error::MvccError;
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
    fn subxid_cache_stores_parent_links() {
        let mut cache = super::SubxidCache::new();
        assert!(cache.is_empty());
        assert!(cache.insert(xid(10), xid(5)));
        assert!(cache.insert(xid(11), xid(10)));
        assert_eq!(cache.get(xid(10)), Some(xid(5)));
        assert_eq!(cache.get(xid(11)), Some(xid(10)));
        assert_eq!(cache.get(xid(12)), None);
        assert_eq!(cache.len(), 2);
        assert!(!cache.overflowed());
        assert_eq!(cache.capacity(), super::SubxidCache::CAPACITY);
    }

    #[test]
    fn subxid_cache_overflows_to_the_slru() {
        let mut cache = super::SubxidCache::with_capacity(2);
        assert!(cache.insert(xid(10), xid(5)));
        assert!(cache.insert(xid(11), xid(5)));
        assert!(!cache.insert(xid(12), xid(5)));
        assert!(cache.overflowed());
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(xid(12)), None);
        cache.clear();
        assert!(cache.is_empty());
        assert!(!cache.overflowed());
    }

    #[test]
    fn many_links_survive_buffer_eviction() {
        let store = SubtransStore::in_memory();
        let mut expected = Vec::new();
        for page in 0..40u32 {
            let child = xid(page * super::SUBTRANS_SLOTS_PER_PAGE + 1);
            let parent = xid(page * super::SUBTRANS_SLOTS_PER_PAGE + 2);
            store.set_parent(child, parent).unwrap();
            expected.push((child, parent));
        }
        for (child, parent) in expected {
            assert_eq!(store.parent(child), Some(parent));
        }
        assert!(store.stats().evictions > 0);
    }

    #[test]
    fn concurrent_parent_reads() {
        let store = Arc::new(SubtransStore::in_memory());
        for index in 1..500u32 {
            store.set_parent(xid(index + 1), xid(index)).unwrap();
        }
        let mut joins = Vec::new();
        for _ in 0..8 {
            let store = Arc::clone(&store);
            joins.push(std::thread::spawn(move || {
                for _ in 0..100 {
                    assert_eq!(store.top_parent(xid(500)), xid(1));
                    assert_eq!(store.parent(xid(500)), Some(xid(499)));
                    assert_eq!(store.try_top_parent(xid(400)).unwrap(), xid(1));
                }
            }));
        }
        for join in joins {
            join.join().unwrap();
        }
    }

    #[test]
    fn records_and_reads_immediate_parents() {
        let store = SubtransStore::in_memory();
        assert!(store.is_empty());
        store.set_parent(xid(10), xid(5)).unwrap();
        store.set_parent(xid(11), xid(10)).unwrap();
        assert_eq!(store.parent(xid(10)), Some(xid(5)));
        assert_eq!(store.parent(xid(11)), Some(xid(10)));
        assert_eq!(store.parent(xid(12)), None);
        assert_eq!(store.len(), 2);
    }

    #[test]
    fn resolves_top_parent_transitively() {
        let store = SubtransStore::in_memory();
        store.set_parent(xid(10), xid(5)).unwrap();
        store.set_parent(xid(11), xid(10)).unwrap();
        store.set_parent(xid(12), xid(11)).unwrap();
        assert_eq!(store.top_parent(xid(12)), xid(5));
        assert_eq!(store.top_parent(xid(10)), xid(5));
        assert_eq!(store.top_parent(xid(5)), xid(5));
        assert_eq!(store.try_top_parent(xid(12)).unwrap(), xid(5));
    }

    #[test]
    fn cycle_is_reported() {
        let store = SubtransStore::in_memory();
        store.set_parent(xid(10), xid(11)).unwrap();
        store.set_parent(xid(11), xid(10)).unwrap();
        assert!(matches!(
            store.try_top_parent(xid(10)),
            Err(MvccError::Corrupt(_))
        ));
        // The infallible walk terminates too.
        let top = store.top_parent(xid(10));
        assert!(top == xid(10) || top == xid(11));
    }

    #[test]
    fn persistence_across_reopen() {
        let dir = TempDir::new("subtrans_reopen");
        {
            let store = SubtransStore::open(dir.path()).unwrap();
            store.set_parent(xid(10), xid(5)).unwrap();
            store.set_parent(xid(100_000), xid(10)).unwrap();
            store.checkpoint().unwrap();
        }
        let store = SubtransStore::open(dir.path()).unwrap();
        assert_eq!(store.parent(xid(10)), Some(xid(5)));
        assert_eq!(store.parent(xid(100_000)), Some(xid(10)));
        assert_eq!(store.top_parent(xid(100_000)), xid(5));
    }

    #[test]
    fn truncate_forgets_old_links() {
        let store = SubtransStore::in_memory();
        store.set_parent(xid(10), xid(5)).unwrap();
        store
            .set_parent(xid(super::SUBTRANS_SLOTS_PER_PAGE + 10), xid(5))
            .unwrap();
        let dropped = store.truncate(xid(super::SUBTRANS_SLOTS_PER_PAGE)).unwrap();
        assert_eq!(dropped, 1);
        assert_eq!(store.parent(xid(10)), None);
        assert_eq!(
            store.parent(xid(super::SUBTRANS_SLOTS_PER_PAGE + 10)),
            Some(xid(5))
        );
    }
}
