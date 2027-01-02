//! Relation-file access for the index.
//!
//! [`Store`] wraps a [`RelationFile`] and owns the block allocator. Every page
//! read is validated (structural header checks plus a checksum), and every
//! write refreshes the page checksum, so a torn or tampered page is always
//! reported instead of being interpreted.
//!
//! A short-lived write-back cache can be opened with [`Store::begin_batch`]:
//! while it is active, reads are served from memory and writes are held until
//! [`Store::end_batch`] flushes them. The cache only ever spans a single
//! synchronous batch call (which always flushes before returning), so no other
//! reader of the relation file can observe stale pages.

use std::collections::HashMap;
use std::path::Path;

use rusty_storage::{Page, RelationFile};

use crate::IndexError;

/// A block-addressed page store backed by a relation file.
pub(crate) struct Store {
    pub(crate) file: RelationFile,
    pub(crate) next_block: u32,
    /// Pages rewritten during an active batch, held until [`Store::end_batch`].
    batch: Option<HashMap<u32, Page>>,
}

impl Store {
    /// Creates (or truncates) a store at `path`.
    pub(crate) fn create(path: impl AsRef<Path>) -> Result<Self, IndexError> {
        Ok(Self {
            file: RelationFile::create(path)?,
            next_block: 0,
            batch: None,
        })
    }

    /// Opens an existing store at `path`.
    pub(crate) fn open(path: impl AsRef<Path>) -> Result<Self, IndexError> {
        let file = RelationFile::open(path)?;
        let blocks = file.nblocks()?;
        if blocks == 0 {
            return Err(IndexError::Corrupt("index relation is empty".into()));
        }
        let next_block = u32::try_from(blocks)
            .map_err(|_| IndexError::Corrupt("index relation is too large".into()))?;
        Ok(Self {
            file,
            next_block,
            batch: None,
        })
    }

    /// Opens the write-back cache for one batch of operations.
    ///
    /// While open, [`Store::read`] serves pages from the cache and
    /// [`Store::write`] holds them in memory; [`Store::end_batch`] must be
    /// called to flush. Must not be called while another batch is active.
    pub(crate) fn begin_batch(&mut self) {
        debug_assert!(
            self.batch.is_none(),
            "begin_batch called while a batch is already open"
        );
        self.batch = Some(HashMap::new());
    }

    /// Closes the batch cache, writing every held page to the relation file.
    ///
    /// A missing cache (no open batch) is a no-op. Checksums are refreshed
    /// here, once per page, instead of once per write.
    pub(crate) fn end_batch(&mut self) -> Result<(), IndexError> {
        let Some(batch) = self.batch.take() else {
            return Ok(());
        };
        for (block, mut page) in batch {
            page.update_checksum();
            self.file.write_block(block, &page)?;
        }
        Ok(())
    }

    /// Returns the number of blocks currently in the relation.
    pub(crate) fn nblocks(&self) -> u32 {
        self.next_block
    }

    /// Appends one block and returns its block number.
    pub(crate) fn alloc(&mut self) -> Result<u32, IndexError> {
        let block = self.next_block;
        self.file.extend(1)?;
        self.next_block = block
            .checked_add(1)
            .ok_or_else(|| IndexError::Corrupt("block number overflow".into()))?;
        Ok(block)
    }

    /// Reads and validates the page at `block`.
    ///
    /// While a batch is open, a cached copy is returned without re-validating:
    /// it was either validated on its way into the cache or produced by this
    /// process's own page-building code.
    pub(crate) fn read(&mut self, block: u32) -> Result<Page, IndexError> {
        if block >= self.next_block {
            return Err(IndexError::Corrupt(format!(
                "block {block} is outside the {}-block relation",
                self.next_block
            )));
        }
        if let Some(batch) = &self.batch {
            if let Some(page) = batch.get(&block) {
                return Ok(page.clone());
            }
        }
        let mut page = Page::new();
        self.file.read_block(block, &mut page)?;
        page.validate()
            .map_err(|err| IndexError::Corrupt(format!("block {block}: {err}")))?;
        if !page.verify_checksum() {
            return Err(IndexError::Corrupt(format!(
                "block {block}: page checksum mismatch"
            )));
        }
        Ok(page)
    }

    /// Checksums and writes `page` to `block`.
    ///
    /// While a batch is open the page is only held in memory; the checksum is
    /// applied by [`Store::end_batch`] when the page reaches the file.
    pub(crate) fn write(&mut self, block: u32, page: &mut Page) -> Result<(), IndexError> {
        if block >= self.next_block {
            return Err(IndexError::Corrupt(format!(
                "cannot write block {block} outside the {}-block relation",
                self.next_block
            )));
        }
        if let Some(batch) = &mut self.batch {
            batch.insert(block, page.clone());
            return Ok(());
        }
        page.update_checksum();
        self.file.write_block(block, page)?;
        Ok(())
    }

    /// Truncates the relation to exactly `blocks` blocks.
    pub(crate) fn truncate(&mut self, blocks: u32) -> Result<(), IndexError> {
        self.file.extend_to(u64::from(blocks))?;
        self.next_block = blocks;
        Ok(())
    }

    /// Extends the relation so `block` exists.
    pub(crate) fn ensure_block(&mut self, block: u32) -> Result<(), IndexError> {
        if block < self.next_block {
            return Ok(());
        }
        let needed = block
            .checked_add(1)
            .ok_or_else(|| IndexError::Corrupt("block number overflow".into()))?;
        self.file.extend_to(u64::from(needed))?;
        self.next_block = needed;
        Ok(())
    }
}
