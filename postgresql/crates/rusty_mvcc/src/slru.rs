//! SLRU page files with a real buffer pool.
//!
//! [`SlruBuffer`] manages a fixed number of page slots over 32-page segment
//! files. Pages are pinned while in use, evicted with a clock (LRU-approximate)
//! sweep, written back when dirty, and validated with a CRC32C stored in the
//! first four bytes of every stored page. [`Slru`] is the older unbounded
//! loader still used while the stores migrate.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};

use rusty_storage::{PAGE_SIZE, Page, RelationFile, StorageError, crc32c};

use crate::error::MvccError;
use crate::watermark::WatermarkFile;

/// Pages in one SLRU segment.
pub(crate) const PAGES_PER_SEGMENT: u32 = 32;
/// Bytes reserved for the per-page checksum.
pub(crate) const SLRU_CHECKSUM_SIZE: usize = 4;
/// Usable payload bytes per stored page.
pub(crate) const SLRU_PAYLOAD_SIZE: usize = PAGE_SIZE - SLRU_CHECKSUM_SIZE;
/// Default number of buffer slots per store.
pub(crate) const DEFAULT_SLRU_SLOTS: usize = 16;

/// Hook invoked instead of [`RelationFile::fsync`] when flushing.
///
/// Tests use it to count syncs or inject a failure. The default is a real
/// `fsync`.
pub type SyncHook = Box<dyn FnMut(&mut RelationFile) -> Result<(), StorageError> + Send + Sync>;

/// Buffer pool statistics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SlruStats {
    /// Page lookups served from a resident slot.
    pub hits: u64,
    /// Page lookups that had to load from the backing store.
    pub misses: u64,
    /// Resident pages replaced by another page.
    pub evictions: u64,
    /// Pages written to the backing store.
    pub writes: u64,
    /// Segment syncs performed.
    pub syncs: u64,
    /// Pages currently resident (filled in by [`SlruBuffer::stats`]).
    pub resident: usize,
}

fn segment_name(segment: u32) -> String {
    format!("{segment:04X}")
}

/// One stored SLRU page payload (a page minus its checksum).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SlruPage {
    bytes: Box<[u8; SLRU_PAYLOAD_SIZE]>,
}

impl SlruPage {
    /// Returns an all-zero payload.
    pub(crate) fn zeroed() -> Self {
        Self {
            bytes: Box::new([0u8; SLRU_PAYLOAD_SIZE]),
        }
    }

    /// Returns the payload bytes.
    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.bytes[..]
    }

    /// Returns the payload bytes mutably.
    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.bytes[..]
    }
}

impl Default for SlruPage {
    fn default() -> Self {
        Self::zeroed()
    }
}

/// A payload type that can be stored in an [`SlruBuffer`].
pub(crate) trait SlruPayload: Clone {
    /// Returns an all-zero payload.
    fn zeroed() -> Self;
    /// Decodes a stored payload after its checksum has been verified.
    fn from_bytes(bytes: &[u8]) -> Result<Self, MvccError>;
    /// Returns the payload bytes.
    fn as_bytes(&self) -> &[u8];
}

impl SlruPayload for SlruPage {
    fn zeroed() -> Self {
        Self::zeroed()
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self, MvccError> {
        if bytes.len() != SLRU_PAYLOAD_SIZE {
            return Err(MvccError::Corrupt(format!(
                "SLRU payload has {} bytes, expected {SLRU_PAYLOAD_SIZE}",
                bytes.len()
            )));
        }
        let mut page = Self::zeroed();
        page.as_mut_slice().copy_from_slice(bytes);
        Ok(page)
    }

    fn as_bytes(&self) -> &[u8] {
        self.as_slice()
    }
}

struct Slot<T> {
    page: Option<u32>,
    data: T,
    pin_count: u32,
    referenced: bool,
    dirty: bool,
}

/// A pinned SLRU page.
///
/// The page stays resident until the guard is dropped. Mutating it through
/// [`DerefMut`] marks it dirty.
pub(crate) struct SlruPin<'a, T: SlruPayload> {
    buffer: &'a mut SlruBuffer<T>,
    slot: usize,
}

