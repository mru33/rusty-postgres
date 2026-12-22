//! Page access over relation files and the shared buffer pool.
//!
//! [`PageStore`] is the thin layer the heap uses to read and write blocks. It
//! keeps a [`BufferPool`] in front of a [`RelationFile`]: reads go through the
//! pool (loading on a miss), and writes update the pool and then write the page
//! through to the relation file, so a completed mutation is already durable in
//! the file and never lingers as a dirty buffer.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use rusty_storage::{BufferPool, BufferStats, BufferTag, Page, RelationFile};

use crate::error::HeapError;

/// Default number of buffers in a [`PageStore`].
pub const DEFAULT_BUFFERS: usize = 64;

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

/// A buffered relation file.
pub struct PageStore {
    relation: RefCell<RelationFile>,
    pool: BufferPool,
    rel_id: u32,
}

impl std::fmt::Debug for PageStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageStore")
            .field("rel_id", &self.rel_id)
            .field("capacity", &self.pool.capacity())
            .finish_non_exhaustive()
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
            relation: RefCell::new(relation),
            pool: BufferPool::new(DEFAULT_BUFFERS),
            rel_id: 0,
        }
    }

    /// Number of blocks in the relation.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when a segment cannot be inspected.
    pub fn nblocks(&self) -> Result<u64, HeapError> {
        Ok(self.relation.borrow().nblocks()?)
    }

    /// Reads one block through the buffer pool.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when the block is past the end of the
    /// relation or the read fails, and [`HeapError::Storage`] with
    /// `OutOfBuffers` when every buffer is pinned.
    pub fn read(&self, block: u32) -> Result<Page, HeapError> {
        let relation = &self.relation;
        let tag = BufferTag::new(self.rel_id, block);
        let id = self.pool.read(tag, move |tag| {
            let mut relation = relation.borrow_mut();
            let mut page = Page::new();
            relation.read_block(tag.block, &mut page)?;
            Ok(page)
        })?;
        let page = self.pool.page(id)?;
        self.pool.unpin(id)?;
        Ok(page)
    }

    /// Writes one block through the buffer pool and through to the relation
    /// file.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when the write fails or no buffer is
    /// available.
    pub fn write(&mut self, block: u32, page: &Page) -> Result<(), HeapError> {
        let tag = BufferTag::new(self.rel_id, block);
        let id = self.pool.write(tag, page.clone())?;
        self.pool.unpin(id)?;
        let relation = &self.relation;
        self.pool.flush_one(tag, |tag, page| {
            relation.borrow_mut().write_block(tag.block, page)
        })?;
        Ok(())
    }

    /// Appends `page` as a new block and returns its block number.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::TooLarge`] when the relation exceeds `u32::MAX`
    /// blocks and [`HeapError::Storage`] when the extension or write fails.
    pub fn append(&mut self, page: &Page) -> Result<u32, HeapError> {
        let block =
            u32::try_from(self.relation.borrow().nblocks()?).map_err(|_| HeapError::TooLarge)?;
        self.relation.borrow_mut().extend(1)?;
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
            .flush(|tag, page| relation.borrow_mut().write_block(tag.block, page))?)
    }

    /// Returns a snapshot of the buffer pool counters.
    #[must_use]
    pub fn pool_stats(&self) -> BufferStats {
        self.pool.stats()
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
            let mut store = PageStore::create(&path).unwrap();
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
}
