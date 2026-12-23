//! A small disk abstraction with deterministic fault injection.
//!
//! [`Disk`] is the byte-level interface used by relation files: positioned
//! reads and writes, durability, truncation and size. [`FileDisk`] is the
//! default implementation over a real file, while [`MemoryDisk`] keeps the
//! same bytes in memory for fast tests.
//!
//! [`FaultyDisk`] wraps another disk and applies a deterministic script of
//! faults keyed by operation index. Operation indices count every read,
//! write, sync, truncate and size call, starting at zero. A failpoint callback
//! can observe each operation before and after it runs.

use std::fmt;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rusty_sys::{O_CLOEXEC, O_CREAT, O_RDWR, O_TRUNC, ftruncate, open_path};

/// The kind of disk operation currently running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiskOp {
    /// A positioned read.
    Read,
    /// A positioned write.
    Write,
    /// A full durability barrier (data and metadata).
    Sync,
    /// A data-only durability barrier.
    DataSync,
    /// A size change.
    Truncate,
    /// A size query.
    Size,
}

impl DiskOp {
    /// Returns a short stable name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Sync => "sync",
            Self::DataSync => "datasync",
            Self::Truncate => "truncate",
            Self::Size => "size",
        }
    }
}

/// Whether a failpoint fires before or after an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiskWhen {
    /// Before the operation touches the disk.
    Before,
    /// After the operation touched the disk.
    After,
}

/// One failpoint observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskEvent {
    /// Zero-based operation index.
    pub operation: usize,
    /// Operation kind.
    pub op: DiskOp,
    /// Whether this is the before or after callback.
    pub when: DiskWhen,
}

/// A byte-addressable disk.
pub trait Disk: fmt::Debug + Send {
    /// Opens an existing path.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error.
    fn open(path: &Path) -> io::Result<Self>
    where
        Self: Sized;

    /// Reads at most `buf.len()` bytes at `offset`.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error.
    fn read_at(&mut self, buf: &mut [u8], offset: u64) -> io::Result<usize>;

    /// Writes at most `buf.len()` bytes at `offset`.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error.
    fn write_at(&mut self, buf: &[u8], offset: u64) -> io::Result<usize>;

    /// Makes previous writes durable, including metadata.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error.
    fn sync(&mut self) -> io::Result<()>;

    /// Makes previous writes durable without requiring metadata.
    ///
    /// The default forwards to [`sync`](Self::sync), which is always correct.
    /// File-backed disks override it with `fdatasync`; a benchmark of the two
    /// should use appends and in-place overwrites separately, because growing
    /// a file updates its size metadata and can make `fdatasync` as expensive
    /// as `fsync`.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error.
    fn datasync(&mut self) -> io::Result<()> {
        self.sync()
    }

    /// Resizes the disk to exactly `len` bytes.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error.
    fn truncate(&mut self, len: u64) -> io::Result<()>;

    /// Returns the current size in bytes.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error.
    fn size(&self) -> io::Result<u64>;

    /// Returns a raw descriptor when the disk is file-backed.
    fn raw_fd(&self) -> Option<RawFd> {
        None
    }

    /// Returns the backing file when the disk is file-backed.
    fn as_file(&self) -> Option<&File> {
        None
    }
}

/// A [`Disk`] backed by a real file.
#[derive(Debug)]
pub struct FileDisk {
    file: File,
}

impl FileDisk {
    /// Creates or truncates a file-backed disk.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error.
    pub fn create(path: &Path) -> io::Result<Self> {
        let fd = open_path(path, O_RDWR | O_CREAT | O_TRUNC | O_CLOEXEC, 0o600)?;
        Ok(Self {
            file: File::from(fd),
        })
    }

    /// Wraps an existing file.
    #[must_use]
    pub fn from_file(file: File) -> Self {
        Self { file }
    }

    /// Returns the backing file.
    #[must_use]
    pub fn file(&self) -> &File {
        &self.file
    }
}