impl<T: SlruPayload> Deref for SlruPin<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.buffer.slots[self.slot].data
    }
}

impl<T: SlruPayload> DerefMut for SlruPin<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.buffer.slots[self.slot].dirty = true;
        &mut self.buffer.slots[self.slot].data
    }
}

impl<T: SlruPayload> Drop for SlruPin<'_, T> {
    fn drop(&mut self) {
        let slot = &mut self.buffer.slots[self.slot];
        slot.pin_count = slot.pin_count.saturating_sub(1);
        slot.referenced = true;
    }
}

/// A fixed-size buffer pool over SLRU segment files.
pub(crate) struct SlruBuffer<T: SlruPayload> {
    dir: Option<PathBuf>,
    segments: BTreeMap<u32, RelationFile>,
    memory: BTreeMap<u32, T>,
    slots: Vec<Slot<T>>,
    index: BTreeMap<u32, usize>,
    hand: usize,
    floor: WatermarkFile,
    stats: SlruStats,
    flushed_lsn: u64,
    sync_hook: Option<SyncHook>,
}

impl<T: SlruPayload> std::fmt::Debug for SlruBuffer<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlruBuffer")
            .field("file_backed", &self.dir.is_some())
            .field("segments", &self.segments.len())
            .field("slots", &self.slots.len())
            .field("resident", &self.index.len())
            .field("floor", &self.floor.value())
            .field("stats", &self.stats)
            .finish()
    }
}

impl<T: SlruPayload> SlruBuffer<T> {
    /// Creates an in-memory buffer with `capacity` slots.
    pub(crate) fn in_memory(capacity: usize) -> Self {
        Self {
            dir: None,
            segments: BTreeMap::new(),
            memory: BTreeMap::new(),
            slots: (0..capacity.max(1)).map(|_| Slot::new()).collect(),
            index: BTreeMap::new(),
            hand: 0,
            floor: WatermarkFile::in_memory(0),
            stats: SlruStats::default(),
            flushed_lsn: 0,
            sync_hook: None,
        }
    }

    /// Opens a file-backed buffer, loading only the truncation floor and the
    /// segment file handles.
    pub(crate) fn open(dir: impl AsRef<Path>, capacity: usize) -> Result<Self, MvccError> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;
        let floor = WatermarkFile::open(dir.join("slru_floor"), 0)?;
        let mut buffer = Self {
            dir: Some(dir.clone()),
            segments: BTreeMap::new(),
            memory: BTreeMap::new(),
            slots: (0..capacity.max(1)).map(|_| Slot::new()).collect(),
            index: BTreeMap::new(),
            hand: 0,
            floor,
            stats: SlruStats::default(),
            flushed_lsn: 0,
            sync_hook: None,
        };

