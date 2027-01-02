//! The free space map.
//!
//! The map records, for every heap block, how many bytes are still free. It is
//! kept in memory for fast lookups and persisted in a `*.fsm` fork so a subsequent
//! `open` can reuse space in old pages instead of always appending.
//!
//! Each fork page starts with an 8-byte header (magic and version) followed by
//! 4092 little-endian `u16` entries. Heap block `b` lives in fork page
//! `b / 4092` at slot `b % 4092`. A zero entry means "no known free space"; it
//! is never returned by [`FreeSpaceMap::find`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rusty_storage::{PAGE_SIZE, Page, RelationFile, StorageError};

use crate::error::HeapError;

/// Magic number at the start of every FSM fork page (`b"RFSM"`).
pub const FSM_MAGIC: u32 = 0x4D53_4652;
/// Current FSM fork format version.
pub const FSM_VERSION: u32 = 1;
/// Size of the per-page FSM header in bytes.
pub const FSM_HEADER_SIZE: usize = 8;
/// Number of free-space entries stored in one FSM fork page.
pub const FSM_ENTRIES_PER_PAGE: usize = (PAGE_SIZE - FSM_HEADER_SIZE) / 2;

/// The free space map of one heap relation.
#[derive(Debug)]
pub struct FreeSpaceMap {
    entries: BTreeMap<u32, u16>,
    categories: BTreeMap<u8, BTreeSet<u32>>,
    fork: RelationFile,
    dirty: BTreeSet<u32>,
}

/// Highest free-space category (a page in category `c` has at least `2^c`
/// free bytes).
const MAX_CATEGORY: u8 = 15;

fn category(free: u16) -> u8 {
    if free == 0 {
        0
    } else {
        u8::try_from(15 - free.leading_zeros()).unwrap_or(MAX_CATEGORY)
    }
}

fn minimum_category(min_bytes: usize) -> u8 {
    match u16::try_from(min_bytes) {
        Ok(min) if min <= 1 => 0,
        Ok(min) => u8::try_from(16 - (min - 1).leading_zeros())
            .unwrap_or(MAX_CATEGORY)
            .min(MAX_CATEGORY),
        Err(_) => MAX_CATEGORY,
    }
}

impl FreeSpaceMap {
    /// Creates an empty map backed by a new fork at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when the fork cannot be created.
    pub fn create(path: impl AsRef<Path>) -> Result<Self, HeapError> {
        Ok(Self {
            entries: BTreeMap::new(),
            categories: BTreeMap::new(),
            fork: RelationFile::create(path)?,
            dirty: BTreeSet::new(),
        })
    }

    /// Opens the fork at `path`, creating it when it does not exist.
    ///
    /// `heap_blocks` bounds how many entries are loaded: entries for blocks
    /// past the end of the heap are ignored.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] for an unreadable fork and
    /// [`HeapError::Corrupt`] when a fork page has a bad magic number, version
    /// or size.
    pub fn open_or_create(path: impl AsRef<Path>, heap_blocks: u32) -> Result<Self, HeapError> {
        let path = path.as_ref();
        let fork = match RelationFile::open(path) {
            Ok(fork) => fork,
            Err(StorageError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                RelationFile::create(path)?
            }
            Err(err) => return Err(err.into()),
        };
        let mut map = Self {
            entries: BTreeMap::new(),
            categories: BTreeMap::new(),
            fork,
            dirty: BTreeSet::new(),
        };
        let stored_pages = map.fork.nblocks()?;
        let wanted_pages = u64::from(heap_blocks).div_ceil(FSM_ENTRIES_PER_PAGE as u64);
        let pages = stored_pages.min(wanted_pages);
        for page_no in 0..pages {
            let page_no = u32::try_from(page_no).map_err(|_| HeapError::TooLarge)?;
            let mut page = Page::new();
            map.fork.read_block(page_no, &mut page)?;
            validate_fork_page(&page)?;
            for slot in 0..FSM_ENTRIES_PER_PAGE {
                let offset = FSM_HEADER_SIZE + slot * 2;
                let bytes = &page.as_bytes()[offset..offset + 2];
                let free = u16::from_le_bytes([bytes[0], bytes[1]]);
                if free != 0
                    && let Some(block) = page_no
                        .checked_mul(FSM_ENTRIES_PER_PAGE as u32)
                        .and_then(|base| base.checked_add(slot as u32))
                    && block < heap_blocks
                {
                    map.track(block, free);
                }
            }
        }
        Ok(map)
    }

