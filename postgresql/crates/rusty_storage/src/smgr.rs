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
use std::fmt;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use rusty_sys::{
    O_CLOEXEC, O_CREAT, O_RDWR, O_TRUNC, POSIX_FADV_DONTNEED, POSIX_FADV_WILLNEED, fadvise,
    open_path,
};

use crate::async_io::AsyncIo;
use crate::disk::{Disk, FileDisk};
use crate::error::StorageError;
use crate::page::{PAGE_SIZE, Page};

/// Number of blocks in one relation segment (128 Ki blocks = 1 GiB).
pub const RELSEG_SIZE: u32 = 128 * 1024;

/// Size of one relation segment in bytes (1 GiB).
pub const RELSEG_SIZE_BYTES: u64 = RELSEG_SIZE as u64 * PAGE_SIZE as u64;

const POSIX_FADV_NORMAL: i32 = 0;
const POSIX_FADV_SEQUENTIAL: i32 = 2;

/// Page-cache advice applied to relation reads and writes.
///
/// The default is [`CacheAdvice::Normal`], which leaves the kernel's default
/// caching policy in place. Advice is a hint: a failing `fadvise` call never
/// fails the relation I/O, but the failure is counted in
/// [`RelationFile::advice_failures`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CacheAdvice {
    /// Use the kernel's default policy.
    #[default]
    Normal,
    /// Expect mostly sequential access.
    Sequential,
    /// The pages will be needed soon.
    WillNeed,
    /// The pages are no longer needed.
    DontNeed,
}

impl CacheAdvice {
    fn as_posix(self) -> i32 {
        match self {
            Self::Normal => POSIX_FADV_NORMAL,
            Self::Sequential => POSIX_FADV_SEQUENTIAL,
            Self::WillNeed => POSIX_FADV_WILLNEED,
            Self::DontNeed => POSIX_FADV_DONTNEED,
        }
    }

    /// Returns a short stable name for diagnostics.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Sequential => "sequential",
            Self::WillNeed => "will-need",
            Self::DontNeed => "dont-need",
        }
    }
}

impl fmt::Display for CacheAdvice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether relation data files use `O_DIRECT`.
///
/// The default is [`DataFileMode::Buffered`]. In [`DataFileMode::Direct`] mode,
/// opens are retried without `O_DIRECT` when the filesystem rejects it, and a
/// rejected direct read or write switches the relation to buffered I/O.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DataFileMode {
    /// Use the page cache.
    #[default]
    Buffered,
    /// Use `O_DIRECT` with page-aligned buffers where the filesystem allows it.
    Direct,
}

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

fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

fn open_relation_segment(
    path: &Path,
    flags: i32,
    mode: DataFileMode,
    fallback: &mut bool,
) -> io::Result<Box<dyn Disk>> {
    if mode == DataFileMode::Direct && !*fallback {
        match open_path(path, flags | O_DIRECT, 0o600) {
            Ok(fd) => return Ok(Box::new(FileDisk::from_file(File::from(fd)))),
            Err(_) => *fallback = true,
        }
    }
    let fd = open_path(path, flags, 0o600)?;
    Ok(Box::new(FileDisk::from_file(File::from(fd))))
}

fn is_direct_io_unsupported(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(22 | 95))
        || matches!(
            err.kind(),
            io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
        )
}

fn read_exact_disk(disk: &mut dyn Disk, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        match disk.read_at(buf, offset)? {
            0 => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "short disk read",
                ));
            }
            read => {
                offset += read as u64;
                let (_, rest) = buf.split_at_mut(read);
                buf = rest;
            }
        }
    }
    Ok(())
}

fn write_all_disk(disk: &mut dyn Disk, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        match disk.write_at(buf, offset)? {
            0 => return Err(io::Error::new(io::ErrorKind::WriteZero, "short disk write")),
            written => {
                offset += written as u64;
                buf = &buf[written..];
            }
        }
    }
    Ok(())
}