        let mut paths = Vec::new();
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if path.is_file() && name.len() == 4 && name.chars().all(|c| c.is_ascii_hexdigit()) {
                paths.push(path);
            }
        }
        paths.sort();
        for path in paths {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let segment = u32::from_str_radix(&name, 16)
                .map_err(|_| MvccError::Corrupt(format!("bad SLRU segment name {name}")))?;
            let file = RelationFile::open(&path)?;
            let blocks = file.nblocks()?;
            if blocks > u64::from(PAGES_PER_SEGMENT) {
                return Err(MvccError::Corrupt(format!(
                    "SLRU segment {segment} has {blocks} pages, at most {PAGES_PER_SEGMENT} allowed"
                )));
            }
            buffer.segments.insert(segment, file);
        }
        Ok(buffer)
    }

    /// Returns the configured capacity.
    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.slots.len()
    }

    /// Returns `true` when the buffer is backed by segment files.
    pub(crate) fn is_file_backed(&self) -> bool {
        self.dir.is_some()
    }

    /// Returns the first page this buffer still tracks.
    pub(crate) fn floor(&self) -> u32 {
        self.floor.value()
    }

    /// Returns the durable-LSN watermark recorded by [`SlruBuffer::flush`].
    pub(crate) fn flushed_lsn(&self) -> u64 {
        self.flushed_lsn
    }

    /// Returns current statistics.
    pub(crate) fn stats(&self) -> SlruStats {
        SlruStats {
            resident: self.index.len(),
            ..self.stats
        }
    }

    /// Returns the number of dirty resident pages.
    pub(crate) fn dirty_pages(&self) -> usize {
        self.slots.iter().filter(|slot| slot.dirty).count()
    }

    /// Returns the number of open segment files.
    pub(crate) fn segment_count(&self) -> usize {
        self.segments.len()
    }

    /// Returns the number of pinned resident pages.
    #[cfg(test)]
    pub(crate) fn pinned_pages(&self) -> usize {
        self.slots
            .iter()
            .filter(|slot| slot.page.is_some() && slot.pin_count > 0)
            .count()
    }

    /// Installs a sync hook.
    pub(crate) fn set_sync_hook(&mut self, hook: Option<SyncHook>) {
        self.sync_hook = hook;
    }

    /// Returns every page number that exists in the backing store or is
    /// currently resident.
    pub(crate) fn stored_pages(&self) -> Result<Vec<u32>, MvccError> {
        let mut pages: BTreeSet<u32> = self.index.keys().copied().collect();
        if self.dir.is_none() {
            pages.extend(self.memory.keys().copied());
        } else {
            for (&segment, file) in &self.segments {
                let blocks = file.nblocks()?;
                for block in 0..u32::try_from(blocks).unwrap_or(u32::MAX) {
                    pages.insert(segment * PAGES_PER_SEGMENT + block);
                }
            }
        }
        Ok(pages
            .into_iter()
            .filter(|&page| page >= self.floor())
            .collect())
    }

    /// Pins `page`, loading it (or a zero page) if necessary.
    pub(crate) fn pin(&mut self, page: u32) -> Result<SlruPin<'_, T>, MvccError> {
        self.check_floor(page)?;
        if let Some(&slot) = self.index.get(&page) {
            let entry = &mut self.slots[slot];
            entry.pin_count += 1;
            entry.referenced = true;
            self.stats.hits += 1;
            return Ok(SlruPin { buffer: self, slot });
        }
        self.stats.misses += 1;
        let slot = self.find_victim()?;
        self.evict(slot)?;
        self.load(page, slot)?;
        Ok(SlruPin { buffer: self, slot })
    }

    /// Pins `page` only when it already exists in the backing store.
    pub(crate) fn pin_existing(&mut self, page: u32) -> Result<Option<SlruPin<'_, T>>, MvccError> {
        if page < self.floor() {
            return Ok(None);
        }
        if self.index.contains_key(&page) || self.page_exists(page)? {
            return self.pin(page).map(Some);
        }
        Ok(None)
    }

    fn check_floor(&self, page: u32) -> Result<(), MvccError> {
        if page < self.floor() {
            return Err(MvccError::Corrupt(format!(
                "SLRU page {page} is below the truncation floor {}",
                self.floor()
            )));
        }
        Ok(())
    }

    fn page_exists(&self, page: u32) -> Result<bool, MvccError> {
        if self.dir.is_none() {
            return Ok(self.memory.contains_key(&page));
        }
        let segment = page / PAGES_PER_SEGMENT;
        let block = page % PAGES_PER_SEGMENT;
        match self.segments.get(&segment) {
            Some(file) => Ok(u64::from(block) < file.nblocks()?),
            None => Ok(false),
        }
    }

    fn find_victim(&mut self) -> Result<usize, MvccError> {
        let capacity = self.slots.len();
        for _ in 0..=capacity * 2 {
            let slot = self.hand;
            self.hand = (self.hand + 1) % capacity;
            if self.slots[slot].page.is_none() {
                return Ok(slot);
            }
            if self.slots[slot].pin_count > 0 {
                continue;
            }
            if self.slots[slot].referenced {
                self.slots[slot].referenced = false;
                continue;
            }
            return Ok(slot);
        }
        Err(MvccError::Unsupported(
            "every SLRU buffer slot is pinned".into(),
        ))
    }

    fn evict(&mut self, slot: usize) -> Result<(), MvccError> {
        let page = self.slots[slot].page;
        let dirty = self.slots[slot].dirty;
        if let Some(page) = page {
            if dirty {
                let data = std::mem::replace(&mut self.slots[slot].data, T::zeroed());
                let result = self.write_page(page, &data);
                self.slots[slot].data = data;
                result?;
            }
            self.index.remove(&page);
            self.stats.evictions += 1;
        }
        self.slots[slot].page = None;
        self.slots[slot].dirty = false;
        self.slots[slot].pin_count = 0;
        self.slots[slot].referenced = false;
        Ok(())
    }

    fn load(&mut self, page: u32, slot: usize) -> Result<(), MvccError> {
        let data = if self.dir.is_none() {
            self.memory.get(&page).cloned().unwrap_or_else(T::zeroed)
        } else {
            self.read_page(page)?
        };
        let entry = &mut self.slots[slot];
        entry.page = Some(page);
        entry.data = data;
        entry.pin_count = 1;
        entry.referenced = true;
        entry.dirty = false;
        self.index.insert(page, slot);
        Ok(())
    }

    fn read_page(&mut self, page: u32) -> Result<T, MvccError> {
        let segment = page / PAGES_PER_SEGMENT;
        let block = page % PAGES_PER_SEGMENT;
        let Some(file) = self.segments.get_mut(&segment) else {
            return Ok(T::zeroed());
        };
        if u64::from(block) >= file.nblocks()? {
            return Ok(T::zeroed());
        }
        let mut storage_page = Page::new();
        file.read_block(block, &mut storage_page)?;
        let bytes = storage_page.as_bytes();
        let stored = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let payload = &bytes[SLRU_CHECKSUM_SIZE..];
        if crc32c(payload) != stored {
            return Err(MvccError::Corrupt(format!(
                "SLRU page {page} checksum mismatch"
            )));
        }
        T::from_bytes(payload)
    }

    fn write_page(&mut self, page: u32, data: &T) -> Result<(), MvccError> {
        if self.dir.is_none() {
            self.memory.insert(page, data.clone());
            self.stats.writes += 1;
            return Ok(());
        }
        let segment = page / PAGES_PER_SEGMENT;
        let block = page % PAGES_PER_SEGMENT;
        self.ensure_segment(segment)?;
        let file = self
            .segments
            .get_mut(&segment)
            .ok_or_else(|| MvccError::Corrupt(format!("SLRU segment {segment} is missing")))?;
        file.extend_to(u64::from(block) + 1)?;
        let mut storage_page = Page::new();
        {
            let bytes = storage_page.as_bytes_mut();
            let payload = data.as_bytes();
            bytes[..SLRU_CHECKSUM_SIZE].copy_from_slice(&crc32c(payload).to_le_bytes());
            bytes[SLRU_CHECKSUM_SIZE..].copy_from_slice(payload);
        }
        file.write_block(block, &storage_page)?;
        self.stats.writes += 1;
        Ok(())
    }

    fn ensure_segment(&mut self, segment: u32) -> Result<(), MvccError> {
        if self.segments.contains_key(&segment) {
            return Ok(());
        }
        let dir = self
            .dir
            .clone()
            .ok_or_else(|| MvccError::Unsupported("SLRU is not file-backed".into()))?;
        let path = dir.join(segment_name(segment));
        let file = match RelationFile::open(&path) {
            Ok(file) => file,
            Err(StorageError::Io(err)) if err.kind() == io::ErrorKind::NotFound => {
                RelationFile::create(&path)?
            }
            Err(err) => return Err(err.into()),
        };
        self.segments.insert(segment, file);
        Ok(())
    }

    fn flush_pages(&mut self) -> Result<BTreeSet<u32>, MvccError> {
        let mut touched = BTreeSet::new();
        for slot in 0..self.slots.len() {
            let Some(page) = self.slots[slot].page else {
                continue;
            };
            if !self.slots[slot].dirty {
                continue;
            }
            let data = std::mem::replace(&mut self.slots[slot].data, T::zeroed());
            let result = self.write_page(page, &data);
            self.slots[slot].data = data;
            result?;
            touched.insert(page / PAGES_PER_SEGMENT);
        }
        Ok(touched)
    }

    fn sync_segments(&mut self, touched: &BTreeSet<u32>) -> Result<(), MvccError> {
        if self.dir.is_none() {
            return Ok(());
        }
        for segment in touched {
            let file = self
                .segments
                .get_mut(segment)
                .ok_or_else(|| MvccError::Corrupt(format!("SLRU segment {segment} is missing")))?;
            match self.sync_hook.as_mut() {
                Some(hook) => hook(file)?,
                None => file.fsync()?,
            }
            self.stats.syncs += 1;
        }
        Ok(())
    }

    fn mark_clean(&mut self, touched: &BTreeSet<u32>) {
        for slot in &mut self.slots {
            if let Some(page) = slot.page
                && touched.contains(&(page / PAGES_PER_SEGMENT))
            {
                slot.dirty = false;
            }
        }
    }

    /// Writes every dirty page and fsyncs the touched segments.
    pub(crate) fn checkpoint(&mut self) -> Result<(), MvccError> {
        let touched = self.flush_pages()?;
        self.sync_segments(&touched)?;
        self.mark_clean(&touched);
        Ok(())
    }

    /// Group-commit barrier: flushes every dirty page, fsyncs the segments and
    /// records `lsn` as durable.
    ///
    /// Page-level LSN tracking is not implemented, so the flush is
    /// conservative and covers every dirty page.
    pub(crate) fn flush(&mut self, lsn: u64) -> Result<(), MvccError> {
        let touched = self.flush_pages()?;
        self.sync_segments(&touched)?;
        self.mark_clean(&touched);
        self.flushed_lsn = self.flushed_lsn.max(lsn);
        Ok(())
    }

    /// Removes cached pages and whole segments below `keep_page`.
    ///
    /// The floor is persisted before any segment is removed. Truncation is
    /// refused while any page is pinned, because a pinned page may belong to a
    /// snapshot that still needs older data.
    pub(crate) fn truncate(&mut self, keep_page: u32) -> Result<u64, MvccError> {
        if keep_page <= self.floor() {
            return Ok(0);
        }
        if self.slots.iter().any(|slot| slot.pin_count > 0) {
            return Err(MvccError::Unsupported(
                "cannot truncate SLRU while pages are pinned".into(),
            ));
        }
        self.floor.store(keep_page)?;

        let mut dropped = 0u64;
        for slot in &mut self.slots {
            if slot.page.is_some_and(|page| page < keep_page) {
                slot.page = None;
                slot.dirty = false;
                slot.data = T::zeroed();
                dropped += 1;
            }
        }
        self.index.retain(|&page, _| page >= keep_page);
        self.memory.retain(|&page, _| page >= keep_page);

        let old_segments: Vec<u32> = self
            .segments
            .keys()
            .copied()
            .filter(|&segment| segment * PAGES_PER_SEGMENT + PAGES_PER_SEGMENT - 1 < keep_page)
            .collect();
        for segment in old_segments {
            self.segments.remove(&segment);
            if let Some(dir) = &self.dir {
                let path = dir.join(segment_name(segment));
                match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(MvccError::Io(err)),
                }
            }
        }
        Ok(dropped)
    }
}

