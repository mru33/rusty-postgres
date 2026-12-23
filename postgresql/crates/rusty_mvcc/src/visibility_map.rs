//! A `VisibilityMap`-style bitmap of all-visible heap blocks.
//!
//! One bit per heap block records that every tuple on the block is visible to
//! all snapshots. Bits are grouped into pages: each stored page is
//! [`PAGE_SIZE`] bytes with a CRC32C of the bit array in its first four bytes
//! and [`VM_BYTES_PER_PAGE`] bytes of bits after it. Pages are persisted
//! through [`rusty_storage::RelationFile`] and verified when the map is
//! opened.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rusty_storage::{PAGE_SIZE, Page, RelationFile, crc32c};

use crate::error::MvccError;

/// Bytes of checksum at the start of every stored page.
pub const VM_CHECKSUM_SIZE: usize = 4;
/// Bytes of bitmap in every stored page.
pub const VM_BYTES_PER_PAGE: usize = PAGE_SIZE - VM_CHECKSUM_SIZE;
/// Heap blocks covered by one bitmap page.
pub const VM_BITS_PER_PAGE: u32 = (VM_BYTES_PER_PAGE * 8) as u32;

/// Persistent all-visible bitmap.
#[derive(Debug)]
pub struct VisibilityMap {
    file: Option<RelationFile>,
    pages: BTreeMap<u32, Box<[u8]>>,
    dirty: BTreeSet<u32>,
    writes: u64,
}

