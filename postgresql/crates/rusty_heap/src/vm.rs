//! The visibility map.
//!
//! PostgreSQL's visibility map has one bit per heap page for "all tuples are
//! visible to every snapshot" and another for "the page contains no dead
//! tuples". The heap uses the all-visible bit to let index-only scans skip the
//! heap.
//!
//! The map is persisted in a `*.vm` fork. Every fork page starts with a 16-byte
//! header (magic, version, CRC32C and a reserved word) followed by one bit per
//! heap page, so a fork page covers 65408 heap blocks. The CRC is computed over
//! the whole page with the CRC field zeroed. Pages are written on demand by
//! [`VisibilityMap::flush`] and at the end of vacuum.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rusty_storage::{PAGE_SIZE, Page, RelationFile, StorageError, crc32c};

use crate::error::HeapError;

/// Magic number at the start of every visibility map page (`b"RVVM"`).
pub const VM_MAGIC: u32 = 0x4D56_5652;
/// Current visibility map format version.
pub const VM_VERSION: u32 = 1;
/// Size of the per-page visibility map header in bytes.
pub const VM_HEADER_SIZE: usize = 16;
/// Number of heap page bits stored in one visibility map page.
pub const VM_BITS_PER_PAGE: usize = (PAGE_SIZE - VM_HEADER_SIZE) * 8;

/// An immutable view of the all-visible bits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VisibilitySnapshot {
    all_visible: BTreeSet<u32>,
}

impl VisibilitySnapshot {
    /// Returns whether `block` is marked all-visible.
    #[must_use]
    pub fn is_visible(&self, block: u32) -> bool {
        self.all_visible.contains(&block)
    }

    /// Number of all-visible blocks.
    #[must_use]
    pub fn len(&self) -> usize {
        self.all_visible.len()
    }

    /// Returns `true` when no block is marked all-visible.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.all_visible.is_empty()
    }
}

/// The visibility map of one heap relation, optionally backed by a fork.
#[derive(Debug)]
pub struct VisibilityMap {
    all_visible: BTreeSet<u32>,
    fork: Option<RelationFile>,
    dirty: BTreeSet<u32>,
}

impl Default for VisibilityMap {
    fn default() -> Self {
        Self::new()
    }
}

impl VisibilityMap {
    /// Creates an empty, memory-only map.
    #[must_use]
    pub fn new() -> Self {
        Self {
            all_visible: BTreeSet::new(),
            fork: None,
            dirty: BTreeSet::new(),
        }
    }

    /// Creates an empty map backed by a new fork at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when the fork cannot be created.
    pub fn create(path: impl AsRef<Path>) -> Result<Self, HeapError> {
        Ok(Self {
            all_visible: BTreeSet::new(),
            fork: Some(RelationFile::create(path)?),
            dirty: BTreeSet::new(),
        })
    }