    /// Returns the recorded free space for `block` (`0` when unknown).
    #[must_use]
    pub fn get(&self, block: u32) -> u16 {
        self.entries.get(&block).copied().unwrap_or(0)
    }

    /// Records the free space of `block`.
    ///
    /// A free space of zero removes the block from the searchable map while
    /// still scheduling its zero entry to be written to the fork.
    pub fn set(&mut self, block: u32, free: u16) {
        if let Some(old) = self.entries.remove(&block) {
            if let Some(blocks) = self.categories.get_mut(&category(old)) {
                blocks.remove(&block);
                if blocks.is_empty() {
                    self.categories.remove(&category(old));
                }
            }
        }
        if free != 0 {
            self.track(block, free);
        }
        self.dirty.insert(block);
    }

    fn track(&mut self, block: u32, free: u16) {
        self.entries.insert(block, free);
        self.categories
            .entry(category(free))
            .or_default()
            .insert(block);
    }

    /// Forgets `block`, clearing its entry on the next flush.
    pub fn remove(&mut self, block: u32) {
        self.set(block, 0);
    }

    /// Returns the first block with at least `min_bytes` free space.
    ///
    /// The search starts at the smallest free-space category that can satisfy
    /// the request and falls back on an exact check inside each category.
    #[must_use]
    pub fn find_page(&self, min_bytes: usize) -> Option<u32> {
        if min_bytes > PAGE_SIZE {
            return None;
        }
        let needed = u16::try_from(min_bytes).unwrap_or(u16::MAX);
        for level in minimum_category(min_bytes)..=MAX_CATEGORY {
            let Some(blocks) = self.categories.get(&level) else {
                continue;
            };
            for &block in blocks {
                if self.entries.get(&block).copied().unwrap_or(0) >= needed {
                    return Some(block);
                }
            }
        }
        None
    }

    /// Returns the first block (in block order) with at least `needed` free
    /// bytes.
    ///
    /// Added early-exit when entries is empty.
    #[must_use]
    pub fn find(&self, needed: usize) -> Option<u32> {
        if self.entries.is_empty() {
            return None;
        }
        let needed = u16::try_from(needed).unwrap_or(u16::MAX);
        self.entries
            .iter()
            .find(|&(_, &free)| free >= needed)
            .map(|(&block, _)| block)
    }

    /// Number of tracked blocks with free space.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when the map tracks no blocks.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the fork path.
    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.fork.path().to_path_buf()
    }

    /// Writes every changed entry to the fork.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when the fork cannot be read, extended or
    /// written.
    pub fn flush(&mut self) -> Result<(), HeapError> {
        if self.dirty.is_empty() {
            return Ok(());
        }
        let dirty = std::mem::take(&mut self.dirty);
        let mut by_page: BTreeMap<u32, Vec<(u32, u16)>> = BTreeMap::new();
        for block in dirty {
            let page_no = block / FSM_ENTRIES_PER_PAGE as u32;
            let free = self.entries.get(&block).copied().unwrap_or(0);
            by_page.entry(page_no).or_default().push((block, free));
        }
        for (page_no, updates) in by_page {
            let mut page = self.read_fork_page(page_no)?;
            for (block, free) in updates {
                let slot = (block % FSM_ENTRIES_PER_PAGE as u32) as usize;
                let offset = FSM_HEADER_SIZE + slot * 2;
                page.as_bytes_mut()[offset..offset + 2].copy_from_slice(&free.to_le_bytes());
            }
            self.fork.extend_to(u64::from(page_no) + 1)?;
            self.fork.write_block(page_no, &page)?;
        }
        Ok(())
    }

    fn read_fork_page(&mut self, page_no: u32) -> Result<Page, HeapError> {
        let mut page = Page::new();
        if u64::from(page_no) < self.fork.nblocks()? {
            self.fork.read_block(page_no, &mut page)?;
            validate_fork_page(&page)?;
        } else {
            page.as_bytes_mut()[0..4].copy_from_slice(&FSM_MAGIC.to_le_bytes());
            page.as_bytes_mut()[4..8].copy_from_slice(&FSM_VERSION.to_le_bytes());
        }
        Ok(page)
    }
}

