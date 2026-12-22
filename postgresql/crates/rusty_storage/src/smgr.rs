//! Relation files split into 1 GiB segments.
//!
//! A [`RelationFile`] stores a relation as a sequence of segment files, each
//! holding at most [`RELSEG_SIZE`] blocks of [`PAGE_SIZE`] bytes. Segment 0 is
//! the bare relation path, segment `n > 0` is the same path with `.{n}`
//! appended, exactly like PostgreSQL's `base/.../relfilenode` layout.
//!
//! Descriptors are opened through [`rusty_sys`] and owned by [`std::fs::File`],
//! which closes them through an `OwnedFd` on drop. Durability (`fsync`,
//! `fdatasync`) and extension (`ftruncate`) also go through `rusty_sys`;
//! positioned reads and writes use the safe [`FileExt`](std::os::unix::fs::FileExt)
//! methods because `rusty_sys` does not expose `pread`/`pwrite` yet.

use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use rusty_sys::{O_CLOEXEC, O_CREAT, O_RDWR, O_TRUNC, fdatasync, fsync, ftruncate, open_path};

use crate::error::StorageError;
use crate::page::{PAGE_SIZE, Page};

/// Number of blocks in one relation segment (128 Ki blocks = 1 GiB).
pub const RELSEG_SIZE: u32 = 128 * 1024;

/// Size of one relation segment in bytes (1 GiB).
pub const RELSEG_SIZE_BYTES: u64 = RELSEG_SIZE as u64 * PAGE_SIZE as u64;

/// Returns the segment number that stores `block`.
#[must_use]
pub fn segment_number(block: u32) -> u32 {
    block / RELSEG_SIZE
}

/// Returns the block's offset within its segment.
#[must_use]
pub fn block_in_segment(block: u32) -> u32 {
    block % RELSEG_SIZE
}

/// Returns the path of `segment` for a relation rooted at `base`.
#[must_use]
pub fn segment_path(base: &Path, segment: u32) -> PathBuf {
    if segment == 0 {
        return base.to_path_buf();
    }
    let mut name = base.as_os_str().to_os_string();
    name.push(format!(".{segment}"));
    PathBuf::from(name)
}

/// A relation stored as one or more segment files.
///
/// Segments are opened lazily and cached; dropping the relation closes every
/// descriptor exactly once.
#[derive(Debug)]
pub struct RelationFile {
    base: PathBuf,
    segments: BTreeMap<u32, File>,
}

impl RelationFile {
    /// Creates (or truncates) a relation at `base`.
    ///
    /// Only segment 0 is created; further segments appear on demand. Use a
    /// fresh path when the old segment files must not survive.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the file cannot be opened.
    pub fn create(base: impl AsRef<Path>) -> Result<Self, StorageError> {
        let base = base.as_ref().to_path_buf();
        let fd = open_path(&base, O_RDWR | O_CREAT | O_TRUNC | O_CLOEXEC, 0o600)?;
        let mut segments = BTreeMap::new();
        segments.insert(0, File::from(fd));
        Ok(Self { base, segments })
    }