impl Disk for FileDisk {
    fn open(path: &Path) -> io::Result<Self> {
        let fd = open_path(path, O_RDWR | O_CLOEXEC, 0o600)?;
        Ok(Self {
            file: File::from(fd),
        })
    }

    fn read_at(&mut self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.file.read_at(buf, offset)
    }

    fn write_at(&mut self, buf: &[u8], offset: u64) -> io::Result<usize> {
        self.file.write_at(buf, offset)
    }

    fn sync(&mut self) -> io::Result<()> {
        rusty_sys::fsync(self.file.as_raw_fd())
    }

    fn datasync(&mut self) -> io::Result<()> {
        rusty_sys::fdatasync(self.file.as_raw_fd())
    }

    fn truncate(&mut self, len: u64) -> io::Result<()> {
        ftruncate(self.file.as_raw_fd(), len as i64)
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn raw_fd(&self) -> Option<RawFd> {
        Some(self.file.as_raw_fd())
    }

    fn as_file(&self) -> Option<&File> {
        Some(&self.file)
    }
}

/// An in-memory [`Disk`] whose handles share the same bytes.
#[derive(Clone)]
pub struct MemoryDisk {
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl MemoryDisk {
    /// Creates an empty disk.
    #[must_use]
    pub fn new() -> Self {
        Self {
            bytes: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Creates a disk initialised with `bytes`.
    #[must_use]
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self {
            bytes: Arc::new(Mutex::new(bytes)),
        }
    }

    /// Returns a copy of the current bytes.
    #[must_use]
    pub fn snapshot(&self) -> Vec<u8> {
        self.bytes.lock().expect("memory disk").clone()
    }

    /// Returns the current length.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.lock().expect("memory disk").len()
    }

    /// Returns `true` when the disk is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for MemoryDisk {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for MemoryDisk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemoryDisk")
            .field("len", &self.len())
            .finish()
    }
}

impl Disk for MemoryDisk {
    fn open(path: &Path) -> io::Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(Self::from_bytes(bytes)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::new()),
            Err(err) => Err(err),
        }
    }

    fn read_at(&mut self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let bytes = self.bytes.lock().expect("memory disk");
        let offset = usize::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset too large"))?;
        if offset >= bytes.len() {
            return Ok(0);
        }
        let count = buf.len().min(bytes.len() - offset);
        buf[..count].copy_from_slice(&bytes[offset..offset + count]);
        Ok(count)
    }

    fn write_at(&mut self, buf: &[u8], offset: u64) -> io::Result<usize> {
        let mut bytes = self.bytes.lock().expect("memory disk");
        let offset = usize::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset too large"))?;
        let end = offset
            .checked_add(buf.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "write range overflows"))?;
        if bytes.len() < end {
            bytes.resize(end, 0);
        }
        bytes[offset..end].copy_from_slice(buf);
        Ok(buf.len())
    }

    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn truncate(&mut self, len: u64) -> io::Result<()> {
        let len = usize::try_from(len)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "length too large"))?;
        self.bytes.lock().expect("memory disk").resize(len, 0);
        Ok(())
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.bytes.lock().expect("memory disk").len() as u64)
    }
}

/// One deterministic fault applied at a chosen operation index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Every operation at or after `CrashAfter(n)` fails.
    CrashAfter(usize),
    /// The write at `at` stores only its first `keep_bytes` bytes but reports
    /// success.
    TornWrite {
        /// Operation index of the write.
        at: usize,
        /// Number of leading bytes actually stored.
        keep_bytes: usize,
    },
    /// The write at `at` reports success without storing anything.
    LostWrite {
        /// Operation index of the write.
        at: usize,
    },
    /// Every sync at or after `after` operations fails.
    FailSync {
        /// First operation index at which syncs fail.
        after: usize,
    },
    /// The sync at `at` reports success without reaching the disk.
    PartialSync {
        /// Operation index of the sync.
        at: usize,
    },
    /// The write at `at` flips `mask` into `byte` before storing it.
    BitFlip {
        /// Operation index of the write.
        at: usize,
        /// Byte offset inside the write buffer.
        byte: usize,
        /// Bits to flip.
        mask: u8,
    },
}