/// A relation stored as one or more segment files.
///
/// Segments are opened lazily and cached; dropping the relation closes every
/// descriptor exactly once.
#[derive(Debug)]
pub struct RelationFile {
    base: PathBuf,
    segments: Vec<Option<Box<dyn Disk>>>,
    /// Last known length of each segment in bytes.
    ///
    /// The cache is populated lazily from [`Disk::size`] and updated by every
    /// truncate/extension this relation performs.  It lets the write path skip
    /// a size query (an `fstat` on file-backed disks) for the common case of
    /// overwriting an already-allocated block.  A stale value can only
    /// under-estimate the real length; the extension path re-queries before
    /// truncating, and `pwrite` itself extends a short file, so correctness of
    /// the written block never depends on the cache being exact.
    known_sizes: Vec<Option<u64>>,
    advice: CacheAdvice,
    advice_calls: u64,
    advice_failures: u64,
    directory_syncs: u64,
    mode: DataFileMode,
    direct_fallback: bool,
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
        Self::create_with_mode(base, DataFileMode::Buffered)
    }

    /// Creates (or truncates) a relation with an explicit data-file mode.
    ///
    /// When `mode` is [`DataFileMode::Direct`] and `O_DIRECT` is rejected, the
    /// file is reopened buffered and [`direct_fallback`](Self::direct_fallback)
    /// reports `true`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the file cannot be opened.
    pub fn create_with_mode(
        base: impl AsRef<Path>,
        mode: DataFileMode,
    ) -> Result<Self, StorageError> {
        let base = base.as_ref().to_path_buf();
        let mut fallback = false;
        let fd = open_relation_segment(
            &base,
            O_RDWR | O_CREAT | O_TRUNC | O_CLOEXEC,
            mode,
            &mut fallback,
        )?;
        fsync_directory(parent_dir(&base))?;
        let mut segments = Vec::with_capacity(1);
        segments.push(Some(fd));
        // O_TRUNC above guarantees the fresh segment is empty.
        let known_sizes = vec![Some(0)];
        Ok(Self {
            base,
            segments,
            known_sizes,
            advice: CacheAdvice::Normal,
            advice_calls: 0,
            advice_failures: 0,
            directory_syncs: 1,
            mode,
            direct_fallback: fallback,
        })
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
        Self::open_with_mode(base, DataFileMode::Buffered)
    }

    /// Opens an existing relation with an explicit data-file mode.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when no segment exists or a segment cannot
    /// be opened.
    pub fn open_with_mode(
        base: impl AsRef<Path>,
        mode: DataFileMode,
    ) -> Result<Self, StorageError> {
        let base = base.as_ref().to_path_buf();
        let mut segments = Vec::new();
        let mut segment = 0u32;
        let mut fallback = false;
        loop {
            let path = segment_path(&base, segment);
            match open_relation_segment(&path, O_RDWR | O_CLOEXEC, mode, &mut fallback) {
                Ok(fd) => {
                    if segments.len() <= segment as usize {
                        segments.resize_with(segment as usize + 1, || None);
                    }
                    segments[segment as usize] = Some(fd);
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => break,
                Err(err) => return Err(StorageError::Io(err)),
            }
            segment += 1;
        }
        if segments.is_empty() || segments[0].is_none() {
            return Err(StorageError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                format!("relation file {} not found", base.display()),
            )));
        }
        Ok(Self {
            base,
            segments,
            known_sizes: Vec::new(),
            advice: CacheAdvice::Normal,
            advice_calls: 0,
            advice_failures: 0,
            directory_syncs: 0,
            mode,
            direct_fallback: fallback,
        })
    }

    /// Returns the data-file mode.
    #[must_use]
    pub fn data_file_mode(&self) -> DataFileMode {
        self.mode
    }

    /// Returns `true` when direct mode was requested but buffered I/O is used.
    #[must_use]
    pub fn direct_fallback(&self) -> bool {
        self.direct_fallback
    }

    fn direct_active(&self) -> bool {
        self.mode == DataFileMode::Direct && !self.direct_fallback
    }

    /// Builds a relation around a caller-supplied segment-0 disk.
    ///
    /// This keeps the default constructors on [`FileDisk`] while letting tests
    /// place a [`crate::disk::MemoryDisk`] or [`crate::disk::FaultyDisk`]
    /// underneath the same relation code.
    #[must_use]
    pub fn with_disk(base: impl AsRef<Path>, disk: Box<dyn Disk>) -> Self {
        let mut segments = Vec::with_capacity(1);
        segments.push(Some(disk));
        Self {
            base: base.as_ref().to_path_buf(),
            segments,
            known_sizes: Vec::new(),
            advice: CacheAdvice::Normal,
            advice_calls: 0,
            advice_failures: 0,
            directory_syncs: 0,
            mode: DataFileMode::Buffered,
            direct_fallback: false,
        }
    }

    /// Returns one segment's disk, if it is open.
    #[must_use]
    pub fn segment_disk(&self, segment: u32) -> Option<&dyn Disk> {
        self.segments
            .get(segment as usize)
            .and_then(|disk| disk.as_deref())
    }

    /// Returns the relation's base path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.base
    }

    /// Returns the number of currently open segments.
    #[must_use]
    pub fn segment_count(&self) -> usize {
        self.segments.iter().filter(|disk| disk.is_some()).count()
    }

    /// Returns the page-cache advice applied to reads and writes.
    #[must_use]
    pub fn cache_advice(&self) -> CacheAdvice {
        self.advice
    }

    /// Sets the page-cache advice applied to future reads and writes.
    pub fn set_cache_advice(&mut self, advice: CacheAdvice) {
        self.advice = advice;
    }

    /// Returns a relation with `advice` installed.
    #[must_use]
    pub fn with_cache_advice(mut self, advice: CacheAdvice) -> Self {
        self.advice = advice;
        self
    }

    /// Returns how many `fadvise` calls have been made.
    #[must_use]
    pub fn advice_calls(&self) -> u64 {
        self.advice_calls
    }

    /// Returns how many `fadvise` calls failed.
    #[must_use]
    pub fn advice_failures(&self) -> u64 {
        self.advice_failures
    }

    /// Returns how many directory `fsync` calls this relation performed.
    #[must_use]
    pub fn directory_syncs(&self) -> u64 {
        self.directory_syncs
    }

    fn ensure_segment(&mut self, segment: u32) -> Result<&mut Box<dyn Disk>, StorageError> {
        let idx = segment as usize;
        if self.segments.len() <= idx {
            self.segments.resize_with(idx + 1, || None);
        }
        if self.segments[idx].is_none() {
            let path = segment_path(&self.base, segment);
            let mode = self.mode;
            let previous_fallback = self.direct_fallback;
            let mut fallback = previous_fallback;
            let disk = open_relation_segment(
                &path,
                O_RDWR | O_CREAT | O_CLOEXEC,
                mode,
                &mut fallback,
            )?;
            if fallback != previous_fallback {
                self.direct_fallback = fallback;
            }
            fsync_directory(parent_dir(&path))?;
            self.directory_syncs += 1;
            self.segments[idx] = Some(disk);
        }
        Ok(self.segments[idx]
            .as_mut()
            .expect("segment was just ensured"))
    }

    /// Ensures `segment` is at least `needed` bytes long, extending it with
    /// `ftruncate` when required.
    ///
    /// The common overwrite case needs no size query: the cached length is
    /// already large enough.  On a cache miss the disk is queried once; when
    /// the cache suggests growth, the authoritative size is re-checked before
    /// truncating so an externally extended file is never shrunk.
    fn ensure_capacity(&mut self, segment: u32, needed: u64) -> Result<(), StorageError> {
        let idx = segment as usize;
        let cached = self.known_sizes.get(idx).copied().flatten();
        let size = match cached {
            Some(size) => size,
            None => {
                let size = self.ensure_segment(segment)?.size()?;
                if self.known_sizes.len() <= idx {
                    self.known_sizes.resize(idx + 1, None);
                }
                self.known_sizes[idx] = Some(size);
                size
            }
        };
        if size >= needed {
            return Ok(());
        }
        // The cache under-estimated (or the file grew externally); query the
        // authoritative size before truncating so a larger file is never
        // shrunk by an `ftruncate` to `needed`.
        let actual = self.ensure_segment(segment)?.size()?;
        if actual >= needed {
            if self.known_sizes.len() <= idx {
                self.known_sizes.resize(idx + 1, None);
            }
            self.known_sizes[idx] = Some(actual);
            return Ok(());
        }
        self.ensure_segment(segment)?.truncate(needed)?;
        if self.known_sizes.len() <= idx {
            self.known_sizes.resize(idx + 1, None);
        }
        self.known_sizes[idx] = Some(needed);
        Ok(())
    }

    fn reopen_segment_buffered(&mut self, segment: u32) -> Result<(), StorageError> {
        let path = segment_path(&self.base, segment);
        let fd = open_path(&path, O_RDWR | O_CLOEXEC, 0o600)?;
        let idx = segment as usize;
        if self.segments.len() <= idx {
            self.segments.resize_with(idx + 1, || None);
        }
        self.segments[idx] = Some(Box::new(FileDisk::from_file(File::from(fd))));
        self.direct_fallback = true;
        Ok(())
    }

    /// Reads `block` into `page`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the block is past the end of the file
    /// or the read fails.
    pub fn read_block(&mut self, block: u32, page: &mut Page) -> Result<(), StorageError> {
        let segment = segment_number(block);
        let offset = u64::from(block_in_segment(block)) * PAGE_SIZE as u64;
        let advice = self.advice;
        let direct = self.direct_active();
        let mut advice_failed = false;
        let mut fallback = false;
        let mut short = false;
        {
            let disk = self.ensure_segment(segment)?;
            if advice != CacheAdvice::Normal {
                if let Some(fd) = disk.raw_fd() {
                    advice_failed =
                        fadvise(fd, offset as i64, PAGE_SIZE as i64, advice.as_posix()).is_err();
                }
            }
            if direct && disk.as_file().is_some() {
                let file = disk.as_file().expect("checked above");
                let mut buffer = AlignedBuffer::new(PAGE_SIZE)?;
                match direct_read(file, offset, buffer.as_mut_slice()) {
                    Ok(read) if read == PAGE_SIZE => {
                        page.as_bytes_mut().copy_from_slice(buffer.as_slice());
                    }
                    Ok(_) => short = true,
                    Err(err) if is_direct_io_unsupported(&err) => fallback = true,
                    Err(err) => return Err(err.into()),
                }
            } else {
                read_exact_disk(disk.as_mut(), page.as_bytes_mut(), offset)?;
            }
        }
        if fallback {
            self.reopen_segment_buffered(segment)?;
            read_exact_disk(
                self.ensure_segment(segment)?.as_mut(),
                page.as_bytes_mut(),
                offset,
            )?;
        }
        if advice != CacheAdvice::Normal {
            self.advice_calls += 1;
            if advice_failed {
                self.advice_failures += 1;
            }
        }
        if short {
            return Err(StorageError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("short direct read at block {block}"),
            )));
        }
        Ok(())
    }

    /// Writes `page` to `block`, extending the segment if necessary.
    ///
    /// Missing space is preallocated with `ftruncate` before the write, and the
    /// configured [`CacheAdvice`] is applied to the target range.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the write fails.
    pub fn write_block(&mut self, block: u32, page: &Page) -> Result<(), StorageError> {
        let segment = segment_number(block);
        let idx = segment as usize;
        let offset = u64::from(block_in_segment(block)) * PAGE_SIZE as u64;
        let advice = self.advice;
        let direct = self.direct_active();
        let mut advice_failed = false;
        let mut fallback = false;
        self.ensure_capacity(segment, offset + PAGE_SIZE as u64)?;
        {
            let disk = self
                .segments
                .get_mut(idx)
                .and_then(Option::as_mut)
                .ok_or_else(|| {
                    StorageError::Corrupt(format!(
                        "segment {segment} missing after ensure_capacity"
                    ))
                })?;
            if advice != CacheAdvice::Normal {
                if let Some(fd) = disk.raw_fd() {
                    advice_failed =
                        fadvise(fd, offset as i64, PAGE_SIZE as i64, advice.as_posix()).is_err();
                }
            }
            if direct && disk.as_file().is_some() {
                let file = disk.as_file().expect("checked above");
                let mut buffer = AlignedBuffer::new(PAGE_SIZE)?;
                buffer.as_mut_slice().copy_from_slice(page.as_bytes());
                match direct_write(file, offset, buffer.as_slice()) {
                    Ok(()) => {}
                    Err(err) if is_direct_io_unsupported(&err) => fallback = true,
                    Err(err) => return Err(err.into()),
                }
            } else {
                write_all_disk(disk.as_mut(), page.as_bytes(), offset)?;
            }
        }
        if fallback {
            self.reopen_segment_buffered(segment)?;
            let disk = self
                .segments
                .get_mut(idx)
                .and_then(Option::as_mut)
                .ok_or_else(|| {
                    StorageError::Corrupt(format!("segment {segment} missing after reopen"))
                })?;
            write_all_disk(disk.as_mut(), page.as_bytes(), offset)?;
        }
        if advice != CacheAdvice::Normal {
            self.advice_calls += 1;
            if advice_failed {
                self.advice_failures += 1;
            }
        }
        Ok(())
    }

    /// Reads `block` into `page` through an [`AsyncIo`] engine.
    ///
    /// The page buffer is borrowed by the submission until it completes, so it
    /// cannot move while the kernel owns it. Falls back to positioned I/O when
    /// `io_uring` is unavailable.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the block cannot be read or is short.
    pub fn read_block_async(
        &mut self,
        block: u32,
        page: &mut Page,
        io: &mut AsyncIo,
    ) -> Result<(), StorageError> {
        let advice = self.advice;
        let direct = self.direct_active();
        let mut advice_failed = false;
        let mut fallback = false;
        let mut read = 0;
        {
            let disk = self.ensure_segment(segment_number(block))?;
            let offset = u64::from(block_in_segment(block)) * PAGE_SIZE as u64;
            if advice != CacheAdvice::Normal {
                if let Some(fd) = disk.raw_fd() {
                    advice_failed =
                        fadvise(fd, offset as i64, PAGE_SIZE as i64, advice.as_posix()).is_err();
                }
            }
            if direct && disk.as_file().is_some() {
                let file = disk.as_file().expect("checked above");
                let mut buffer = AlignedBuffer::new(PAGE_SIZE)?;
                match io.read(file, buffer.as_mut_slice(), offset) {
                    Ok(count) => {
                        read = count;
                        if count == PAGE_SIZE {
                            page.as_bytes_mut().copy_from_slice(buffer.as_slice());
                        }
                    }
                    Err(StorageError::Io(err)) if is_direct_io_unsupported(&err) => {
                        fallback = true;
                    }
                    Err(err) => return Err(err),
                }
            } else if let Some(file) = disk.as_file() {
                read = io.read(file, page.as_bytes_mut(), offset)?;
            } else {
                read_exact_disk(disk.as_mut(), page.as_bytes_mut(), offset)?;
                read = PAGE_SIZE;
            }
        }
        if fallback {
            let segment = segment_number(block);
            let offset = u64::from(block_in_segment(block)) * PAGE_SIZE as u64;
            self.reopen_segment_buffered(segment)?;
            read_exact_disk(
                self.ensure_segment(segment)?.as_mut(),
                page.as_bytes_mut(),
                offset,
            )?;
            read = PAGE_SIZE;
        }
        if advice != CacheAdvice::Normal {
            self.advice_calls += 1;
            if advice_failed {
                self.advice_failures += 1;
            }
        }
        if read != PAGE_SIZE {
            return Err(StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("short async read: {read} of {PAGE_SIZE} bytes"),
            )));
        }
        Ok(())
    }

    /// Writes `page` to `block` through an [`AsyncIo`] engine.
    ///
    /// Missing space is preallocated before submission. Falls back to
    /// positioned I/O when `io_uring` is unavailable.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the block cannot be written.
    pub fn write_block_async(
        &mut self,
        block: u32,
        page: &Page,
        io: &mut AsyncIo,
    ) -> Result<(), StorageError> {
        let advice = self.advice;
        let direct = self.direct_active();
        let mut advice_failed = false;
        let mut fallback = false;
        let segment = segment_number(block);
        let offset = u64::from(block_in_segment(block)) * PAGE_SIZE as u64;
        self.ensure_capacity(segment, offset + PAGE_SIZE as u64)?;
        {
            let disk = self.ensure_segment(segment)?;
            if advice != CacheAdvice::Normal {
                if let Some(fd) = disk.raw_fd() {
                    advice_failed =
                        fadvise(fd, offset as i64, PAGE_SIZE as i64, advice.as_posix()).is_err();
                }
            }
            if direct && disk.as_file().is_some() {
                let file = disk.as_file().expect("checked above");
                let mut buffer = AlignedBuffer::new(PAGE_SIZE)?;
                buffer.as_mut_slice().copy_from_slice(page.as_bytes());
                match io.write(file, buffer.as_slice(), offset) {
                    Ok(()) => {}
                    Err(StorageError::Io(err)) if is_direct_io_unsupported(&err) => {
                        fallback = true;
                    }
                    Err(err) => return Err(err),
                }
            } else if let Some(file) = disk.as_file() {
                io.write(file, page.as_bytes(), offset)?;
            } else {
                write_all_disk(disk.as_mut(), page.as_bytes(), offset)?;
            }
        }
        if fallback {
            let segment = segment_number(block);
            let offset = u64::from(block_in_segment(block)) * PAGE_SIZE as u64;
            self.reopen_segment_buffered(segment)?;
            write_all_disk(
                self.ensure_segment(segment)?.as_mut(),
                page.as_bytes(),
                offset,
            )?;
        }
        if advice != CacheAdvice::Normal {
            self.advice_calls += 1;
            if advice_failed {
                self.advice_failures += 1;
            }
        }
        Ok(())
    }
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
            self.ensure_segment(segment)?.truncate(length)?;
            // Record the new length so subsequent writes skip the size query.
            let idx = segment as usize;
            if self.known_sizes.len() <= idx {
                self.known_sizes.resize(idx + 1, None);
            }
            self.known_sizes[idx] = Some(length);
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
        for (segment, disk) in self.segments.iter().enumerate() {
            let Some(disk) = disk.as_ref() else {
                continue;
            };
            let length = disk.size()?;
            if length == 0 {
                continue;
            }
            if length % PAGE_SIZE as u64 != 0 {
                return Err(StorageError::Corrupt(format!(
                    "segment {segment} length {length} is not a multiple of the page size"
                )));
            }
            let blocks = length / PAGE_SIZE as u64;
            end = end.max((segment as u64) * u64::from(RELSEG_SIZE) + blocks);
        }
        Ok(end)
    }

    /// Flushes every segment's data and metadata to stable storage.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when a sync fails.
    pub fn fsync(&mut self) -> Result<(), StorageError> {
        for disk in self.segments.iter_mut().flatten() {
            disk.sync()?;
        }
        Ok(())
    }

    /// Flushes every segment's data (but not necessarily metadata) to stable
    /// storage.
    ///
    /// File-backed segments issue `fdatasync`; other [`Disk`] implementations
    /// fall back to their full sync.  Use this for WAL appends and page
    /// overwrites, and [`fsync`](Self::fsync) when file size or directory
    /// metadata must be durable too.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when a sync fails.
    pub fn fdatasync(&mut self) -> Result<(), StorageError> {
        for disk in self.segments.iter_mut().flatten() {
            disk.datasync()?;
        }
        Ok(())
    }
}

