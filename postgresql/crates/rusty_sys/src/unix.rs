//! Unix (Linux first) syscall surface.
//!
//! Declarations are written by hand so that we do not depend on the `libc` crate.
//! Types follow the C ABI of the platforms we target.

use std::ffi::CString;
use std::io;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr::NonNull;

/// C `int`.
pub type CInt = i32;
/// C `unsigned int`.
pub type CUInt = u32;
/// C `void *`.
pub type CVoid = core::ffi::c_void;
/// C `size_t`.
pub type CSize = usize;
/// C `ssize_t`.
pub type CSsize = isize;
/// C `off_t` (64-bit on our targets).
pub type COff = i64;

/// `O_RDONLY`
pub const O_RDONLY: CInt = 0;
/// `O_WRONLY`
pub const O_WRONLY: CInt = 1;
/// `O_RDWR`
pub const O_RDWR: CInt = 2;
/// `O_CREAT`
pub const O_CREAT: CInt = 0o100;
/// `O_EXCL`
pub const O_EXCL: CInt = 0o200;
/// `O_TRUNC`
pub const O_TRUNC: CInt = 0o1000;
/// `O_APPEND`
pub const O_APPEND: CInt = 0o2000;
/// `O_CLOEXEC` (Linux).
pub const O_CLOEXEC: CInt = 0o2000000;
/// `O_NONBLOCK`
pub const O_NONBLOCK: CInt = 0o4000;

/// `PROT_READ`
pub const PROT_READ: CInt = 1;
/// `PROT_WRITE`
pub const PROT_WRITE: CInt = 2;
/// `MAP_SHARED`
pub const MAP_SHARED: CInt = 1;
/// `MAP_PRIVATE`
pub const MAP_PRIVATE: CInt = 2;

/// `POSIX_FADV_DONTNEED`
pub const POSIX_FADV_DONTNEED: CInt = 4;
/// `POSIX_FADV_WILLNEED`
pub const POSIX_FADV_WILLNEED: CInt = 3;

/// `F_GETFD`
const F_GETFD: CInt = 1;
/// `F_SETFD`
const F_SETFD: CInt = 2;
/// `FD_CLOEXEC`
const FD_CLOEXEC: CInt = 1;

const MAP_FAILED: *mut CVoid = usize::MAX as *mut CVoid;

/// Raw C declarations live in their own module so that wrapper names such as
/// [`read`] cannot collide with the C symbols.
mod ffi {
    use super::{CInt, COff, CSize, CSsize, CVoid};

