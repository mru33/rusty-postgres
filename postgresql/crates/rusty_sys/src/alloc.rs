//! File space allocation: `fallocate` and `posix_fallocate`.

use std::io;
use std::ops::{BitOr, BitOrAssign};
use std::os::fd::RawFd;

use crate::{CInt, COff};

/// `FALLOC_FL_KEEP_SIZE`
pub const FALLOC_FL_KEEP_SIZE: CInt = 0x01;
/// `FALLOC_FL_PUNCH_HOLE`
pub const FALLOC_FL_PUNCH_HOLE: CInt = 0x02;
/// `FALLOC_FL_COLLAPSE_RANGE`
pub const FALLOC_FL_COLLAPSE_RANGE: CInt = 0x08;
/// `FALLOC_FL_ZERO_RANGE`
pub const FALLOC_FL_ZERO_RANGE: CInt = 0x10;

/// A combination of `FALLOC_FL_*` flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FallocateMode(CInt);

impl FallocateMode {
    /// Allocates space and extends the file when the range lies past its end.
    pub const ALLOCATE: Self = Self(0);
    /// Allocates space without changing the file size.
    pub const KEEP_SIZE: Self = Self(FALLOC_FL_KEEP_SIZE);
    /// Deallocates the range, leaving a hole that reads as zeroes.
    ///
    /// The kernel requires this to be combined with [`Self::KEEP_SIZE`].
    pub const PUNCH_HOLE: Self = Self(FALLOC_FL_PUNCH_HOLE);
    /// Allocates the range and makes it read as zeroes.
    pub const ZERO_RANGE: Self = Self(FALLOC_FL_ZERO_RANGE);

    /// The raw flag bits.
    pub fn bits(self) -> CInt {
        self.0
    }

    /// Whether every flag in `other` is present.
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl BitOr for FallocateMode {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for FallocateMode {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

mod ffi {
    use super::{CInt, COff};

    unsafe extern "C" {
        pub(super) fn fallocate(fd: CInt, mode: CInt, offset: COff, len: COff) -> CInt;
        pub(super) fn posix_fallocate(fd: CInt, offset: COff, len: COff) -> CInt;
    }
}

fn to_offset(value: u64) -> io::Result<i64> {
    i64::try_from(value).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "offset or length does not fit in a 64-bit signed off_t",
        )
    })
}

/// Manipulates the allocated space of `fd` in `[offset, offset + len)`.
///
/// `mode` selects the operation, for example
/// `FallocateMode::PUNCH_HOLE | FallocateMode::KEEP_SIZE`.
///
/// # Errors
///
/// Returns the kernel error, for example `EOPNOTSUPP` when the filesystem
/// cannot perform the requested operation.
pub fn fallocate(fd: RawFd, offset: u64, len: u64, mode: FallocateMode) -> io::Result<()> {
    let offset = to_offset(offset)?;
    let len = to_offset(len)?;
    // SAFETY: fallocate has no memory-safety preconditions beyond a valid
    // descriptor, which the caller borrows for the duration of the call.
    if unsafe { ffi::fallocate(fd, mode.bits(), offset, len) } < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Allocates disk space for `[offset, offset + len)` on `fd`.
///
/// The range is guaranteed to be backed by allocated storage, so later writes
/// cannot fail with `ENOSPC`. On Linux the kernel implementation is
/// `fallocate(fd, 0, offset, len)`, which may extend the file to cover the
/// range when it lies past the current end.
pub fn posix_fallocate(fd: RawFd, offset: u64, len: u64) -> io::Result<()> {
    let offset = to_offset(offset)?;
    let len = to_offset(len)?;
    // SAFETY: posix_fallocate has no memory-safety preconditions beyond a valid
    // descriptor; it reports errors as a positive errno instead of -1.
    let rc = unsafe { ffi::posix_fallocate(fd, offset, len) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(rc))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{O_CLOEXEC, O_CREAT, O_RDWR, open_path};
    use std::os::fd::AsRawFd;

    fn temp_file(tag: &str) -> (std::path::PathBuf, std::os::fd::OwnedFd) {
        let path = std::env::temp_dir().join(format!(
            "rusty_sys_{tag}_{}_{}.bin",
            std::process::id(),
            std::thread::current().name().unwrap_or("t")
        ));
        let fd = open_path(&path, O_RDWR | O_CREAT | O_CLOEXEC, 0o600).unwrap();
        (path, fd)
    }

    #[test]
    fn fallocate_punch_hole_zeroes_the_range() {
        let (path, fd) = temp_file("punch");
        let raw = fd.as_raw_fd();
        crate::write_all(raw, &[0xAB; 8192]).unwrap();
        let mode = FallocateMode::PUNCH_HOLE | FallocateMode::KEEP_SIZE;
        match fallocate(raw, 4096, 4096, mode) {
            Ok(()) => {}
            Err(err) if err.raw_os_error() == Some(95) => return,
            Err(err) => panic!("unexpected fallocate error: {err}"),
        }
        let data = std::fs::read(&path).unwrap();
        assert_eq!(data.len(), 8192);
        assert_eq!(&data[..4096], &[0xAB; 4096]);
        assert_eq!(&data[4096..], &[0u8; 4096]);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn posix_fallocate_reserves_space() {
        let (path, fd) = temp_file("pfalloc");
        let raw = fd.as_raw_fd();
        match posix_fallocate(raw, 0, 4096) {
            Ok(()) => {}
            Err(err) if err.raw_os_error() == Some(95) => return,
            Err(err) => panic!("unexpected posix_fallocate error: {err}"),
        }
        // Writing into the reserved range succeeds and reads back.
        crate::write_all(raw, b"reserved").unwrap();
        let data = std::fs::read(&path).unwrap();
        assert!(data.len() >= 4096);
        assert_eq!(&data[..8], b"reserved");
        std::fs::remove_file(&path).unwrap();
    }
}