impl Drop for RelationFile {
    fn drop(&mut self) {
        // Each boxed disk owns its resources; clearing the map releases every
        // segment exactly once.
        self.segments.clear();
    }
}

/// Flushes a directory's entries (creates, renames, unlinks) to stable storage.
///
/// # Errors
///
/// Returns [`StorageError::Io`] when the directory cannot be opened or synced.
pub fn fsync_directory(path: &Path) -> Result<(), StorageError> {
    let directory = File::open(path)?;
    rusty_sys::fsync(directory.as_raw_fd())?;
    Ok(())
}

/// Linux `O_DIRECT` flag value.
pub const O_DIRECT: i32 = 0o40000;

/// Required alignment of a direct-I/O buffer's address.
pub const DIRECT_IO_MEMORY_ALIGNMENT: usize = 4096;

/// Required alignment of a direct-I/O file offset.
pub const DIRECT_IO_OFFSET_ALIGNMENT: u64 = 512;

/// Required alignment of a direct-I/O transfer length.
pub const DIRECT_IO_LENGTH_ALIGNMENT: usize = 512;

/// A page-aligned buffer backed by a read/write `mmap` region.
///
/// The region is mapped from `/dev/zero`, so it is anonymous, zero-filled and
/// page-aligned; no temporary file is created. The mapping lives until the
/// buffer is dropped.
#[derive(Debug)]
pub struct AlignedBuffer {
    mapping: rusty_sys::Mmap,
    len: usize,
}

