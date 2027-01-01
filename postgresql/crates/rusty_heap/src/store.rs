//! Page access over relation files and the shared buffer pool.
//!
//! [`PageStore`] is the thin layer the heap uses to read and write blocks. It
//! keeps a [`BufferPool`] in front of a [`RelationFile`] and adds a per-block
//! content latch for read-modify-write cycles.
//!
//! # Lock order
//!
//! A page operation takes the block's content latch first, then pins its
//! buffer, then touches the relation file. The FSM, visibility map, toast and
//! WAL mutexes are leaves: they are never held while waiting for a page latch.
//! No latch is held across a caller callback.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use rusty_storage::{
    BufferId, BufferPool, BufferStats, BufferTag, PAGE_SIZE, Page, PrefetchStats, RelationFile,
    StorageError, crc32c,
};

use crate::error::HeapError;
use crate::toast::Compression;

/// Default number of buffers in a [`PageStore`].
///
/// Each relation owns its own pool (a heap table has both a main and a toast
/// store), so this is kept modest: 64 pages is 512 KiB per store, and pages
/// beyond the pool are evicted to the relation file and served by the OS page
/// cache. A large per-relation pool multiplies memory by the number of open
/// relations.
pub const DEFAULT_BUFFERS: usize = 64;

/// Magic number at the start of a compressed heap page (`b"RCHP"`).
pub const COMPRESSED_PAGE_MAGIC: u32 = 0x5048_4352;
/// Size of the compressed-page header in bytes.
pub const COMPRESSED_PAGE_HEADER_SIZE: usize = 16;

const COMPRESSION_TAG_OFFSET: usize = 4;
const UNCOMPRESSED_LENGTH_OFFSET: usize = 6;
const UNCOMPRESSED_CHECKSUM_OFFSET: usize = 8;
const COMPRESSED_LENGTH_OFFSET: usize = 12;

/// Page compression applied when a heap block is written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PageCompression {
    /// Store pages verbatim.
    #[default]
    None,
    /// Compress pages with LZ4 when the result is smaller.
    Lz4,
}

impl PageCompression {
    /// Returns the one-byte tag stored in a compressed-page header.
    #[must_use]
    pub const fn tag(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Lz4 => 1,
        }
    }

    /// Decodes a compression tag.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Corrupt`] for an unknown tag.
    pub fn from_tag(tag: u8) -> Result<Self, HeapError> {
        match tag {
            0 => Ok(Self::None),
            1 => Ok(Self::Lz4),
            other => Err(HeapError::Corrupt(format!(
                "unknown page compression tag {other}"
            ))),
        }
    }
}

fn physical_page(page: &Page, compression: PageCompression) -> Result<Page, HeapError> {
    if compression == PageCompression::None {
        return Ok(page.clone());
    }
    let compressed = Compression::Lz4.compress(page.as_bytes())?;
    if COMPRESSED_PAGE_HEADER_SIZE + compressed.len() >= PAGE_SIZE {
        return Ok(page.clone());
    }
    let mut stored = Page::new();
    let bytes = stored.as_bytes_mut();
    bytes[0..4].copy_from_slice(&COMPRESSED_PAGE_MAGIC.to_le_bytes());
    bytes[COMPRESSION_TAG_OFFSET] = compression.tag();
    bytes[5] = 0;
    bytes[UNCOMPRESSED_LENGTH_OFFSET..UNCOMPRESSED_LENGTH_OFFSET + 2]
        .copy_from_slice(&(PAGE_SIZE as u16).to_le_bytes());
    bytes[UNCOMPRESSED_CHECKSUM_OFFSET..UNCOMPRESSED_CHECKSUM_OFFSET + 4]
        .copy_from_slice(&crc32c(page.as_bytes()).to_le_bytes());
    bytes[COMPRESSED_LENGTH_OFFSET..COMPRESSED_LENGTH_OFFSET + 4].copy_from_slice(
        &u32::try_from(compressed.len())
            .unwrap_or(u32::MAX)
            .to_le_bytes(),
    );
    bytes[COMPRESSED_PAGE_HEADER_SIZE..COMPRESSED_PAGE_HEADER_SIZE + compressed.len()]
        .copy_from_slice(&compressed);
    Ok(stored)
}