fn validate_fork_page(page: &Page) -> Result<(), HeapError> {
    let bytes = page.as_bytes();
    let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if magic != FSM_MAGIC {
        return Err(HeapError::Corrupt(format!(
            "free space map page has magic {magic:#010X}"
        )));
    }
    if version != FSM_VERSION {
        return Err(HeapError::Corrupt(format!(
            "free space map page has version {version}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{FSM_ENTRIES_PER_PAGE, FSM_MAGIC, FreeSpaceMap};
    use crate::error::HeapError;
    use crate::test_support::TempDir;

    #[test]
    fn find_returns_the_first_fitting_block() {
        let dir = TempDir::new("fsm_find");
        let mut fsm = FreeSpaceMap::create(dir.join("rel.fsm")).unwrap();
        fsm.set(0, 10);
        fsm.set(1, 4000);
        fsm.set(2, 2000);
        assert_eq!(fsm.find(100), Some(1));
        assert_eq!(fsm.find(2000), Some(1));
        assert_eq!(fsm.find(4000), Some(1));
        assert_eq!(fsm.find(4001), None);
        assert_eq!(fsm.find(0), Some(0));
    }

    #[test]
    fn set_and_remove_update_the_map() {
        let dir = TempDir::new("fsm_remove");
        let mut fsm = FreeSpaceMap::create(dir.join("rel.fsm")).unwrap();
        fsm.set(7, 123);
        assert_eq!(fsm.get(7), 123);
        assert_eq!(fsm.len(), 1);
        fsm.remove(7);
        assert_eq!(fsm.get(7), 0);
        assert_eq!(fsm.find(1), None);
    }

    #[test]
    fn entries_persist_across_reopen() {
        let dir = TempDir::new("fsm_reopen");
        let path = dir.join("rel.fsm");
        {
            let mut fsm = FreeSpaceMap::create(&path).unwrap();
            fsm.set(0, 100);
            fsm.set(1, 2048);
            fsm.set(FSM_ENTRIES_PER_PAGE as u32, 300);
            fsm.flush().unwrap();
        }
        let fsm = FreeSpaceMap::open_or_create(&path, FSM_ENTRIES_PER_PAGE as u32 + 1).unwrap();
        assert_eq!(fsm.get(0), 100);
        assert_eq!(fsm.get(1), 2048);
        assert_eq!(fsm.get(FSM_ENTRIES_PER_PAGE as u32), 300);
        assert_eq!(fsm.find(2048), Some(1));
    }

    #[test]
    fn opening_ignores_entries_past_the_heap() {
        let dir = TempDir::new("fsm_bounded");
        let path = dir.join("rel.fsm");
        {
            let mut fsm = FreeSpaceMap::create(&path).unwrap();
            fsm.set(0, 10);
            fsm.set(5, 20);
            fsm.flush().unwrap();
        }
        let fsm = FreeSpaceMap::open_or_create(&path, 1).unwrap();
        assert_eq!(fsm.get(0), 10);
        assert_eq!(fsm.get(5), 0);
    }

    #[test]
    fn a_bad_fork_page_is_rejected() {
        let dir = TempDir::new("fsm_corrupt");
        let path = dir.join("rel.fsm");
        {
            let mut fsm = FreeSpaceMap::create(&path).unwrap();
            fsm.set(0, 10);
            fsm.flush().unwrap();
        }
        let mut fork = rusty_storage::RelationFile::open(&path).unwrap();
        let mut page = rusty_storage::Page::new();
        fork.read_block(0, &mut page).unwrap();
        page.as_bytes_mut()[0..4].copy_from_slice(&(FSM_MAGIC ^ 0xFFFF).to_le_bytes());
        fork.write_block(0, &page).unwrap();
        assert!(matches!(
            FreeSpaceMap::open_or_create(&path, 1),
            Err(HeapError::Corrupt(_))
        ));
    }

    #[test]
    fn flush_without_changes_is_a_noop() {
        let dir = TempDir::new("fsm_noop");
        let mut fsm = FreeSpaceMap::create(dir.join("rel.fsm")).unwrap();
        assert!(fsm.is_empty());
        fsm.flush().unwrap();
        assert_eq!(fsm.fork.nblocks().unwrap(), 0);
    }

    #[test]
    fn find_page_searches_categories() {
        let dir = TempDir::new("fsm_category");
        let mut fsm = FreeSpaceMap::create(dir.join("rel.fsm")).unwrap();
        fsm.set(0, 10);
        fsm.set(1, 100);
        fsm.set(2, 1000);
        assert_eq!(fsm.find_page(1), Some(0));
        assert_eq!(fsm.find_page(50), Some(1));
        assert_eq!(fsm.find_page(101), Some(2));
        assert_eq!(fsm.find_page(1001), None);
        fsm.set(1, 4);
        assert_eq!(fsm.find_page(50), Some(2));
        fsm.remove(2);
        assert_eq!(fsm.find_page(500), None);
    }
}