impl AlignedBuffer {
    /// Allocates a zero-filled buffer of `len` usable bytes.
    ///
    /// The underlying mapping is rounded up to
    /// [`DIRECT_IO_MEMORY_ALIGNMENT`], so the first byte is page-aligned.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when `/dev/zero` cannot be opened or mapped.
    pub fn new(len: usize) -> io::Result<Self> {
        let mapped_len = len
            .max(1)
            .div_ceil(DIRECT_IO_MEMORY_ALIGNMENT)
            .checked_mul(DIRECT_IO_MEMORY_ALIGNMENT)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "aligned buffer length overflows",
                )
            })?;
        let fd = rusty_sys::open_path(
            Path::new("/dev/zero"),
            rusty_sys::O_RDWR | rusty_sys::O_CLOEXEC,
            0,
        )?;
        let mapping = rusty_sys::Mmap::map(fd.as_raw_fd(), mapped_len, 0, true)?;
        Ok(Self { mapping, len })
    }

    /// Returns the usable length in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when the buffer has no usable bytes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns the usable bytes.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.mapping.as_slice()[..self.len]
    }

    /// Returns the usable bytes mutably.
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.mapping.as_mut_slice()[..self.len]
    }
}

fn validate_direct_io(offset: u64, len: usize, address: usize) -> io::Result<()> {
    if offset % DIRECT_IO_OFFSET_ALIGNMENT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("direct-I/O offset {offset} is not {DIRECT_IO_OFFSET_ALIGNMENT}-byte aligned"),
        ));
    }
    if len == 0 || len % DIRECT_IO_LENGTH_ALIGNMENT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "direct-I/O length {len} is not a positive multiple of {DIRECT_IO_LENGTH_ALIGNMENT}"
            ),
        ));
    }
    if address % DIRECT_IO_MEMORY_ALIGNMENT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "direct-I/O buffer address {address:#X} is not {DIRECT_IO_MEMORY_ALIGNMENT}-byte aligned"
            ),
        ));
    }
    Ok(())
}