/// A callback invoked before and after every operation.
pub type FailpointCallback = Box<dyn Fn(DiskEvent) -> io::Result<()> + Send>;

/// A disk wrapper that applies a deterministic fault script.
pub struct FaultyDisk {
    disk: Box<dyn Disk>,
    faults: Vec<Fault>,
    operations: AtomicUsize,
    failpoint: Option<FailpointCallback>,
}

impl FaultyDisk {
    /// Wraps `disk` with `faults`.
    #[must_use]
    pub fn new(disk: Box<dyn Disk>, faults: Vec<Fault>) -> Self {
        Self {
            disk,
            faults,
            operations: AtomicUsize::new(0),
            failpoint: None,
        }
    }

    /// Adds one fault to the script.
    #[must_use]
    pub fn with_fault(mut self, fault: Fault) -> Self {
        self.faults.push(fault);
        self
    }

    /// Returns how many operations have started.
    #[must_use]
    pub fn operations(&self) -> usize {
        self.operations.load(Ordering::SeqCst)
    }

    /// Installs a callback that observes every operation.
    pub fn set_failpoint(&mut self, callback: FailpointCallback) {
        self.failpoint = Some(callback);
    }

    /// Removes the callback.
    pub fn clear_failpoint(&mut self) {
        self.failpoint = None;
    }

    fn callback(&self, operation: usize, op: DiskOp, when: DiskWhen) -> io::Result<()> {
        match &self.failpoint {
            Some(callback) => callback(DiskEvent {
                operation,
                op,
                when,
            }),
            None => Ok(()),
        }
    }

    fn begin(&mut self, op: DiskOp) -> io::Result<usize> {
        let operation = self.operations.fetch_add(1, Ordering::SeqCst);
        self.callback(operation, op, DiskWhen::Before)?;
        for fault in &self.faults {
            match fault {
                Fault::CrashAfter(after) if operation >= *after => {
                    return Err(io::Error::other("simulated crash"));
                }
                Fault::FailSync { after }
                    if matches!(op, DiskOp::Sync | DiskOp::DataSync) && operation >= *after =>
                {
                    return Err(io::Error::other("simulated fsync failure"));
                }
                _ => {}
            }
        }
        Ok(operation)
    }

    fn end(&self, operation: usize, op: DiskOp) -> io::Result<()> {
        self.callback(operation, op, DiskWhen::After)
    }
}

impl fmt::Debug for FaultyDisk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FaultyDisk")
            .field("disk", &self.disk)
            .field("faults", &self.faults)
            .field("operations", &self.operations)
            .field("has_failpoint", &self.failpoint.is_some())
            .finish()
    }
}