    unsafe extern "C" {
        pub(super) fn open(path: *const core::ffi::c_char, flags: CInt, ...) -> CInt;
        pub(super) fn close(fd: CInt) -> CInt;
        pub(super) fn read(fd: CInt, buf: *mut CVoid, count: CSize) -> CSsize;
        pub(super) fn write(fd: CInt, buf: *const CVoid, count: CSize) -> CSsize;
        pub(super) fn fsync(fd: CInt) -> CInt;
        pub(super) fn fdatasync(fd: CInt) -> CInt;
        pub(super) fn mmap(
            addr: *mut CVoid,
            len: CSize,
            prot: CInt,
            flags: CInt,
            fd: CInt,
            off: COff,
        ) -> *mut CVoid;
        pub(super) fn munmap(addr: *mut CVoid, len: CSize) -> CInt;
        pub(super) fn posix_fadvise(fd: CInt, off: COff, len: COff, advice: CInt) -> CInt;
        pub(super) fn ftruncate(fd: CInt, length: COff) -> CInt;
        pub(super) fn fcntl(fd: CInt, cmd: CInt, ...) -> CInt;
    }
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

/// Opens a path and returns an owned file descriptor (`O_CLOEXEC` is the caller's job).
pub fn open_path(path: &Path, flags: CInt, mode: CUInt) -> io::Result<OwnedFd> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // SAFETY: c_path is a valid NUL-terminated string for the duration of the call.
    let fd = unsafe { ffi::open(c_path.as_ptr(), flags, mode) };
    if fd < 0 {
        return Err(last_error());
    }
    // SAFETY: fd is a fresh descriptor owned by us and not used elsewhere.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Reads once into `buf`.
pub fn read(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: buf is valid for writes of buf.len() bytes; fd is provided by the caller.
    let n = unsafe { ffi::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        return Err(last_error());
    }
    Ok(n as usize)
}

/// Writes the whole buffer, retrying short writes and `EINTR`.
pub fn write_all(fd: RawFd, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        // SAFETY: buf is valid for reads of buf.len() bytes; fd is caller-provided.
        let n = unsafe { ffi::write(fd, buf.as_ptr().cast(), buf.len()) };
        if n < 0 {
            let err = last_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        buf = &buf[n as usize..];
    }
    Ok(())
}

/// Flushes file data and metadata to stable storage.
pub fn fsync(fd: RawFd) -> io::Result<()> {
    // SAFETY: fsync has no memory-safety preconditions beyond a valid fd.
    if unsafe { ffi::fsync(fd) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Flushes file data (not necessarily metadata) to stable storage.
pub fn fdatasync(fd: RawFd) -> io::Result<()> {
    // SAFETY: same as fsync.
    if unsafe { ffi::fdatasync(fd) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Truncates or extends a file to `len` bytes.
pub fn ftruncate(fd: RawFd, len: COff) -> io::Result<()> {
    // SAFETY: ftruncate has no memory-safety preconditions beyond a valid fd.
    if unsafe { ffi::ftruncate(fd, len) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Whether `fd` is close-on-exec.
pub fn is_cloexec(fd: RawFd) -> io::Result<bool> {
    // SAFETY: F_GETFD takes no extra argument and only reads descriptor flags.
    let flags = unsafe { ffi::fcntl(fd, F_GETFD) };
    if flags < 0 {
        Err(last_error())
    } else {
        Ok(flags & FD_CLOEXEC != 0)
    }
}

/// Sets or clears the close-on-exec flag of `fd`.
///
/// New descriptors should be created with `O_CLOEXEC` instead; this is for
/// descriptors inherited from elsewhere.
pub fn set_cloexec(fd: RawFd, cloexec: bool) -> io::Result<()> {
    // SAFETY: F_GETFD takes no extra argument and only reads descriptor flags.
    let flags = unsafe { ffi::fcntl(fd, F_GETFD) };
    if flags < 0 {
        return Err(last_error());
    }
    let flags = if cloexec {
        flags | FD_CLOEXEC
    } else {
        flags & !FD_CLOEXEC
    };
    // SAFETY: F_SETFD takes the new descriptor flags as an integer argument.
    if unsafe { ffi::fcntl(fd, F_SETFD, flags) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Hints the kernel about future access patterns.
pub fn fadvise(fd: RawFd, offset: COff, len: COff, advice: CInt) -> io::Result<()> {
    // SAFETY: posix_fadvise has no memory-safety preconditions.
    let rc = unsafe { ffi::posix_fadvise(fd, offset, len, advice) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(rc))
    }
}

/// A read-only or writable shared memory mapping.
#[derive(Debug)]
pub struct Mmap {
    ptr: NonNull<u8>,
    len: usize,
}

impl Mmap {
    /// Maps `len` bytes of `fd` starting at `offset`.
    ///
    /// The file must be at least `offset + len` bytes long.
    pub fn map(fd: RawFd, len: usize, offset: COff, writable: bool) -> io::Result<Self> {
        if len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot map zero bytes",
            ));
        }
        let prot = if writable {
            PROT_READ | PROT_WRITE
        } else {
            PROT_READ
        };
        // SAFETY: mmap with a valid fd/offset; the returned pointer is checked below.
        let ptr = unsafe { ffi::mmap(std::ptr::null_mut(), len, prot, MAP_SHARED, fd, offset) };
        if ptr == MAP_FAILED || ptr.is_null() {
            return Err(last_error());
        }
        // SAFETY: mmap succeeded and returned a non-null pointer for `len` bytes.
        Ok(Self {
            ptr: unsafe { NonNull::new_unchecked(ptr.cast()) },
            len,
        })
    }

    /// Views the mapping as bytes.
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: the mapping is valid for `len` bytes while `self` is alive.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    /// Views the mapping as mutable bytes.
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: the mapping is valid and writable (if requested) for `len` bytes,
        // and `&mut self` guarantees exclusive access.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }

    /// Length in bytes.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the mapping is empty (never true in practice; mappings are non-zero).
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Drop for Mmap {
    fn drop(&mut self) {
        // SAFETY: we own this mapping and it is unmapped exactly once.
        unsafe {
            ffi::munmap(self.ptr.as_ptr().cast(), self.len);
        }
    }
}

/// Closes a raw descriptor.
pub fn close(fd: RawFd) -> io::Result<()> {
    // SAFETY: the caller transfers ownership of fd to this call.
    if unsafe { ffi::close(fd) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_dev_null_and_read_eof() {
        let fd = open_path(Path::new("/dev/null"), O_RDONLY | O_CLOEXEC, 0).unwrap();
        let mut buf = [0u8; 8];
        let n = read(std::os::fd::AsRawFd::as_raw_fd(&fd), &mut buf).unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn map_a_file_roundtrip() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("rusty_sys_mmap_{}.bin", std::process::id()));
        std::fs::write(&path, b"hello columnar world").unwrap();
        let fd = open_path(&path, O_RDWR | O_CLOEXEC, 0).unwrap();
        let raw = std::os::fd::AsRawFd::as_raw_fd(&fd);
        let mut map = Mmap::map(raw, 20, 0, true).unwrap();
        assert_eq!(&map.as_slice()[..5], b"hello");
        map.as_mut_slice()[0] = b'H';
        drop(map);
        drop(fd);
        assert_eq!(std::fs::read(&path).unwrap()[0], b'H');
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn cloexec_flag_roundtrips() {
        let fd = open_path(Path::new("/dev/null"), O_RDONLY | O_CLOEXEC, 0).unwrap();
        let raw = std::os::fd::AsRawFd::as_raw_fd(&fd);
        assert!(is_cloexec(raw).unwrap());
        set_cloexec(raw, false).unwrap();
        assert!(!is_cloexec(raw).unwrap());
        set_cloexec(raw, true).unwrap();
        assert!(is_cloexec(raw).unwrap());
    }

    #[test]
    fn ftruncate_grows_file() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("rusty_sys_trunc_{}.bin", std::process::id()));
        let fd = open_path(&path, O_RDWR | O_CREAT | O_CLOEXEC, 0o600).unwrap();
        let raw = std::os::fd::AsRawFd::as_raw_fd(&fd);
        ftruncate(raw, 8192).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 8192);
        drop(fd);
        std::fs::remove_file(&path).unwrap();
    }
}