fn logical_page(stored: &Page) -> Result<Page, HeapError> {
    let bytes = stored.as_bytes();
    let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if magic != COMPRESSED_PAGE_MAGIC {
        return Ok(stored.clone());
    }
    let compression = PageCompression::from_tag(bytes[COMPRESSION_TAG_OFFSET])?;
    if compression == PageCompression::None {
        return Err(HeapError::Corrupt(
            "compressed page header uses the uncompressed tag".into(),
        ));
    }
    let uncompressed_len = usize::from(u16::from_le_bytes([
        bytes[UNCOMPRESSED_LENGTH_OFFSET],
        bytes[UNCOMPRESSED_LENGTH_OFFSET + 1],
    ]));
    if uncompressed_len != PAGE_SIZE {
        return Err(HeapError::Corrupt(format!(
            "compressed page claims {uncompressed_len} uncompressed bytes"
        )));
    }
    let checksum = u32::from_le_bytes([
        bytes[UNCOMPRESSED_CHECKSUM_OFFSET],
        bytes[UNCOMPRESSED_CHECKSUM_OFFSET + 1],
        bytes[UNCOMPRESSED_CHECKSUM_OFFSET + 2],
        bytes[UNCOMPRESSED_CHECKSUM_OFFSET + 3],
    ]);
    let compressed_len = u32::from_le_bytes([
        bytes[COMPRESSED_LENGTH_OFFSET],
        bytes[COMPRESSED_LENGTH_OFFSET + 1],
        bytes[COMPRESSED_LENGTH_OFFSET + 2],
        bytes[COMPRESSED_LENGTH_OFFSET + 3],
    ]);
    let compressed_len = usize::try_from(compressed_len).map_err(|_| HeapError::TooLarge)?;
    let end = COMPRESSED_PAGE_HEADER_SIZE
        .checked_add(compressed_len)
        .ok_or(HeapError::TooLarge)?;
    if end > PAGE_SIZE {
        return Err(HeapError::Corrupt(
            "compressed page payload runs past the block".into(),
        ));
    }
    let decompressed = Compression::Lz4.decompress(&bytes[COMPRESSED_PAGE_HEADER_SIZE..end])?;
    if decompressed.len() != uncompressed_len {
        return Err(HeapError::Corrupt(format!(
            "decompressed page has {} bytes, expected {uncompressed_len}",
            decompressed.len()
        )));
    }
    if crc32c(&decompressed) != checksum {
        return Err(HeapError::Corrupt(
            "compressed page checksum does not match its contents".into(),
        ));
    }
    Ok(Page::from_bytes(&decompressed)?)
}

fn stored_page_len(stored: &Page) -> usize {
    let bytes = stored.as_bytes();
    let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if magic != COMPRESSED_PAGE_MAGIC {
        return PAGE_SIZE;
    }
    let compressed_len = u32::from_le_bytes([
        bytes[COMPRESSED_LENGTH_OFFSET],
        bytes[COMPRESSED_LENGTH_OFFSET + 1],
        bytes[COMPRESSED_LENGTH_OFFSET + 2],
        bytes[COMPRESSED_LENGTH_OFFSET + 3],
    ]);
    match usize::try_from(compressed_len) {
        Ok(len) if COMPRESSED_PAGE_HEADER_SIZE + len <= PAGE_SIZE => {
            COMPRESSED_PAGE_HEADER_SIZE + len
        }
        _ => PAGE_SIZE,
    }
}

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
    compression: Mutex<PageCompression>,
    prefetch_latch: Mutex<()>,
    pins: AtomicUsize,
    max_pins: AtomicUsize,
}

impl std::fmt::Debug for PageStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageStore")
            .field("rel_id", &self.rel_id)
            .field("capacity", &self.pool.capacity())
            .field("compression", &*lock(&self.compression))
            .finish_non_exhaustive()
    }
}

/// Unpins a buffer when it goes out of scope and tracks pin high-water marks.
struct PinGuard<'a> {
    store: &'a PageStore,
    id: BufferId,
}