    /// Opens an existing relation at `base`.
    ///
    /// Segments are discovered by probing `base`, `base.1`, `base.2`, ... until
    /// the first missing file.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when no segment exists or a segment cannot
    /// be opened.
    pub fn open(base: impl AsRef<Path>) -> Result<Self, StorageError> {
        let base = base.as_ref().to_path_buf();
        let mut segments = BTreeMap::new();
        let mut segment = 0u32;
        loop {
            let path = segment_path(&base, segment);
            match open_path(&path, O_RDWR | O_CLOEXEC, 0) {
                Ok(fd) => {
                    segments.insert(segment, File::from(fd));
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => break,
                Err(err) => return Err(StorageError::Io(err)),
            }
            segment += 1;
        }
        if segments.is_empty() {
            return Err(StorageError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                format!("relation file {} not found", base.display()),
            )));
        }
        Ok(Self { base, segments })
    }

    /// Returns the relation's base path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.base
    }

    /// Returns the number of currently open segments.
    #[must_use]
    pub fn segment_count(&self) -> usize {
        self.segments.len()
    }

    fn ensure_segment(&mut self, segment: u32) -> Result<&File, StorageError> {
        use std::collections::btree_map::Entry;
        match self.segments.entry(segment) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => {
                let path = segment_path(&self.base, segment);
                let fd = open_path(&path, O_RDWR | O_CREAT | O_CLOEXEC, 0o600)?;
                Ok(entry.insert(File::from(fd)))
            }
        }
    }

    /// Reads `block` into `page`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the block is past the end of the file
    /// or the read fails.
    pub fn read_block(&mut self, block: u32, page: &mut Page) -> Result<(), StorageError> {
        let file = self.ensure_segment(segment_number(block))?;
        let offset = u64::from(block_in_segment(block)) * PAGE_SIZE as u64;
        file.read_exact_at(page.as_bytes_mut(), offset)?;
        Ok(())
    }

    /// Writes `page` to `block`, extending the segment if necessary.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the write fails.
    pub fn write_block(&mut self, block: u32, page: &Page) -> Result<(), StorageError> {
        let file = self.ensure_segment(segment_number(block))?;
        let offset = u64::from(block_in_segment(block)) * PAGE_SIZE as u64;
        file.write_all_at(page.as_bytes(), offset)?;
        Ok(())
    }

    /// Grows (or shrinks) the relation so it holds exactly `nblocks` blocks.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when a segment cannot be created or
    /// truncated.
    pub fn extend_to(&mut self, nblocks: u64) -> Result<(), StorageError> {
        if nblocks == 0 {
            return Ok(());
        }
        let last_segment = ((nblocks - 1) / u64::from(RELSEG_SIZE)) as u32;
        for segment in 0..=last_segment {
            let start = u64::from(segment) * u64::from(RELSEG_SIZE);
            let blocks_in_segment = (nblocks - start).min(u64::from(RELSEG_SIZE));
            let length = blocks_in_segment * PAGE_SIZE as u64;
            let file = self.ensure_segment(segment)?;
            ftruncate(file.as_raw_fd(), length as i64)?;
        }
        Ok(())
    }

    /// Appends `blocks` blocks and returns the new block count.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the relation size overflows or the
    /// extension fails.
    pub fn extend(&mut self, blocks: u32) -> Result<u64, StorageError> {
        let current = self.nblocks()?;
        let new = current.checked_add(u64::from(blocks)).ok_or_else(|| {
            StorageError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "relation size overflow",
            ))
        })?;
        self.extend_to(new)?;
        Ok(new)
    }

    /// Returns the relation size in blocks.
    ///
    /// The size is the highest occupied block across all segments, so a sparse
    /// hole below the last segment is counted in the address space.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when a segment cannot be inspected, and
    /// [`StorageError::Corrupt`] when a segment length is not a whole number of
    /// pages.
    pub fn nblocks(&self) -> Result<u64, StorageError> {
        let mut end = 0u64;
        for (&segment, file) in &self.segments {
            let length = file.metadata()?.len();
            if length == 0 {
                continue;
            }
            if length % PAGE_SIZE as u64 != 0 {
                return Err(StorageError::Corrupt(format!(
                    "segment {segment} length {length} is not a multiple of the page size"
                )));
            }
            let blocks = length / PAGE_SIZE as u64;
            end = end.max(u64::from(segment) * u64::from(RELSEG_SIZE) + blocks);
        }
        Ok(end)
    }

    /// Flushes every segment's data and metadata to stable storage.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when a sync fails.
    pub fn fsync(&mut self) -> Result<(), StorageError> {
        for file in self.segments.values() {
            fsync(file.as_raw_fd())?;
        }
        Ok(())
    }

    /// Flushes every segment's data (but not necessarily metadata) to stable
    /// storage.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when a sync fails.
    pub fn fdatasync(&mut self) -> Result<(), StorageError> {
        for file in self.segments.values() {
            fdatasync(file.as_raw_fd())?;
        }
        Ok(())
    }
}

impl Drop for RelationFile {
    fn drop(&mut self) {
        // Each `File` owns its descriptor through an `OwnedFd`; clearing the
        // map closes every segment exactly once.
        self.segments.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        RELSEG_SIZE, RELSEG_SIZE_BYTES, RelationFile, block_in_segment, segment_number,
        segment_path,
    };
    use crate::error::StorageError;
    use crate::page::Page;
    use crate::test_support::TempDir;
    use std::path::{Path, PathBuf};