impl<T: SlruPayload> Slot<T> {
    fn new() -> Self {
        Self {
            page: None,
            data: T::zeroed(),
            pin_count: 0,
            referenced: false,
            dirty: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{SlruBuffer, SlruPage};
    use crate::error::MvccError;
    use rusty_storage::StorageError;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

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
    fn lru_eviction_respects_pins() {
        let mut buffer = SlruBuffer::<SlruPage>::in_memory(2);
        {
            let _a = buffer.pin(0).unwrap();
        }
        {
            let _b = buffer.pin(1).unwrap();
        }
        // Simulate two live pin guards, which the single-threaded &mut API
        // cannot hand out at once.
        buffer.slots[0].pin_count = 1;
        buffer.slots[1].pin_count = 1;
        assert_eq!(buffer.pinned_pages(), 2);
        assert!(matches!(buffer.pin(2), Err(MvccError::Unsupported(_))));

        buffer.slots[0].pin_count = 0;
        {
            let _c = buffer.pin(2).unwrap();
        }
        assert_eq!(buffer.stats().evictions, 1);
    }

    #[test]
    fn dirty_page_is_written_on_eviction_and_reloaded() {
        let mut buffer = SlruBuffer::<SlruPage>::in_memory(1);
        {
            let mut pin = buffer.pin(0).unwrap();
            pin.as_mut_slice()[0] = 42;
        }
        {
            let _pin = buffer.pin(1).unwrap();
        }
        assert_eq!(buffer.stats().writes, 1);
        let pin = buffer.pin(0).unwrap();
        assert_eq!(pin.as_slice()[0], 42);
    }

    #[test]
    fn dirty_page_survives_checkpoint_and_reopen() {
        let dir = TempDir::new("slru_reopen");
        {
            let mut buffer = SlruBuffer::<SlruPage>::open(dir.path(), 1).unwrap();
            {
                let mut pin = buffer.pin(0).unwrap();
                pin.as_mut_slice()[0] = 7;
            }
            buffer.checkpoint().unwrap();
        }
        let mut buffer = SlruBuffer::<SlruPage>::open(dir.path(), 1).unwrap();
        let pin = buffer.pin(0).unwrap();
        assert_eq!(pin.as_slice()[0], 7);
    }

    #[test]
    fn checksum_corruption_is_detected_on_read() {
        let dir = TempDir::new("slru_corrupt");
        {
            let mut buffer = SlruBuffer::<SlruPage>::open(dir.path(), 1).unwrap();
            {
                let mut pin = buffer.pin(0).unwrap();
                pin.as_mut_slice()[0] = 1;
            }
            buffer.checkpoint().unwrap();
        }
        let path = dir.path().join("0000");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[super::SLRU_CHECKSUM_SIZE] ^= 0xFF;
        std::fs::write(&path, bytes).unwrap();

        let mut buffer = SlruBuffer::<SlruPage>::open(dir.path(), 1).unwrap();
        assert!(matches!(buffer.pin(0), Err(MvccError::Corrupt(_))));
    }

    #[test]
    fn truncate_refuses_pinned_pages_and_moves_the_floor() {
        let mut buffer = SlruBuffer::<SlruPage>::in_memory(2);
        {
            let _pin = buffer.pin(0).unwrap();
        }
        buffer.slots[0].pin_count = 1;
        assert!(matches!(buffer.truncate(1), Err(MvccError::Unsupported(_))));
        buffer.slots[0].pin_count = 0;
        assert_eq!(buffer.truncate(1).unwrap(), 1);
        assert_eq!(buffer.floor(), 1);
        assert!(matches!(buffer.pin(0), Err(MvccError::Corrupt(_))));
    }

    #[test]
    fn truncation_floor_survives_reopen() {
        let dir = TempDir::new("slru_floor");
        {
            let mut buffer = SlruBuffer::<SlruPage>::open(dir.path(), 1).unwrap();
            {
                let _pin = buffer.pin(0).unwrap();
            }
            buffer.truncate(1).unwrap();
        }
        let buffer = SlruBuffer::<SlruPage>::open(dir.path(), 1).unwrap();
        assert_eq!(buffer.floor(), 1);
    }

    #[test]
    fn flush_writes_pages_before_syncing() {
        let dir = TempDir::new("slru_flush");
        let blocks_seen = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&blocks_seen);
        let mut buffer = SlruBuffer::<SlruPage>::open(dir.path(), 2).unwrap();
        buffer.set_sync_hook(Some(Box::new(move |file| {
            seen.store(file.nblocks().unwrap() as usize, Ordering::SeqCst);
            Ok(())
        })));
        {
            let mut pin = buffer.pin(0).unwrap();
            pin.as_mut_slice()[0] = 1;
        }
        buffer.flush(5).unwrap();
        assert_eq!(blocks_seen.load(Ordering::SeqCst), 1);
        assert_eq!(buffer.flushed_lsn(), 5);
        buffer.flush(3).unwrap();
        assert_eq!(buffer.flushed_lsn(), 5, "the barrier never moves backwards");
    }

    #[test]
    fn flush_failure_keeps_pages_dirty() {
        let dir = TempDir::new("slru_flush_fail");
        let mut buffer = SlruBuffer::<SlruPage>::open(dir.path(), 1).unwrap();
        buffer.set_sync_hook(Some(Box::new(|_file| {
            Err(StorageError::Io(io::Error::other("sync failed")))
        })));
        {
            let mut pin = buffer.pin(0).unwrap();
            pin.as_mut_slice()[0] = 1;
        }
        assert!(buffer.flush(1).is_err());
        assert_eq!(buffer.dirty_pages(), 1);
    }

    #[test]
    fn statistics_count_hits_misses_and_evictions() {
        let mut buffer = SlruBuffer::<SlruPage>::in_memory(2);
        {
            let _a = buffer.pin(0).unwrap();
        }
        {
            let _a = buffer.pin(0).unwrap();
        }
        {
            let _b = buffer.pin(1).unwrap();
        }
        {
            let _c = buffer.pin(2).unwrap();
        }
        let stats = buffer.stats();
        assert_eq!(buffer.capacity(), 2);
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 3);
        assert_eq!(stats.evictions, 1);
        assert_eq!(stats.resident, 2);
    }