/// Reads at `offset` into `buffer` using direct-I/O alignment rules.
///
/// `file` must have been opened with [`O_DIRECT`] for the kernel to bypass the
/// page cache; the validation is identical either way.
///
/// # Errors
///
/// Returns [`io::ErrorKind::InvalidInput`] when the offset, length or buffer
/// address is misaligned, or the underlying read error.
pub fn direct_read(file: &File, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
    validate_direct_io(offset, buffer.len(), buffer.as_ptr() as usize)?;
    file.read_at(buffer, offset)
}

/// Writes `buffer` at `offset` using direct-I/O alignment rules.
///
/// # Errors
///
/// Returns [`io::ErrorKind::InvalidInput`] when the offset, length or buffer
/// address is misaligned, or the underlying write error.
pub fn direct_write(file: &File, offset: u64, buffer: &[u8]) -> io::Result<()> {
    validate_direct_io(offset, buffer.len(), buffer.as_ptr() as usize)?;
    file.write_all_at(buffer, offset)
}

/// A read-only, mmap-backed view of a relation.
///
/// Segments are mapped lazily on first access and unmapped when the value is
/// dropped. [`block`](Self::block) returns a zero-copy slice straight from the
/// mapping. If a mapping fails, or the requested block is outside the mapped
/// range, the same method falls back to [`RelationFile::read_block`] and
/// returns the bytes of an internal fallback page.
///
/// Growth is handled on every access: the segment length is re-read and a
/// shorter mapping is replaced. [`invalidate`](Self::invalidate) forces every
/// segment to be mapped again on the next access.
///
/// # Concurrency
///
/// Mappings are read-only. Several [`MappedRelation`] values (one per thread)
/// may read the same file while a writer appends new blocks through
/// [`RelationFile`]; a reader only observes a new block after the writer has
/// written and synced it and the reader remaps. A single value is not shared
/// across threads.
#[derive(Debug)]
pub struct MappedRelation {
    relation: RelationFile,
    mappings: BTreeMap<u32, rusty_sys::Mmap>,
    fallback: Page,
    map_attempts: u64,
    map_failures: u64,
    fail_next_mapping: bool,
}

impl MappedRelation {
    /// Opens an existing relation for read-only mapped access.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the relation cannot be opened.
    pub fn open(base: impl AsRef<Path>) -> Result<Self, StorageError> {
        Ok(Self {
            relation: RelationFile::open(base)?,
            mappings: BTreeMap::new(),
            fallback: Page::new(),
            map_attempts: 0,
            map_failures: 0,
            fail_next_mapping: false,
        })
    }