    #[test]
    fn segment_mapping_is_one_gib() {
        assert_eq!(RELSEG_SIZE, 128 * 1024);
        assert_eq!(RELSEG_SIZE_BYTES, 1024 * 1024 * 1024);
        assert_eq!(segment_number(0), 0);
        assert_eq!(segment_number(RELSEG_SIZE - 1), 0);
        assert_eq!(segment_number(RELSEG_SIZE), 1);
        assert_eq!(segment_number(RELSEG_SIZE + 7), 1);
        assert_eq!(block_in_segment(RELSEG_SIZE + 7), 7);
        assert_eq!(
            segment_path(Path::new("base/123"), 0),
            PathBuf::from("base/123")
        );
        assert_eq!(
            segment_path(Path::new("base/123"), 2),
            PathBuf::from("base/123.2")
        );
    }

    #[test]
    fn create_extend_write_read_roundtrip() {
        let dir = TempDir::new("smgr_roundtrip");
        let path = dir.join("rel");
        let mut rel = RelationFile::create(&path).unwrap();
        assert_eq!(rel.nblocks().unwrap(), 0);
        assert_eq!(rel.segment_count(), 1);

        rel.extend_to(2).unwrap();
        assert_eq!(rel.nblocks().unwrap(), 2);

        let mut page = Page::new();
        page.init();
        page.set_lsn(0x1234_5678);
        page.set_prune_xid(9);
        rel.write_block(0, &page).unwrap();

        let mut read = Page::new();
        rel.read_block(0, &mut read).unwrap();
        assert_eq!(read.lsn(), 0x1234_5678);
        assert_eq!(read.prune_xid(), 9);
        assert_eq!(read.lower(), page.lower());
    }

    #[test]
    fn extend_appends_blocks_and_reports_new_size() {
        let dir = TempDir::new("smgr_extend");
        let path = dir.join("rel");
        let mut rel = RelationFile::create(&path).unwrap();
        assert_eq!(rel.extend(3).unwrap(), 3);
        assert_eq!(rel.extend(2).unwrap(), 5);
        assert_eq!(rel.nblocks().unwrap(), 5);
    }

    #[test]
    fn fsync_and_fdatasync_succeed() {
        let dir = TempDir::new("smgr_sync");
        let path = dir.join("rel");
        let mut rel = RelationFile::create(&path).unwrap();
        rel.extend_to(1).unwrap();
        rel.write_block(0, &Page::new()).unwrap();
        rel.fsync().unwrap();
        rel.fdatasync().unwrap();
    }

    #[test]
    fn reading_past_eof_is_an_io_error() {
        let dir = TempDir::new("smgr_eof");
        let path = dir.join("rel");
        let mut rel = RelationFile::create(&path).unwrap();
        rel.extend_to(1).unwrap();
        let mut page = Page::new();
        assert!(matches!(
            rel.read_block(5, &mut page),
            Err(StorageError::Io(_))
        ));
    }

    #[test]
    fn opening_a_missing_relation_is_an_io_error() {
        let dir = TempDir::new("smgr_missing");
        let path = dir.join("does_not_exist");
        assert!(matches!(
            RelationFile::open(&path),
            Err(StorageError::Io(_))
        ));
    }

    #[test]
    fn blocks_past_the_first_segment_go_to_suffixed_files() {
        let dir = TempDir::new("smgr_segments");
        let path = dir.join("rel");
        let mut rel = RelationFile::create(&path).unwrap();

        // Writing the first block of segment 1 only creates a one-page `.1`
        // file; it does not allocate the full gigabyte.
        rel.write_block(RELSEG_SIZE, &Page::new()).unwrap();
        assert!(dir.join("rel.1").exists());
        assert_eq!(
            std::fs::metadata(dir.join("rel.1")).unwrap().len(),
            crate::page::PAGE_SIZE as u64
        );
        assert_eq!(rel.nblocks().unwrap(), u64::from(RELSEG_SIZE) + 1);
    }

    #[test]
    fn reopen_reads_previously_written_blocks() {
        let dir = TempDir::new("smgr_reopen");
        let path = dir.join("rel");
        let mut page = Page::new();
        page.init();
        page.set_lsn(77);
        {
            let mut rel = RelationFile::create(&path).unwrap();
            rel.extend_to(1).unwrap();
            rel.write_block(0, &page).unwrap();
            rel.fsync().unwrap();
        }
        let mut rel = RelationFile::open(&path).unwrap();
        assert_eq!(rel.nblocks().unwrap(), 1);
        let mut read = Page::new();
        rel.read_block(0, &mut read).unwrap();
        assert_eq!(read.lsn(), 77);
    }
}