    /// Opens the fork at `path`, creating it when it is missing, and loads the
    /// bits of blocks below `heap_blocks`.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] for an unreadable fork and
    /// [`HeapError::Corrupt`] for a bad magic number, version or checksum.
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
            all_visible: BTreeSet::new(),
            fork: Some(fork),
            dirty: BTreeSet::new(),
        };
        let stored = map
            .fork
            .as_ref()
            .map(RelationFile::nblocks)
            .transpose()?
            .unwrap_or(0);
        let wanted = u64::from(heap_blocks).div_ceil(VM_BITS_PER_PAGE as u64);
        for page_no in 0..stored.min(wanted) {
            let page_no = u32::try_from(page_no).map_err(|_| HeapError::TooLarge)?;
            let mut page = Page::new();
            map.fork
                .as_mut()
                .ok_or_else(|| HeapError::Corrupt("visibility map fork disappeared".into()))?
                .read_block(page_no, &mut page)?;
            validate_page(&page)?;
            let base = page_no
                .checked_mul(VM_BITS_PER_PAGE as u32)
                .ok_or(HeapError::TooLarge)?;
            for bit in 0..VM_BITS_PER_PAGE {
                let block = base.checked_add(bit as u32).ok_or(HeapError::TooLarge)?;
                if block >= heap_blocks {
                    break;
                }
                if page_bit(&page, bit) {
                    map.all_visible.insert(block);
                }
            }
        }
        Ok(map)
    }

    /// Returns an immutable snapshot of the bits.
    #[must_use]
    pub fn snapshot(&self) -> VisibilitySnapshot {
        VisibilitySnapshot {
            all_visible: self.all_visible.clone(),
        }
    }

    /// Marks `block` as all-visible.
    pub fn set_visible(&mut self, block: u32) {
        self.all_visible.insert(block);
        self.dirty.insert(block);
    }

    /// Clears the all-visible bit of `block`.
    pub fn clear(&mut self, block: u32) {
        self.all_visible.remove(&block);
        self.dirty.insert(block);
    }

    /// Returns whether `block` is marked all-visible.
    #[must_use]
    pub fn is_visible(&self, block: u32) -> bool {
        self.all_visible.contains(&block)
    }

    /// Number of all-visible blocks.
    #[must_use]
    pub fn len(&self) -> usize {
        self.all_visible.len()
    }

    /// Returns `true` when no block is marked all-visible.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.all_visible.is_empty()
    }

    /// Returns the fork path, if the map is file-backed.
    #[must_use]
    pub fn path(&self) -> Option<PathBuf> {
        self.fork.as_ref().map(|fork| fork.path().to_path_buf())
    }

    /// Writes every dirty page to the fork.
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
        let Some(fork) = self.fork.as_mut() else {
            return Ok(());
        };
        let mut pages: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for block in dirty {
            let page_no = block / VM_BITS_PER_PAGE as u32;
            let bit = (block % VM_BITS_PER_PAGE as u32) as usize;
            pages
                .entry(page_no)
                .or_default()
                .push(u32::try_from(bit).unwrap_or(u32::MAX));
        }
        for (page_no, bits) in pages {
            let mut page = Page::new();
            if u64::from(page_no) < fork.nblocks()? {
                fork.read_block(page_no, &mut page)?;
                validate_page(&page)?;
            } else {
                init_page(&mut page);
            }
            for bit in bits {
                let bit = bit as usize;
                let visible = self
                    .all_visible
                    .contains(&(page_no * VM_BITS_PER_PAGE as u32 + bit as u32));
                set_page_bit(&mut page, bit, visible);
            }
            finish_page(&mut page);
            fork.extend_to(u64::from(page_no) + 1)?;
            fork.write_block(page_no, &page)?;
        }
        Ok(())
    }
}

fn init_page(page: &mut Page) {
    page.as_bytes_mut().fill(0);
    page.as_bytes_mut()[0..4].copy_from_slice(&VM_MAGIC.to_le_bytes());
    page.as_bytes_mut()[4..8].copy_from_slice(&VM_VERSION.to_le_bytes());
}

fn finish_page(page: &mut Page) {
    page.as_bytes_mut()[8..12].fill(0);
    let crc = crc32c(page.as_bytes());
    page.as_bytes_mut()[8..12].copy_from_slice(&crc.to_le_bytes());
}

fn validate_page(page: &Page) -> Result<(), HeapError> {
    let bytes = page.as_bytes();
    let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let stored = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if magic != VM_MAGIC {
        return Err(HeapError::Corrupt(format!(
            "visibility map page has magic {magic:#010X}"
        )));
    }
    if version != VM_VERSION {
        return Err(HeapError::Corrupt(format!(
            "visibility map page has version {version}"
        )));
    }
    let mut checked = *page.as_bytes();
    checked[8..12].fill(0);
    let actual = crc32c(&checked);
    if actual != stored {
        return Err(HeapError::Corrupt(format!(
            "visibility map page checksum mismatch: stored {stored:#010X}, computed {actual:#010X}"
        )));
    }
    Ok(())
}

fn page_bit(page: &Page, bit: usize) -> bool {
    let byte = VM_HEADER_SIZE + bit / 8;
    page.as_bytes()[byte] & (1 << (bit % 8)) != 0
}

fn set_page_bit(page: &mut Page, bit: usize, value: bool) {
    let byte = VM_HEADER_SIZE + bit / 8;
    let mask = 1u8 << (bit % 8);
    if value {
        page.as_bytes_mut()[byte] |= mask;
    } else {
        page.as_bytes_mut()[byte] &= !mask;
    }
}

