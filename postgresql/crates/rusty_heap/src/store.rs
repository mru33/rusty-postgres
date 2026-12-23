//! Page access over relation files and the shared buffer pool.
//!
//! [`PageStore`] is the thin layer the heap uses to read and write blocks. It
//! keeps a [`BufferPool`] in front of a [`RelationFile`] and adds a per-block
//! content latch for read-modify-write cycles.
//!
//! # Lock order
//!
//! A mutating operation first pins its buffer (the buffer latch), then takes
//! the block's content latch, and only then touches the relation file. The FSM,
//! visibility map, toast and WAL mutexes are leaves: they are never held while
//! waiting for a page latch. No latch is held across a caller callback.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use rusty_storage::{BufferId, BufferPool, BufferStats, BufferTag, Page, RelationFile};

use crate::error::HeapError;

/// Default number of buffers in a [`PageStore`].
pub const DEFAULT_BUFFERS: usize = 1024;

/// Returns the path of a relation fork: `base` with `suffix` appended.
///
/// This matches the segment-file convention of [`RelationFile`]: main fork
/// `base`, free space map `base.fsm`, visibility map `base.vm`, toast
/// `base.toast`.
#[must_use]
pub fn fork_path(base: &Path, suffix: &str) -> PathBuf {
    let mut name = base.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A buffered relation file with per-block content latches.
pub struct PageStore {
    relation: Mutex<RelationFile>,
    pool: BufferPool,
    rel_id: u32,
    latches: Mutex<HashMap<u32, Arc<Mutex<()>>>>,
    append_latch: Mutex<()>,
}

impl std::fmt::Debug for PageStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageStore")
            .field("rel_id", &self.rel_id)
            .field("capacity", &self.pool.capacity())
            .finish_non_exhaustive()
    }
}

/// Unpins a buffer when it goes out of scope.
struct PinGuard<'a> {
    pool: &'a BufferPool,
    id: BufferId,
}

impl Drop for PinGuard<'_> {
    fn drop(&mut self) {
        let _ = self.pool.unpin(self.id);
    }
}

impl PageStore {
    /// Creates (or truncates) a relation and a pool of [`DEFAULT_BUFFERS`]
    /// buffers.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when the relation cannot be created.
    pub fn create(path: impl AsRef<Path>) -> Result<Self, HeapError> {
        Ok(Self::from_relation(RelationFile::create(path)?))
    }