impl Disk for FaultyDisk {
    fn open(_path: &Path) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a faulty disk needs an underlying disk and a fault script",
        ))
    }

    fn read_at(&mut self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let operation = self.begin(DiskOp::Read)?;
        let result = self.disk.read_at(buf, offset);
        self.end(operation, DiskOp::Read)?;
        result
    }

    fn write_at(&mut self, buf: &[u8], offset: u64) -> io::Result<usize> {
        let operation = self.begin(DiskOp::Write)?;
        let mut owned = buf.to_vec();
        let mut lost = false;
        let mut keep = buf.len();
        for fault in &self.faults {
            match *fault {
                Fault::LostWrite { at } if at == operation => lost = true,
                Fault::TornWrite { at, keep_bytes } if at == operation => {
                    keep = keep_bytes.min(buf.len());
                }
                Fault::BitFlip { at, byte, mask } if at == operation => {
                    if let Some(value) = owned.get_mut(byte) {
                        *value ^= mask;
                    }
                }
                _ => {}
            }
        }
        let result = if lost {
            Ok(buf.len())
        } else {
            let torn = keep < buf.len();
            self.disk
                .write_at(&owned[..keep], offset)
                .map(|written| if torn { buf.len() } else { written })
        };
        self.end(operation, DiskOp::Write)?;
        result
    }

    fn sync(&mut self) -> io::Result<()> {
        let operation = self.begin(DiskOp::Sync)?;
        let partial = self
            .faults
            .iter()
            .any(|fault| matches!(fault, Fault::PartialSync { at } if *at == operation));
        let result = if partial { Ok(()) } else { self.disk.sync() };
        self.end(operation, DiskOp::Sync)?;
        result
    }

    fn datasync(&mut self) -> io::Result<()> {
        let operation = self.begin(DiskOp::DataSync)?;
        let partial = self
            .faults
            .iter()
            .any(|fault| matches!(fault, Fault::PartialSync { at } if *at == operation));
        let result = if partial {
            Ok(())
        } else {
            self.disk.datasync()
        };
        self.end(operation, DiskOp::DataSync)?;
        result
    }

    fn truncate(&mut self, len: u64) -> io::Result<()> {
        let operation = self.begin(DiskOp::Truncate)?;
        let result = self.disk.truncate(len);
        self.end(operation, DiskOp::Truncate)?;
        result
    }

    fn size(&self) -> io::Result<u64> {
        let operation = self.operations.fetch_add(1, Ordering::SeqCst);
        self.callback(operation, DiskOp::Size, DiskWhen::Before)?;
        for fault in &self.faults {
            if let Fault::CrashAfter(after) = fault {
                if operation >= *after {
                    return Err(io::Error::other("simulated crash"));
                }
            }
        }
        let result = self.disk.size();
        self.callback(operation, DiskOp::Size, DiskWhen::After)?;
        result
    }

    fn raw_fd(&self) -> Option<RawFd> {
        self.disk.raw_fd()
    }

    fn as_file(&self) -> Option<&File> {
        self.disk.as_file()
    }
}

#[cfg(test)]
mod tests {
    use super::{Disk, DiskEvent, DiskOp, DiskWhen, Fault, FaultyDisk, FileDisk, MemoryDisk};
    use crate::test_support::TempDir;
    use std::sync::{Arc, Mutex};

    fn memory() -> MemoryDisk {
        MemoryDisk::new()
    }

    #[test]
    fn memory_disk_roundtrip() {
        let mut disk = memory();
        assert!(disk.is_empty());
        assert_eq!(disk.write_at(b"hello", 2).unwrap(), 5);
        assert_eq!(disk.size().unwrap(), 7);
        let mut buffer = [0u8; 5];
        assert_eq!(disk.read_at(&mut buffer, 2).unwrap(), 5);
        assert_eq!(&buffer, b"hello");
        assert_eq!(disk.read_at(&mut buffer, 100).unwrap(), 0);
        disk.truncate(3).unwrap();
        assert_eq!(disk.size().unwrap(), 3);
        assert_eq!(disk.snapshot(), vec![0, 0, b'h']);
    }

    #[test]
    fn file_disk_roundtrip() {
        let dir = TempDir::new("file_disk");
        let path = dir.join("disk");
        let mut disk = FileDisk::create(&path).unwrap();
        disk.write_at(b"abcdef", 4).unwrap();
        disk.sync().unwrap();
        assert_eq!(disk.size().unwrap(), 10);
        let mut buffer = [0u8; 6];
        assert_eq!(disk.read_at(&mut buffer, 4).unwrap(), 6);
        assert_eq!(&buffer, b"abcdef");
        assert!(disk.raw_fd().is_some());
        assert!(disk.as_file().is_some());

        let mut reopened = FileDisk::open(&path).unwrap();
        let mut buffer = [0u8; 3];
        assert_eq!(reopened.read_at(&mut buffer, 4).unwrap(), 3);
        assert_eq!(&buffer, b"abc");
    }

    #[test]
    fn lost_write_reports_success_without_changing_bytes() {
        let inner = memory();
        let mut disk = FaultyDisk::new(Box::new(inner.clone()), vec![Fault::LostWrite { at: 0 }]);
        assert_eq!(disk.write_at(b"lost", 0).unwrap(), 4);
        assert!(inner.is_empty());
    }