impl<'a> PinGuard<'a> {
    fn new(store: &'a PageStore, id: BufferId) -> Self {
        let pins = store.pins.fetch_add(1, Ordering::SeqCst) + 1;
        store.max_pins.fetch_max(pins, Ordering::SeqCst);
        Self { store, id }
    }
}

impl Drop for PinGuard<'_> {
    fn drop(&mut self) {
        let _ = self.store.pool.unpin(self.id);
        self.store.pins.fetch_sub(1, Ordering::SeqCst);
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
            compression: Mutex::new(PageCompression::None),
            prefetch_latch: Mutex::new(()),
            pins: AtomicUsize::new(0),
            max_pins: AtomicUsize::new(0),
        }
    }

    /// Returns the page compression used for writes.
    #[must_use]
    pub fn compression(&self) -> PageCompression {
        *lock(&self.compression)
    }

    /// Changes the page compression used for subsequent writes.
    ///
    /// Existing compressed blocks stay readable regardless of the setting.
    pub fn set_compression(&self, compression: PageCompression) {
        *lock(&self.compression) = compression;
    }

    /// Number of blocks in the relation.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when a segment cannot be inspected.
    pub fn nblocks(&self) -> Result<u64, HeapError> {
        Ok(lock(&self.relation).nblocks()?)
    }

    /// Returns the relation's base path.
    #[must_use]
    pub fn path(&self) -> std::path::PathBuf {
        lock(&self.relation).path().to_path_buf()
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
        self.pool
            .read_page(tag, move |tag| {
                let mut relation = lock(relation);
                let mut page = Page::new();
                relation.read_block(tag.block, &mut page)?;
                logical_page(&page).map_err(|err| StorageError::Corrupt(err.to_string()))
            })
            .map_err(HeapError::from)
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
        let compression = self.compression();
        self.pool.flush_one(tag, |tag, page| {
            let stored = physical_page(page, compression)
                .map_err(|err| StorageError::Corrupt(err.to_string()))?;
            lock(relation).write_block(tag.block, &stored)
        })?;
        Ok(())
    }

    /// Returns how many bytes `block` occupies in the relation file.
    ///
    /// A compressed page reports its header plus compressed payload; an
    /// uncompressed page reports the full block size.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when the block cannot be read.
    pub fn stored_size(&self, block: u32) -> Result<usize, HeapError> {
        let mut relation = lock(&self.relation);
        let mut stored = Page::new();
        relation.read_block(block, &mut stored)?;
        Ok(stored_page_len(&stored))
    }

    /// Reads `block` and prefetches up to `depth` following blocks.
    ///
    /// Returns the page and the number of prefetch hits observed by the
    /// buffer pool. At most one explicit pin is held at a time and the pool
    /// releases each prefetched page before loading the next.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when the page or a prefetched page
    /// cannot be read.
    pub fn read_prefetched(&self, block: u32, depth: usize) -> Result<(Page, u64), HeapError> {
        let _guard = lock(&self.prefetch_latch);
        let remaining = self.nblocks()?.saturating_sub(u64::from(block) + 1);
        let effective = usize::try_from(remaining.min(u64::try_from(depth).unwrap_or(u64::MAX)))
            .unwrap_or(usize::MAX);
        if effective == 0 {
            return Ok((self.read(block)?, 0));
        }
        let previous = self.pool.prefetch_depth();
        self.pool.set_prefetch_depth(effective);
        let page = match self.read(block) {
            Ok(page) => page,
            Err(err) => {
                self.pool.set_prefetch_depth(previous);
                return Err(err);
            }
        };
        let before = self.pool.prefetch_stats();
        let relation = &self.relation;
        let loaded = self.pool.read_ahead(|tag| {
            let mut relation = lock(relation);
            let mut page = Page::new();
            relation.read_block(tag.block, &mut page)?;
            logical_page(&page).map_err(|err| StorageError::Corrupt(err.to_string()))
        });
        self.pool.set_prefetch_depth(previous);
        loaded?;
        let after = self.pool.prefetch_stats();
        Ok((page, after.hits.saturating_sub(before.hits)))
    }

    /// Returns the buffer pool's prefetch counters.
    #[must_use]
    pub fn prefetch_stats(&self) -> PrefetchStats {
        self.pool.prefetch_stats()
    }

    /// Returns the number of explicit buffer pins currently held by this
    /// store.
    #[must_use]
    pub fn current_pins(&self) -> usize {
        self.pins.load(Ordering::SeqCst)
    }

    /// Returns the highest number of explicit pins observed.
    #[must_use]
    pub fn max_pins(&self) -> usize {
        self.max_pins.load(Ordering::SeqCst)
    }

    /// Resets the pin high-water mark to the current pin count.
    pub fn reset_max_pins(&self) {
        self.max_pins.store(self.current_pins(), Ordering::SeqCst);
    }

    /// Reads a block, applies `f`, and writes it back while holding the
    /// block's content latch.
    ///
    /// The block's content latch is taken before its buffer is pinned, so the
    /// lock order is always page content, then buffer pool, then relation
    /// file. `f` runs with the content latch held and must not call back into
    /// the heap.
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
        let latch = self.block_latch(block);
        let guard = latch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let tag = BufferTag::new(self.rel_id, block);
        let relation = &self.relation;
        let id = self.pool.read(tag, move |tag| {
            let mut relation = lock(relation);
            let mut page = Page::new();
            relation.read_block(tag.block, &mut page)?;
            logical_page(&page).map_err(|err| StorageError::Corrupt(err.to_string()))
        })?;
        let pin = PinGuard::new(self, id);
        let mut page = self.pool.page(pin.id)?;
        let value = f(&mut page)?;
        let write_id = self.pool.write(tag, page)?;
        self.pool.unpin(write_id)?;
        let compression = self.compression();
        self.pool.flush_one(tag, |tag, page| {
            let stored = physical_page(page, compression)
                .map_err(|err| StorageError::Corrupt(err.to_string()))?;
            lock(relation).write_block(tag.block, &stored)
        })?;
        drop(pin);
        drop(guard);
        Ok(value)
    }

    /// Reserves a new block number by extending the relation by one block.
    ///
    /// The caller is responsible for writing the block before making it
    /// visible to other writers.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::TooLarge`] when the relation exceeds `u32::MAX`
    /// blocks and [`HeapError::Storage`] when the extension fails.
    pub fn allocate_block(&self) -> Result<u32, HeapError> {
        let _append = lock(&self.append_latch);
        let mut relation = lock(&self.relation);
        let block = u32::try_from(relation.nblocks()?).map_err(|_| HeapError::TooLarge)?;
        relation.extend(1)?;
        Ok(block)
    }

    /// Appends `page` as a new block and returns its block number.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::TooLarge`] when the relation exceeds `u32::MAX`
    /// blocks and [`HeapError::Storage`] when the extension or write fails.
    pub fn append(&self, page: &Page) -> Result<u32, HeapError> {
        let block = self.allocate_block()?;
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
        let compression = self.compression();
        Ok(self.pool.flush(|tag, page| {
            let stored = physical_page(page, compression)
                .map_err(|err| StorageError::Corrupt(err.to_string()))?;
            lock(relation).write_block(tag.block, &stored)
        })?)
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
    use super::{PageCompression, PageStore, fork_path};
    use crate::test_support::TempDir;
    use rusty_storage::{Page, RelationFile};
    use std::path::Path;

    fn patterned_page() -> Page {
        let mut page = Page::new();
        for (index, byte) in page.as_bytes_mut().iter_mut().enumerate() {
            *byte = (index % 251) as u8;
        }
        page
    }

    fn incompressible_page() -> Page {
        let mut page = Page::new();
        let mut state = 0x1234_5678u32;
        for byte in page.as_bytes_mut() {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *byte = (state >> 24) as u8;
        }
        page
    }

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

    #[test]
    fn compressed_page_roundtrips_through_the_store() {
        let dir = TempDir::new("store_compress_roundtrip");
        let path = dir.join("rel");
        let page = patterned_page();
        {
            let store = PageStore::create(&path).unwrap();
            store.set_compression(PageCompression::Lz4);
            store.append(&page).unwrap();
            assert_eq!(store.read(0).unwrap().as_bytes(), page.as_bytes());
            assert!(store.stored_size(0).unwrap() < rusty_storage::PAGE_SIZE);
        }
        let store = PageStore::open(&path).unwrap();
        assert_eq!(store.read(0).unwrap().as_bytes(), page.as_bytes());
    }

    #[test]
    fn incompressible_page_is_stored_raw() {
        let dir = TempDir::new("store_compress_raw");
        let store = PageStore::create(dir.join("rel")).unwrap();
        store.set_compression(PageCompression::Lz4);
        let page = incompressible_page();
        store.append(&page).unwrap();
        assert_eq!(store.stored_size(0).unwrap(), rusty_storage::PAGE_SIZE);
        assert_eq!(store.read(0).unwrap().as_bytes(), page.as_bytes());
    }

    #[test]
    fn compression_can_be_turned_off_for_new_writes() {
        let dir = TempDir::new("store_compress_toggle");
        let store = PageStore::create(dir.join("rel")).unwrap();
        store.set_compression(PageCompression::Lz4);
        store.append(&patterned_page()).unwrap();
        store.set_compression(PageCompression::None);
        assert_eq!(store.compression(), PageCompression::None);
        store.append(&incompressible_page()).unwrap();
        assert_eq!(store.stored_size(1).unwrap(), rusty_storage::PAGE_SIZE);
        // The first block was written compressed and is still readable.
        assert!(store.stored_size(0).unwrap() < rusty_storage::PAGE_SIZE);
        assert!(store.read(0).is_ok());
    }

    #[test]
    fn compressed_page_checksum_corruption_is_detected() {
        let dir = TempDir::new("store_compress_corrupt");
        let path = dir.join("rel");
        {
            let store = PageStore::create(&path).unwrap();
            store.set_compression(PageCompression::Lz4);
            store.append(&patterned_page()).unwrap();
        }
        let mut relation = RelationFile::open(&path).unwrap();
        let mut stored = Page::new();
        relation.read_block(0, &mut stored).unwrap();
        let byte = stored.as_bytes()[super::COMPRESSED_PAGE_HEADER_SIZE + 3];
        stored.as_bytes_mut()[super::COMPRESSED_PAGE_HEADER_SIZE + 3] = byte ^ 0xFF;
        relation.write_block(0, &stored).unwrap();
        let store = PageStore::open(&path).unwrap();
        assert!(matches!(
            store.read(0),
            Err(crate::error::HeapError::Storage(_))
        ));
    }

    #[test]
    fn a_compressed_page_with_a_bad_tag_is_rejected() {
        let dir = TempDir::new("store_compress_tag");
        let path = dir.join("rel");
        {
            let store = PageStore::create(&path).unwrap();
            store.set_compression(PageCompression::Lz4);
            store.append(&patterned_page()).unwrap();
        }
        let mut relation = RelationFile::open(&path).unwrap();
        let mut stored = Page::new();
        relation.read_block(0, &mut stored).unwrap();
        stored.as_bytes_mut()[super::COMPRESSION_TAG_OFFSET] = 99;
        relation.write_block(0, &stored).unwrap();
        let store = PageStore::open(&path).unwrap();
        assert!(matches!(
            store.read(0),
            Err(crate::error::HeapError::Storage(_))
        ));
    }

    #[test]
    fn raw_pages_report_the_block_size() {
        let dir = TempDir::new("store_raw_size");
        let store = PageStore::create(dir.join("rel")).unwrap();
        store.append(&patterned_page()).unwrap();
        assert_eq!(store.stored_size(0).unwrap(), rusty_storage::PAGE_SIZE);
    }

    #[test]
    fn concurrent_modify_does_not_lose_items() {
        use std::sync::Arc;
        let dir = TempDir::new("store_concurrent_modify");
        let store = Arc::new(PageStore::create(dir.join("rel")).unwrap());
        let mut page = Page::new();
        page.init();
        store.append(&page).unwrap();
        let mut handles = Vec::new();
        for thread in 0..8u8 {
            let store = Arc::clone(&store);
            handles.push(std::thread::spawn(move || {
                for row in 0..50u8 {
                    store
                        .modify(0, |page| {
                            page.insert_item(&[thread, row])?;
                            Ok(())
                        })
                        .unwrap();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(store.read(0).unwrap().item_count(), 400);
    }
}