#[cfg(test)]
mod tests {
    use super::{VM_BITS_PER_PAGE, VM_MAGIC, VisibilityMap, page_bit, set_page_bit};
    use crate::error::HeapError;
    use crate::test_support::TempDir;
    use rusty_storage::{Page, RelationFile};

    #[test]
    fn set_clear_and_query_bits() {
        let mut map = VisibilityMap::new();
        assert!(map.is_empty());
        map.set_visible(3);
        map.set_visible(7);
        map.set_visible(3);
        assert!(map.is_visible(3));
        assert!(map.is_visible(7));
        assert!(!map.is_visible(4));
        assert_eq!(map.len(), 2);
        map.clear(3);
        assert!(!map.is_visible(3));
        assert_eq!(map.len(), 1);
        assert_eq!(map.snapshot().len(), 1);
    }

    #[test]
    fn bits_persist_across_reopen() {
        let dir = TempDir::new("vm_reopen");
        let path = dir.join("rel.vm");
        {
            let mut map = VisibilityMap::create(&path).unwrap();
            map.set_visible(0);
            map.set_visible(VM_BITS_PER_PAGE as u32 + 5);
            map.flush().unwrap();
        }
        let map = VisibilityMap::open_or_create(&path, VM_BITS_PER_PAGE as u32 + 6).unwrap();
        assert!(map.is_visible(0));
        assert!(map.is_visible(VM_BITS_PER_PAGE as u32 + 5));
        assert!(!map.is_visible(1));
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn clearing_a_bit_is_persisted() {
        let dir = TempDir::new("vm_clear");
        let path = dir.join("rel.vm");
        {
            let mut map = VisibilityMap::create(&path).unwrap();
            map.set_visible(2);
            map.flush().unwrap();
            map.clear(2);
            map.flush().unwrap();
        }
        let map = VisibilityMap::open_or_create(&path, 8).unwrap();
        assert!(!map.is_visible(2));
    }

    #[test]
    fn a_corrupt_page_is_rejected_on_open() {
        let dir = TempDir::new("vm_corrupt");
        let path = dir.join("rel.vm");
        {
            let mut map = VisibilityMap::create(&path).unwrap();
            map.set_visible(1);
            map.flush().unwrap();
        }
        let mut fork = RelationFile::open(&path).unwrap();
        let mut page = Page::new();
        fork.read_block(0, &mut page).unwrap();
        let byte = page.as_bytes()[super::VM_HEADER_SIZE];
        page.as_bytes_mut()[super::VM_HEADER_SIZE] = byte ^ 0xFF;
        fork.write_block(0, &page).unwrap();
        assert!(matches!(
            VisibilityMap::open_or_create(&path, 8),
            Err(HeapError::Corrupt(_))
        ));
    }

    #[test]
    fn a_bad_magic_is_rejected() {
        let dir = TempDir::new("vm_magic");
        let path = dir.join("rel.vm");
        {
            let mut map = VisibilityMap::create(&path).unwrap();
            map.set_visible(1);
            map.flush().unwrap();
        }
        let mut fork = RelationFile::open(&path).unwrap();
        let mut page = Page::new();
        fork.read_block(0, &mut page).unwrap();
        page.as_bytes_mut()[0..4].copy_from_slice(&(VM_MAGIC ^ 0xFFFF).to_le_bytes());
        fork.write_block(0, &page).unwrap();
        assert!(matches!(
            VisibilityMap::open_or_create(&path, 8),
            Err(HeapError::Corrupt(_))
        ));
    }

    #[test]
    fn bit_helpers_roundtrip() {
        let mut page = Page::new();
        page.as_bytes_mut().fill(0);
        for bit in [0usize, 1, 7, 8, 4096] {
            set_page_bit(&mut page, bit, true);
            assert!(page_bit(&page, bit));
            set_page_bit(&mut page, bit, false);
            assert!(!page_bit(&page, bit));
        }
    }

    #[test]
    fn flush_without_changes_is_a_noop() {
        let dir = TempDir::new("vm_noop");
        let mut map = VisibilityMap::create(dir.join("rel.vm")).unwrap();
        map.flush().unwrap();
        assert_eq!(map.path(), Some(dir.join("rel.vm")));
    }
}