impl VisibilityMap {
    /// Creates an in-memory map.
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            file: None,
            pages: BTreeMap::new(),
            dirty: BTreeSet::new(),
            writes: 0,
        }
    }

    /// Opens (or creates) a map stored at `path` and verifies every checksum.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Corrupt`] when a stored page fails its checksum and
    /// [`MvccError::Io`] when the file cannot be accessed.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, MvccError> {
        let path = path.as_ref().to_path_buf();
        let file = if path.exists() {
            RelationFile::open(&path)?
        } else {
            RelationFile::create(&path)?
        };
        let mut map = Self {
            file: Some(file),
            pages: BTreeMap::new(),
            dirty: BTreeSet::new(),
            writes: 0,
        };
        let blocks = map
            .file
            .as_ref()
            .ok_or_else(|| MvccError::Corrupt("visibility map has no file".into()))?
            .nblocks()?;
        for block in 0..u32::try_from(blocks).unwrap_or(u32::MAX) {
            let mut page = Page::new();
            map.file
                .as_mut()
                .ok_or_else(|| MvccError::Corrupt("visibility map has no file".into()))?
                .read_block(block, &mut page)?;
            let bytes = page.as_bytes();
            let stored = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            let bits = &bytes[VM_CHECKSUM_SIZE..];
            if crc32c(bits) != stored {
                return Err(MvccError::Corrupt(format!(
                    "visibility map page {block} checksum mismatch"
                )));
            }
            map.pages.insert(block, bits.to_vec().into_boxed_slice());
        }
        Ok(map)
    }

    /// Returns the path of the backing file, if any.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.file.as_ref().map(RelationFile::path)
    }

    /// Returns `true` when `block` is marked all-visible.
    #[must_use]
    pub fn is_visible(&self, block: u32) -> bool {
        let page = block / VM_BITS_PER_PAGE;
        let bit = block % VM_BITS_PER_PAGE;
        self.pages.get(&page).is_some_and(|bits| {
            let index = bit as usize;
            bits[index / 8] & (1 << (index % 8)) != 0
        })
    }

    /// Marks `block` all-visible.
    pub fn set_visible(&mut self, block: u32) {
        self.set_bit(block, true);
    }

    /// Clears the all-visible bit of `block`.
    pub fn clear_visible(&mut self, block: u32) {
        self.set_bit(block, false);
    }

    fn set_bit(&mut self, block: u32, visible: bool) {
        let page = block / VM_BITS_PER_PAGE;
        let bit = block % VM_BITS_PER_PAGE;
        let bits = self
            .pages
            .entry(page)
            .or_insert_with(|| vec![0u8; VM_BYTES_PER_PAGE].into_boxed_slice());
        let index = bit as usize;
        let mask = 1 << (index % 8);
        if visible {
            bits[index / 8] |= mask;
        } else {
            bits[index / 8] &= !mask;
        }
        self.dirty.insert(page);
    }

    /// Returns the number of bitmap pages currently cached.
    #[must_use]
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Returns how many pages have been written.
    #[must_use]
    pub fn writes(&self) -> u64 {
        self.writes
    }

    /// Writes dirty pages with their checksums and fsyncs the file.
    ///
    /// # Errors
    ///
    /// Returns any storage I/O error.
    pub fn checkpoint(&mut self) -> Result<(), MvccError> {
        let dirty: Vec<u32> = self.dirty.iter().copied().collect();
        for page_number in dirty {
            let bits = self
                .pages
                .get(&page_number)
                .ok_or_else(|| MvccError::Corrupt(format!("dirty VM page {page_number} missing")))?
                .clone();
            let mut storage_page = Page::new();
            {
                let bytes = storage_page.as_bytes_mut();
                bytes[..VM_CHECKSUM_SIZE].copy_from_slice(&crc32c(&bits).to_le_bytes());
                bytes[VM_CHECKSUM_SIZE..].copy_from_slice(&bits);
            }
            if let Some(file) = &mut self.file {
                file.extend_to(u64::from(page_number) + 1)?;
                file.write_block(page_number, &storage_page)?;
                self.writes += 1;
            }
        }
        if let Some(file) = &mut self.file {
            file.fsync()?;
        }
        self.dirty.clear();
        Ok(())
    }

    /// Re-reads every page from disk, discarding unsaved changes.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Corrupt`] when a page fails its checksum.
    pub fn reload(&mut self) -> Result<(), MvccError> {
        let path = self
            .path()
            .map(Path::to_path_buf)
            .ok_or_else(|| MvccError::Unsupported("visibility map is not file-backed".into()))?;
        let file = RelationFile::open(&path)?;
        self.file = Some(file);
        self.pages.clear();
        self.dirty.clear();
        let blocks = self
            .file
            .as_ref()
            .ok_or_else(|| MvccError::Corrupt("visibility map has no file".into()))?
            .nblocks()?;
        for block in 0..u32::try_from(blocks).unwrap_or(u32::MAX) {
            let mut page = Page::new();
            self.file
                .as_mut()
                .ok_or_else(|| MvccError::Corrupt("visibility map has no file".into()))?
                .read_block(block, &mut page)?;
            let bytes = page.as_bytes();
            let stored = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            let bits = &bytes[VM_CHECKSUM_SIZE..];
            if crc32c(bits) != stored {
                return Err(MvccError::Corrupt(format!(
                    "visibility map page {block} checksum mismatch"
                )));
            }
            self.pages.insert(block, bits.to_vec().into_boxed_slice());
        }
        Ok(())
    }

    /// Truncates the map to `blocks` heap blocks.
    ///
    /// # Errors
    ///
    /// Returns any storage I/O error.
    pub fn truncate(&mut self, blocks: u32) -> Result<(), MvccError> {
        let keep_pages = blocks.div_ceil(VM_BITS_PER_PAGE);
        self.pages.retain(|&page, _| page < keep_pages);
        self.dirty.retain(|&page| page < keep_pages);
        if let Some(file) = &mut self.file {
            file.extend_to(u64::from(keep_pages))?;
            file.fsync()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{VM_BITS_PER_PAGE, VisibilityMap};
    use crate::error::MvccError;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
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
    fn bits_roundtrip_in_memory() {
        let mut map = VisibilityMap::in_memory();
        assert!(!map.is_visible(0));
        map.set_visible(0);
        map.set_visible(7);
        map.set_visible(VM_BITS_PER_PAGE + 3);
        assert!(map.is_visible(0));
        assert!(map.is_visible(7));
        assert!(map.is_visible(VM_BITS_PER_PAGE + 3));
        assert!(!map.is_visible(1));
        assert!(!map.is_visible(VM_BITS_PER_PAGE));
        map.clear_visible(7);
        assert!(!map.is_visible(7));
        assert!(map.is_visible(0));
    }

    #[test]
    fn bits_survive_reopen_across_pages() {
        let dir = TempDir::new("vm_reopen");
        let path = dir.path().join("vm");
        {
            let mut map = VisibilityMap::open(&path).unwrap();
            map.set_visible(0);
            map.set_visible(VM_BITS_PER_PAGE - 1);
            map.set_visible(VM_BITS_PER_PAGE);
            map.set_visible(VM_BITS_PER_PAGE * 2 + 5);
            map.checkpoint().unwrap();
            assert_eq!(map.page_count(), 3);
        }
        let map = VisibilityMap::open(&path).unwrap();
        assert!(map.is_visible(0));
        assert!(map.is_visible(VM_BITS_PER_PAGE - 1));
        assert!(map.is_visible(VM_BITS_PER_PAGE));
        assert!(map.is_visible(VM_BITS_PER_PAGE * 2 + 5));
        assert!(!map.is_visible(1));
        assert!(!map.is_visible(VM_BITS_PER_PAGE + 1));
    }

    #[test]
    fn uncheckpointed_bits_are_lost() {
        let dir = TempDir::new("vm_crash");
        let path = dir.path().join("vm");
        {
            let mut map = VisibilityMap::open(&path).unwrap();
            map.set_visible(3);
        }
        let map = VisibilityMap::open(&path).unwrap();
        assert!(!map.is_visible(3));
    }

    #[test]
    fn corrupt_page_is_reported() {
        let dir = TempDir::new("vm_corrupt");
        let path = dir.path().join("vm");
        {
            let mut map = VisibilityMap::open(&path).unwrap();
            map.set_visible(1);
            map.checkpoint().unwrap();
        }
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[super::VM_CHECKSUM_SIZE] ^= 0xFF;
        std::fs::write(&path, bytes).unwrap();
        assert!(matches!(
            VisibilityMap::open(&path),
            Err(MvccError::Corrupt(_))
        ));
    }

    #[test]
    fn truncate_drops_high_pages() {
        let dir = TempDir::new("vm_truncate");
        let path = dir.path().join("vm");
        let mut map = VisibilityMap::open(&path).unwrap();
        map.set_visible(1);
        map.set_visible(VM_BITS_PER_PAGE + 1);
        map.checkpoint().unwrap();
        map.truncate(1).unwrap();
        assert!(map.is_visible(1));
        assert!(!map.is_visible(VM_BITS_PER_PAGE + 1));
    }
}