    /// Opens an existing relation.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when the relation cannot be opened.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, HeapError> {
        Ok(Self::from_relation(RelationFile::open(path)?))
    }

    fn from_relation(relation: RelationFile) -> Self {
        Self {
            relation: Mutex::new(relation),
            pool: BufferPool::new(DEFAULT_BUFFERS),
            rel_id: 0,
            latches: Mutex::new(HashMap::new()),
            append_latch: Mutex::new(()),
        }
    }

    /// Number of blocks in the relation.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when a segment cannot be inspected.
    pub fn nblocks(&self) -> Result<u64, HeapError> {
        Ok(lock(&self.relation).nblocks()?)
    }

    /// Reads one block through the buffer pool.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when the block is past the end of the
    /// relation, the read fails or every buffer is pinned.
    pub fn read(&self, block: u32) -> Result<Page, HeapError> {
        let relation = &self.relation;
        let tag = BufferTag::new(self.rel_id, block);
        let id = self.pool.read(tag, move |tag| {
            let mut relation = lock(relation);
            let mut page = Page::new();
            relation.read_block(tag.block, &mut page)?;
            Ok(page)
        })?;
        let pin = PinGuard {
            pool: &self.pool,
            id,
        };
        let page = self.pool.page(pin.id)?;
        Ok(page)
    }

    /// Writes one block through the buffer pool and through to the relation
    /// file.
    ///
    /// This is the low-level write. Read-modify-write cycles should use
    /// [`modify`](Self::modify) so they hold the block's content latch.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when the write fails or no buffer is
    /// available.
    pub fn write(&self, block: u32, page: &Page) -> Result<(), HeapError> {
        let tag = BufferTag::new(self.rel_id, block);
        let id = self.pool.write(tag, page.clone())?;
        self.pool.unpin(id)?;
        let relation = &self.relation;
        self.pool
            .flush_one(tag, |tag, page| lock(relation).write_block(tag.block, page))?;
        Ok(())
    }

    /// Reads a block, applies `f`, and writes it back while holding the
    /// block's content latch.
    ///
    /// The buffer is pinned before the content latch is taken, so the lock
    /// order is always buffer pin, then page content. `f` runs with both held
    /// and must not call back into the heap.
    ///
    /// # Errors
    ///
    /// Returns whatever `f` returns, or [`HeapError::Storage`] when the page
    /// cannot be read or written.
    pub fn modify<R>(
        &self,
        block: u32,
        f: impl FnOnce(&mut Page) -> Result<R, HeapError>,
    ) -> Result<R, HeapError> {
        let tag = BufferTag::new(self.rel_id, block);
        let relation = &self.relation;
        let id = self.pool.read(tag, move |tag| {
            let mut relation = lock(relation);
            let mut page = Page::new();
            relation.read_block(tag.block, &mut page)?;
            Ok(page)
        })?;
        let pin = PinGuard {
            pool: &self.pool,
            id,
        };
        let latch = self.block_latch(block);
        let guard = latch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut page = self.pool.page(pin.id)?;
        let value = f(&mut page)?;
        let write_id = self.pool.write(tag, page)?;
        self.pool.unpin(write_id)?;
        self.pool
            .flush_one(tag, |tag, page| lock(relation).write_block(tag.block, page))?;
        drop(guard);
        Ok(value)
    }

    /// Appends `page` as a new block and returns its block number.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::TooLarge`] when the relation exceeds `u32::MAX`
    /// blocks and [`HeapError::Storage`] when the extension or write fails.
    pub fn append(&self, page: &Page) -> Result<u32, HeapError> {
        let _append = lock(&self.append_latch);
        let block = {
            let mut relation = lock(&self.relation);
            let block = u32::try_from(relation.nblocks()?).map_err(|_| HeapError::TooLarge)?;
            relation.extend(1)?;
            block
        };
        self.write(block, page)?;
        Ok(block)
    }

    /// Flushes every dirty buffer through the relation file.
    ///
    /// Writes are already write-through, so this normally reports zero; it
    /// exists for callers that use the pool directly and for shutdown.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when a queued page cannot be written.
    pub fn flush(&self) -> Result<usize, HeapError> {
        let relation = &self.relation;
        Ok(self
            .pool
            .flush(|tag, page| lock(relation).write_block(tag.block, page))?)
    }

    /// Returns a snapshot of the buffer pool counters.
    #[must_use]
    pub fn pool_stats(&self) -> BufferStats {
        self.pool.stats()
    }

    fn block_latch(&self, block: u32) -> Arc<Mutex<()>> {
        let mut latches = lock(&self.latches);
        Arc::clone(
            latches
                .entry(block)
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{PageStore, fork_path};
    use crate::test_support::TempDir;
    use rusty_storage::Page;
    use std::path::Path;

    #[test]
    fn fork_paths_append_the_suffix() {
        assert_eq!(
            fork_path(Path::new("base/123"), ".fsm"),
            Path::new("base/123.fsm")
        );
        assert_eq!(
            fork_path(Path::new("base/123"), ".toast"),
            Path::new("base/123.toast")
        );
    }

    #[test]
    fn append_read_and_reopen_roundtrip() {
        let dir = TempDir::new("store_roundtrip");
        let path = dir.join("rel");
        let mut page = Page::new();
        page.init();
        page.set_lsn(1234);
        {
            let store = PageStore::create(&path).unwrap();
            assert_eq!(store.nblocks().unwrap(), 0);
            let block = store.append(&page).unwrap();
            assert_eq!(block, 0);
            assert_eq!(store.nblocks().unwrap(), 1);
            assert_eq!(store.read(0).unwrap().lsn(), 1234);
            assert_eq!(store.flush().unwrap(), 0, "writes are write-through");
        }
        let store = PageStore::open(&path).unwrap();
        assert_eq!(store.read(0).unwrap().lsn(), 1234);
    }

    #[test]
    fn reading_past_the_end_is_a_storage_error() {
        let dir = TempDir::new("store_eof");
        let store = PageStore::create(dir.join("rel")).unwrap();
        assert!(matches!(
            store.read(0),
            Err(crate::error::HeapError::Storage(_))
        ));
    }

    #[test]
    fn modify_serialises_read_modify_write() {
        let dir = TempDir::new("store_modify");
        let store = PageStore::create(dir.join("rel")).unwrap();
        let mut page = Page::new();
        page.init();
        store.append(&page).unwrap();
        store
            .modify(0, |page| {
                page.insert_item(b"first")?;
                Ok(())
            })
            .unwrap();
        store
            .modify(0, |page| {
                page.insert_item(b"second")?;
                Ok(())
            })
            .unwrap();
        let page = store.read(0).unwrap();
        assert_eq!(page.item_count(), 2);
        assert_eq!(page.get_item(0).unwrap(), b"first");
        assert_eq!(page.get_item(1).unwrap(), b"second");
    }
}