    #[test]
    fn stored_pages_lists_backing_pages() {
        let dir = TempDir::new("slru_stored");
        {
            let mut buffer = SlruBuffer::<SlruPage>::open(dir.path(), 2).unwrap();
            {
                let mut pin = buffer.pin(0).unwrap();
                pin.as_mut_slice()[0] = 1;
            }
            {
                let mut pin = buffer.pin(1).unwrap();
                pin.as_mut_slice()[0] = 1;
            }
            buffer.checkpoint().unwrap();
        }
        let buffer = SlruBuffer::<SlruPage>::open(dir.path(), 2).unwrap();
        assert_eq!(buffer.stored_pages().unwrap(), vec![0, 1]);
    }

    #[test]
    fn pin_existing_does_not_create_pages() {
        let mut buffer = SlruBuffer::<SlruPage>::in_memory(2);
        assert!(buffer.pin_existing(0).unwrap().is_none());
        assert_eq!(buffer.stats().resident, 0);
        {
            let mut pin = buffer.pin(0).unwrap();
            pin.as_mut_slice()[0] = 1;
        }
        assert!(buffer.pin_existing(0).unwrap().is_some());
        assert_eq!(buffer.stats().resident, 1);
    }

    #[test]
    fn truncate_removes_whole_segment_files() {
        let dir = TempDir::new("slru_segments");
        {
            let mut buffer = SlruBuffer::<SlruPage>::open(dir.path(), 2).unwrap();
            {
                let mut pin = buffer.pin(0).unwrap();
                pin.as_mut_slice()[0] = 1;
            }
            {
                let mut pin = buffer.pin(super::PAGES_PER_SEGMENT).unwrap();
                pin.as_mut_slice()[0] = 1;
            }
            buffer.checkpoint().unwrap();
            assert!(dir.path().join("0000").exists());
            assert!(dir.path().join("0001").exists());
            buffer.truncate(super::PAGES_PER_SEGMENT).unwrap();
            assert!(!dir.path().join("0000").exists());
            assert!(dir.path().join("0001").exists());
            assert_eq!(buffer.floor(), super::PAGES_PER_SEGMENT);
        }
    }
}