    /// Returns the relation path.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.relation.path()
    }

    /// Returns the relation size in blocks.
    ///
    /// # Errors
    ///
    /// Propagates segment metadata errors.
    pub fn nblocks(&self) -> Result<u64, StorageError> {
        self.relation.nblocks()
    }

    /// Returns how many segments are currently mapped.
    #[must_use]
    pub fn mapped_segments(&self) -> usize {
        self.mappings.len()
    }

    /// Returns how many mapping attempts have been made.
    #[must_use]
    pub fn map_attempts(&self) -> u64 {
        self.map_attempts
    }

    /// Returns how many mapping attempts failed.
    #[must_use]
    pub fn map_failures(&self) -> u64 {
        self.map_failures
    }

    /// Drops every mapping; the next access maps again.
    pub fn invalidate(&mut self) {
        self.mappings.clear();
    }

    /// Makes the next mapping attempt fail, exercising the pread fallback.
    #[cfg(test)]
    fn fail_next_mapping(&mut self) {
        self.fail_next_mapping = true;
    }

    /// Returns the bytes of one block, mapping its segment when possible.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when neither the mapping nor the
    /// fallback read can supply the block.
    pub fn block(&mut self, blockno: u32) -> Result<&[u8], StorageError> {
        let segment = segment_number(blockno);
        let offset = u64::from(block_in_segment(blockno)) * PAGE_SIZE as u64;
        let needed = offset + PAGE_SIZE as u64;
        let mapped_len = self
            .mappings
            .get(&segment)
            .map_or(0, |mapping| mapping.len() as u64);
        let file_len = match self
            .relation
            .segments
            .get_mut(segment as usize)
            .and_then(Option::as_mut)
        {
            Some(disk) => disk.size()?,
            None => 0,
        };
        if file_len >= needed && mapped_len < needed {
            self.map_attempts += 1;
            let inject = self.fail_next_mapping;
            self.fail_next_mapping = false;
            let mapped = if inject {
                None
            } else {
                let file_len = usize::try_from(file_len).unwrap_or(usize::MAX);
                self.relation
                    .segments
                    .get(segment as usize)
                    .and_then(|disk| disk.as_ref())
                    .and_then(|disk| disk.raw_fd())
                    .and_then(|fd| rusty_sys::Mmap::map(fd, file_len, 0, false).ok())
            };
            match mapped {
                Some(mapping) => {
                    self.mappings.insert(segment, mapping);
                }
                None => {
                    self.map_failures += 1;
                    self.mappings.remove(&segment);
                }
            }
        }
        if let Some(mapping) = self.mappings.get(&segment) {
            if needed <= mapping.len() as u64 {
                let start = offset as usize;
                return Ok(&mapping.as_slice()[start..start + PAGE_SIZE]);
            }
        }

        let mut page = Page::new();
        self.relation.read_block(blockno, &mut page)?;
        self.fallback = page;
        Ok(self.fallback.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AlignedBuffer, CacheAdvice, DIRECT_IO_MEMORY_ALIGNMENT, DataFileMode, MappedRelation,
        O_DIRECT, RELSEG_SIZE, RELSEG_SIZE_BYTES, RelationFile, block_in_segment, direct_read,
        direct_write, fsync_directory, segment_number, segment_path, validate_direct_io,
    };
    use crate::disk::{Fault, FaultyDisk, MemoryDisk};
    use crate::error::StorageError;
    use crate::page::Page;
    use crate::test_support::TempDir;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Barrier};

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

    #[test]
    fn cache_advice_defaults_to_normal_and_roundtrips() {
        let dir = TempDir::new("smgr_advice_default");
        let rel = RelationFile::create(dir.join("rel")).unwrap();
        assert_eq!(rel.cache_advice(), CacheAdvice::Normal);
        assert_eq!(rel.advice_calls(), 0);
        assert_eq!(rel.advice_failures(), 0);

        let rel = rel.with_cache_advice(CacheAdvice::DontNeed);
        assert_eq!(rel.cache_advice(), CacheAdvice::DontNeed);
        assert_eq!(CacheAdvice::Sequential.to_string(), "sequential");
        assert_eq!(CacheAdvice::WillNeed.as_str(), "will-need");
    }

    #[test]
    fn cache_advice_is_applied_to_reads_and_writes() {
        let dir = TempDir::new("smgr_advice_calls");
        let mut rel = RelationFile::create(dir.join("rel"))
            .unwrap()
            .with_cache_advice(CacheAdvice::WillNeed);
        rel.extend_to(1).unwrap();
        rel.write_block(0, &Page::new()).unwrap();
        let mut page = Page::new();
        rel.read_block(0, &mut page).unwrap();

        assert_eq!(rel.advice_calls(), 2);
        assert!(rel.advice_failures() <= rel.advice_calls());
    }

    #[test]
    fn write_block_preallocates_the_target_segment() {
        let dir = TempDir::new("smgr_preallocate");
        let path = dir.join("rel");
        let mut rel = RelationFile::create(&path).unwrap();
        rel.write_block(3, &Page::new()).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            4 * crate::page::PAGE_SIZE as u64
        );
        assert_eq!(rel.nblocks().unwrap(), 4);
    }

    #[test]
    fn mapped_read_equals_pread() {
        let dir = TempDir::new("mapped_equals_pread");
        let path = dir.join("rel");
        let mut page = Page::new();
        page.init();
        page.set_lsn(0x1234);
        page.insert_item(b"mapped payload").unwrap();
        {
            let mut rel = RelationFile::create(&path).unwrap();
            rel.extend_to(1).unwrap();
            rel.write_block(0, &page).unwrap();
            rel.fsync().unwrap();
        }

        let mut mapped = MappedRelation::open(&path).unwrap();
        assert_eq!(mapped.nblocks().unwrap(), 1);
        let mapped_bytes = mapped.block(0).unwrap().to_vec();

        let mut rel = RelationFile::open(&path).unwrap();
        let mut pread = Page::new();
        rel.read_block(0, &mut pread).unwrap();

        assert_eq!(mapped_bytes, page.as_bytes());
        assert_eq!(mapped_bytes, pread.as_bytes());
    }

    #[test]
    fn mapping_is_lazy_and_reused() {
        let dir = TempDir::new("mapped_lazy");
        let path = dir.join("rel");
        {
            let mut rel = RelationFile::create(&path).unwrap();
            rel.write_block(0, &Page::new()).unwrap();
            rel.fsync().unwrap();
        }
        let mut mapped = MappedRelation::open(&path).unwrap();
        assert_eq!(mapped.mapped_segments(), 0);
        assert_eq!(mapped.map_attempts(), 0);
        let _ = mapped.block(0).unwrap();
        assert_eq!(mapped.mapped_segments(), 1);
        assert_eq!(mapped.map_attempts(), 1);
        let _ = mapped.block(0).unwrap();
        assert_eq!(mapped.map_attempts(), 1);
    }

    #[test]
    fn mapping_sees_new_data_after_growth() {
        let dir = TempDir::new("mapped_growth");
        let path = dir.join("rel");
        let mut first = Page::new();
        first.init();
        first.set_prune_xid(11);
        {
            let mut rel = RelationFile::create(&path).unwrap();
            rel.extend_to(1).unwrap();
            rel.write_block(0, &first).unwrap();
            rel.fsync().unwrap();
        }

        let mut mapped = MappedRelation::open(&path).unwrap();
        {
            let bytes = mapped.block(0).unwrap();
            assert_eq!(Page::from_bytes(bytes).unwrap().prune_xid(), 11);
        }

        let mut second = Page::new();
        second.init();
        second.set_prune_xid(22);
        {
            let mut writer = RelationFile::open(&path).unwrap();
            writer.extend_to(2).unwrap();
            writer.write_block(1, &second).unwrap();
            writer.fsync().unwrap();
        }

        {
            let bytes = mapped.block(1).unwrap();
            assert_eq!(Page::from_bytes(bytes).unwrap().prune_xid(), 22);
        }
        {
            let bytes = mapped.block(0).unwrap();
            assert_eq!(Page::from_bytes(bytes).unwrap().prune_xid(), 11);
        }
    }

    #[test]
    fn invalidate_drops_mappings() {
        let dir = TempDir::new("mapped_invalidate");
        let path = dir.join("rel");
        {
            let mut rel = RelationFile::create(&path).unwrap();
            rel.write_block(0, &Page::new()).unwrap();
            rel.fsync().unwrap();
        }
        let mut mapped = MappedRelation::open(&path).unwrap();
        let _ = mapped.block(0).unwrap();
        assert_eq!(mapped.mapped_segments(), 1);
        mapped.invalidate();
        assert_eq!(mapped.mapped_segments(), 0);
        let _ = mapped.block(0).unwrap();
        assert_eq!(mapped.mapped_segments(), 1);
        assert_eq!(mapped.map_attempts(), 2);
    }

    #[test]
    fn mapping_failure_falls_back_to_pread() {
        let dir = TempDir::new("mapped_fallback");
        let path = dir.join("rel");
        let mut page = Page::new();
        page.init();
        page.set_prune_xid(77);
        {
            let mut rel = RelationFile::create(&path).unwrap();
            rel.write_block(0, &page).unwrap();
            rel.fsync().unwrap();
        }
        let mut mapped = MappedRelation::open(&path).unwrap();
        mapped.fail_next_mapping();
        let bytes = mapped.block(0).unwrap();
        assert_eq!(Page::from_bytes(bytes).unwrap().prune_xid(), 77);
        assert_eq!(mapped.map_failures(), 1);
        assert_eq!(mapped.mapped_segments(), 0);
    }

    #[test]
    fn concurrent_mapped_readers_with_a_writer() {
        let dir = TempDir::new("mapped_concurrent");
        let path = dir.join("rel");
        let mut first = Page::new();
        first.init();
        first.set_prune_xid(31);
        {
            let mut rel = RelationFile::create(&path).unwrap();
            rel.extend_to(1).unwrap();
            rel.write_block(0, &first).unwrap();
            rel.fsync().unwrap();
        }
        let mut second = Page::new();
        second.init();
        second.set_prune_xid(32);

        let barrier = Arc::new(Barrier::new(5));
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let path = path.clone();
                let barrier = Arc::clone(&barrier);
                scope.spawn(move || {
                    let mut mapped = MappedRelation::open(&path).unwrap();
                    barrier.wait();
                    let bytes = mapped.block(0).unwrap();
                    assert_eq!(Page::from_bytes(bytes).unwrap().prune_xid(), 31);
                    let mut seen = false;
                    for _ in 0..5_000_000 {
                        if let Ok(bytes) = mapped.block(1) {
                            if Page::from_bytes(bytes).unwrap().prune_xid() == 32 {
                                seen = true;
                                break;
                            }
                        }
                        std::thread::yield_now();
                    }
                    assert!(seen, "reader never saw the newly written block");
                });
            }
            let path = path.clone();
            let barrier = Arc::clone(&barrier);
            scope.spawn(move || {
                barrier.wait();
                let mut writer = RelationFile::open(&path).unwrap();
                writer.extend_to(2).unwrap();
                writer.write_block(1, &second).unwrap();
                writer.fsync().unwrap();
            });
        });
    }

    #[test]
    fn aligned_buffer_is_page_aligned() {
        let buffer = AlignedBuffer::new(1).unwrap();
        assert_eq!(buffer.len(), 1);
        assert!(!buffer.is_empty());
        assert_eq!(
            buffer.as_slice().as_ptr() as usize % DIRECT_IO_MEMORY_ALIGNMENT,
            0
        );
        let empty = AlignedBuffer::new(0).unwrap();
        assert!(empty.is_empty());
        assert!(empty.as_slice().is_empty());
    }

    #[test]
    fn aligned_buffer_roundtrip() {
        let mut buffer = AlignedBuffer::new(1024).unwrap();
        for (index, byte) in buffer.as_mut_slice().iter_mut().enumerate() {
            *byte = (index % 251) as u8;
        }
        for (index, byte) in buffer.as_slice().iter().enumerate() {
            assert_eq!(*byte, (index % 251) as u8);
        }
    }

    #[test]
    fn direct_io_alignment_validation() {
        assert!(validate_direct_io(0, 512, 4096).is_ok());
        assert!(validate_direct_io(1, 512, 4096).is_err());
        assert!(validate_direct_io(0, 100, 4096).is_err());
        assert!(validate_direct_io(0, 0, 4096).is_err());
        assert!(validate_direct_io(0, 512, 1).is_err());
    }

    #[test]
    fn direct_io_roundtrip_if_supported() {
        let dir = TempDir::new("direct_io");
        let path = dir.join("rel");
        let fd = match rusty_sys::open_path(
            &path,
            O_DIRECT | rusty_sys::O_RDWR | rusty_sys::O_CREAT | rusty_sys::O_CLOEXEC,
            0o600,
        ) {
            Ok(fd) => fd,
            Err(_) => return,
        };
        let file = std::fs::File::from(fd);
        let mut write = AlignedBuffer::new(4096).unwrap();
        write.as_mut_slice()[..512].fill(0x5A);
        if direct_write(&file, 0, &write.as_slice()[..512]).is_err() {
            return;
        }
        if file.sync_all().is_err() {
            return;
        }
        let mut read = AlignedBuffer::new(4096).unwrap();
        if let Ok(count) = direct_read(&file, 0, &mut read.as_mut_slice()[..512]) {
            assert_eq!(count, 512);
            assert!(read.as_slice()[..512].iter().all(|byte| *byte == 0x5A));
        }
    }

    #[test]
    fn direct_write_rejects_misaligned_offset() {
        let dir = TempDir::new("direct_offset");
        let path = dir.join("rel");
        let file = std::fs::File::create(&path).unwrap();
        let buffer = AlignedBuffer::new(4096).unwrap();
        let err = direct_write(&file, 1, &buffer.as_slice()[..512]).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn direct_read_rejects_misaligned_length() {
        let dir = TempDir::new("direct_length");
        let path = dir.join("rel");
        let file = std::fs::File::create(&path).unwrap();
        let mut buffer = AlignedBuffer::new(4096).unwrap();
        let err = direct_read(&file, 0, &mut buffer.as_mut_slice()[..100]).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn fsync_directory_succeeds() {
        let dir = TempDir::new("fsync_dir");
        fsync_directory(dir.path()).unwrap();
    }

    #[test]
    fn creating_and_extending_syncs_directories() {
        let dir = TempDir::new("dir_syncs");
        let path = dir.join("rel");
        let mut rel = RelationFile::create(&path).unwrap();
        assert_eq!(rel.directory_syncs(), 1);
        rel.write_block(RELSEG_SIZE, &Page::new()).unwrap();
        assert_eq!(rel.directory_syncs(), 2);
        assert!(dir.join("rel.1").exists());
    }

    #[test]
    fn extend_to_preallocates_the_exact_size() {
        let dir = TempDir::new("extend_prealloc");
        let path = dir.join("rel");
        let mut rel = RelationFile::create(&path).unwrap();
        rel.extend_to(3).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            3 * crate::page::PAGE_SIZE as u64
        );
        rel.extend_to(5).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            5 * crate::page::PAGE_SIZE as u64
        );
    }

    #[test]
    fn direct_mode_defaults_to_buffered() {
        let dir = TempDir::new("direct_default");
        let rel = RelationFile::create(dir.join("rel")).unwrap();
        assert_eq!(rel.data_file_mode(), DataFileMode::Buffered);
        assert!(!rel.direct_fallback());
    }

    #[test]
    fn direct_mode_roundtrip_or_fallback() {
        let dir = TempDir::new("direct_mode");
        let path = dir.join("rel");
        let mut rel = RelationFile::create_with_mode(&path, DataFileMode::Direct).unwrap();
        assert_eq!(rel.data_file_mode(), DataFileMode::Direct);
        rel.extend_to(1).unwrap();
        let mut page = Page::new();
        page.init();
        page.set_prune_xid(55);
        rel.write_block(0, &page).unwrap();
        rel.fsync().unwrap();

        let mut read = Page::new();
        rel.read_block(0, &mut read).unwrap();
        assert_eq!(read.prune_xid(), 55);
        // Either true O_DIRECT worked or the documented buffered fallback ran.
        let _ = rel.direct_fallback();
    }

    #[test]
    fn direct_mode_open_preserves_data() {
        let dir = TempDir::new("direct_open");
        let path = dir.join("rel");
        {
            let mut rel = RelationFile::create_with_mode(&path, DataFileMode::Direct).unwrap();
            rel.extend_to(1).unwrap();
            let mut page = Page::new();
            page.init();
            page.set_prune_xid(66);
            rel.write_block(0, &page).unwrap();
            rel.fsync().unwrap();
        }
        let mut rel = RelationFile::open_with_mode(&path, DataFileMode::Direct).unwrap();
        assert_eq!(rel.nblocks().unwrap(), 1);
        let mut page = Page::new();
        rel.read_block(0, &mut page).unwrap();
        assert_eq!(page.prune_xid(), 66);
    }

    #[test]
    fn async_relation_io_roundtrip() {
        let dir = TempDir::new("async_relation");
        let path = dir.join("rel");
        let mut rel = RelationFile::create(&path).unwrap();
        rel.extend_to(1).unwrap();
        let mut io = crate::async_io::AsyncIo::new(8);
        let mut page = Page::new();
        page.init();
        page.set_prune_xid(77);
        rel.write_block_async(0, &page, &mut io).unwrap();
        rel.fsync().unwrap();
        let mut read = Page::new();
        rel.read_block_async(0, &mut read, &mut io).unwrap();
        assert_eq!(read.prune_xid(), 77);
    }

    #[test]
    fn relation_runs_on_a_memory_disk() {
        let memory = MemoryDisk::new();
        let mut rel = RelationFile::with_disk("memory-relation", Box::new(memory.clone()));
        rel.extend_to(2).unwrap();
        let mut page = Page::new();
        page.init();
        page.set_prune_xid(123);
        rel.write_block(0, &page).unwrap();
        let mut read = Page::new();
        rel.read_block(0, &mut read).unwrap();
        assert_eq!(read.prune_xid(), 123);
        assert_eq!(rel.nblocks().unwrap(), 2);
        rel.fsync().unwrap();
        assert!(!memory.snapshot().is_empty());
    }

    #[test]
    fn memory_disk_relation_survives_reopen() {
        let memory = MemoryDisk::new();
        {
            let mut rel = RelationFile::with_disk("memory-reopen", Box::new(memory.clone()));
            rel.extend_to(1).unwrap();
            let mut page = Page::new();
            page.init();
            page.set_prune_xid(321);
            rel.write_block(0, &page).unwrap();
        }
        let mut rel = RelationFile::with_disk("memory-reopen", Box::new(memory));
        let mut page = Page::new();
        rel.read_block(0, &mut page).unwrap();
        assert_eq!(page.prune_xid(), 321);
    }

    #[test]
    fn default_relation_uses_a_file_disk() {
        let dir = TempDir::new("default_file_disk");
        let rel = RelationFile::create(dir.join("rel")).unwrap();
        let disk = rel.segment_disk(0).unwrap();
        assert!(disk.raw_fd().is_some());
        assert!(disk.as_file().is_some());
    }

    #[test]
    fn faulty_disk_errors_surface_through_the_relation() {
        let memory = MemoryDisk::new();
        let faulty = FaultyDisk::new(Box::new(memory), vec![Fault::CrashAfter(0)]);
        let mut rel = RelationFile::with_disk("faulty-relation", Box::new(faulty));
        assert!(rel.write_block(0, &Page::new()).is_err());
    }
}