    #[test]
    fn torn_write_keeps_only_the_requested_prefix() {
        let inner = memory();
        let mut disk = FaultyDisk::new(
            Box::new(inner.clone()),
            vec![Fault::TornWrite {
                at: 0,
                keep_bytes: 2,
            }],
        );
        assert_eq!(disk.write_at(b"torn-page", 0).unwrap(), 9);
        assert_eq!(inner.snapshot(), b"to");
    }

    #[test]
    fn bit_flip_changes_one_byte_before_storing() {
        let inner = memory();
        let mut disk = FaultyDisk::new(
            Box::new(inner.clone()),
            vec![Fault::BitFlip {
                at: 0,
                byte: 1,
                mask: 0xFF,
            }],
        );
        disk.write_at(b"abc", 0).unwrap();
        assert_eq!(inner.snapshot(), vec![b'a', b'b' ^ 0xFF, b'c']);
    }

    #[test]
    fn crash_after_stops_later_operations() {
        let mut disk = FaultyDisk::new(Box::new(memory()), vec![Fault::CrashAfter(1)]);
        disk.write_at(b"a", 0).unwrap();
        let err = disk.write_at(b"b", 1).unwrap_err();
        assert!(err.to_string().contains("simulated crash"));
        assert_eq!(disk.operations(), 2);
    }

    #[test]
    fn fail_sync_surfaces_an_error() {
        let mut disk = FaultyDisk::new(Box::new(memory()), vec![Fault::FailSync { after: 0 }]);
        assert!(disk.sync().is_err());
    }

    #[test]
    fn datasync_is_a_distinct_faultable_operation() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&events);
        let mut disk = FaultyDisk::new(Box::new(memory()), vec![Fault::FailSync { after: 2 }]);
        disk.set_failpoint(Box::new(move |event: DiskEvent| {
            log.lock().unwrap().push(event);
            Ok(())
        }));
        disk.write_at(b"x", 0).unwrap();
        disk.datasync().unwrap();
        assert!(disk.datasync().is_err());
        let events = events.lock().unwrap();
        assert_eq!(events[2].op, DiskOp::DataSync);
        assert_eq!(events[3].op, DiskOp::DataSync);
        assert_eq!(events[3].when, DiskWhen::After);
    }

    #[test]
    fn partial_sync_reports_success() {
        let inner = memory();
        let mut disk = FaultyDisk::new(Box::new(inner.clone()), vec![Fault::PartialSync { at: 0 }]);
        disk.write_at(b"data", 0).unwrap();
        disk.sync().unwrap();
        assert_eq!(inner.snapshot(), b"data");
    }

    #[test]
    fn failpoint_sees_before_and_after_events() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&events);
        let mut disk = FaultyDisk::new(Box::new(memory()), Vec::new());
        disk.set_failpoint(Box::new(move |event: DiskEvent| {
            log.lock().unwrap().push(event);
            Ok(())
        }));
        disk.write_at(b"x", 0).unwrap();
        disk.sync().unwrap();
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 4);
        assert_eq!(
            events[0],
            DiskEvent {
                operation: 0,
                op: DiskOp::Write,
                when: DiskWhen::Before,
            }
        );
        assert_eq!(events[1].when, DiskWhen::After);
        assert_eq!(events[2].op, DiskOp::Sync);
        assert_eq!(events[3].operation, 1);
    }

    #[test]
    fn fault_scripts_are_deterministic() {
        let script = vec![
            Fault::BitFlip {
                at: 1,
                byte: 0,
                mask: 0x0F,
            },
            Fault::TornWrite {
                at: 2,
                keep_bytes: 3,
            },
        ];
        let mut first = FaultyDisk::new(Box::new(memory()), script.clone());
        let mut second = FaultyDisk::new(Box::new(memory()), script);
        for disk in [&mut first, &mut second] {
            disk.write_at(b"abcd", 0).unwrap();
            disk.write_at(b"efgh", 4).unwrap();
            disk.write_at(b"ijkl", 8).unwrap();
        }
        assert_eq!(first.operations(), second.operations());
    }
}
