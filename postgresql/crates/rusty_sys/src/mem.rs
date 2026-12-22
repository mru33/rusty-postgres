//! Memory hints: `madvise`, `mlock` and `munlock`.

use std::io;

use crate::{CInt, CSize, CVoid, Mmap};

/// `MADV_NORMAL`
pub const MADV_NORMAL: CInt = 0;
/// `MADV_RANDOM`
pub const MADV_RANDOM: CInt = 1;
/// `MADV_SEQUENTIAL`
pub const MADV_SEQUENTIAL: CInt = 2;
/// `MADV_WILLNEED`
pub const MADV_WILLNEED: CInt = 3;
/// `MADV_DONTNEED`
pub const MADV_DONTNEED: CInt = 4;
/// `MADV_HUGEPAGE`
pub const MADV_HUGEPAGE: CInt = 14;
/// `MADV_NOHUGEPAGE`
pub const MADV_NOHUGEPAGE: CInt = 15;

/// `_SC_PAGESIZE`
const SC_PAGESIZE: CInt = 30;

/// An advice passed to [`madvise`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryAdvice {
    /// Default access pattern.
    Normal,
    /// Expect random access.
    Random,
    /// Expect sequential access.
    Sequential,
    /// Pages will be needed soon.
    WillNeed,
    /// Pages are not needed right now.
    DontNeed,
    /// Prefer transparent huge pages.
    HugePage,
    /// Avoid transparent huge pages.
    NoHugePage,
}

impl MemoryAdvice {
    fn as_int(self) -> CInt {
        match self {
            Self::Normal => MADV_NORMAL,
            Self::Random => MADV_RANDOM,
            Self::Sequential => MADV_SEQUENTIAL,
            Self::WillNeed => MADV_WILLNEED,
            Self::DontNeed => MADV_DONTNEED,
            Self::HugePage => MADV_HUGEPAGE,
            Self::NoHugePage => MADV_NOHUGEPAGE,
        }
    }
}

mod ffi {
    use super::{CInt, CSize, CVoid};

    unsafe extern "C" {
        pub(super) fn madvise(addr: *mut CVoid, len: CSize, advice: CInt) -> CInt;
        pub(super) fn mlock(addr: *const CVoid, len: CSize) -> CInt;
        pub(super) fn munlock(addr: *const CVoid, len: CSize) -> CInt;
        pub(super) fn sysconf(name: CInt) -> i64;
    }
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

fn page_size() -> usize {
    // SAFETY: sysconf has no memory-safety preconditions.
    let size = unsafe { ffi::sysconf(SC_PAGESIZE) };
    if size > 0 { size as usize } else { 4096 }
}

/// Applies an access-pattern hint to the pages fully covered by `region`.
///
/// Partially covered pages at either edge are left alone, so the address passed
/// to the kernel is always page-aligned.
pub fn madvise(region: &Mmap, advice: MemoryAdvice) -> io::Result<()> {
    let bytes = region.as_slice();
    if bytes.is_empty() {
        return Ok(());
    }
    let page = page_size();
    let base = bytes.as_ptr() as usize;
    let start = (base + page - 1) & !(page - 1);
    let end = (base + bytes.len()) & !(page - 1);
    if start >= end {
        return Ok(());
    }
    // SAFETY: [start, end) is a page-aligned subrange of a live mapping.
    if unsafe { ffi::madvise(start as *mut CVoid, end - start, advice.as_int()) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Locks `bytes` into physical memory.
///
/// This can fail with `EPERM` or `ENOMEM` when the process's `RLIMIT_MEMLOCK`
/// is too small; callers decide whether that is fatal.
pub fn mlock(bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    // SAFETY: bytes points to a live slice of bytes.len() bytes.
    if unsafe { ffi::mlock(bytes.as_ptr().cast(), bytes.len()) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Unlocks memory previously locked with [`mlock`].
pub fn munlock(bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    // SAFETY: bytes points to a live slice of bytes.len() bytes.
    if unsafe { ffi::munlock(bytes.as_ptr().cast(), bytes.len()) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Keeps a slice locked until the guard is dropped.
#[derive(Debug)]
pub struct MlockGuard<'a> {
    bytes: &'a [u8],
}

impl Drop for MlockGuard<'_> {
    fn drop(&mut self) {
        let _ = munlock(self.bytes);
    }
}

/// Locks `bytes` and returns a guard that unlocks them on drop.
pub fn lock_memory(bytes: &[u8]) -> io::Result<MlockGuard<'_>> {
    mlock(bytes)?;
    Ok(MlockGuard { bytes })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{O_CLOEXEC, O_RDWR, open_path};

    #[test]
    fn madvise_on_mmap_region() {
        let path =
            std::env::temp_dir().join(format!("rusty_sys_madvise_{}.bin", std::process::id()));
        std::fs::write(&path, vec![0u8; 16 * 1024]).unwrap();
        let fd = open_path(&path, O_RDWR | O_CLOEXEC, 0).unwrap();
        let map = Mmap::map(std::os::fd::AsRawFd::as_raw_fd(&fd), 16 * 1024, 0, true).unwrap();
        madvise(&map, MemoryAdvice::WillNeed).unwrap();
        madvise(&map, MemoryAdvice::Sequential).unwrap();
        madvise(&map, MemoryAdvice::Random).unwrap();
        madvise(&map, MemoryAdvice::DontNeed).unwrap();
        madvise(&map, MemoryAdvice::Normal).unwrap();
        drop(map);
        drop(fd);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn mlock_respects_resource_limits() {
        let data = vec![0u8; 4096];
        match mlock(&data) {
            Ok(()) => {
                munlock(&data).unwrap();
            }
            Err(err) => {
                let code = err.raw_os_error().unwrap_or(0);
                assert!(code == 1 || code == 12, "unexpected mlock error: {err}");
            }
        }
    }
}
