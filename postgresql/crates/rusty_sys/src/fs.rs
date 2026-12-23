//! Modern Linux file primitives: `statx`, `openat2`, `memfd_create`, seals,
//! `close_range`, `renameat2` and `pidfd_getfd`.
//!
//! `openat2` and `pidfd_getfd` have no stable C wrappers, so they are issued
//! through `syscall(2)`; the remaining calls use the C library entry points.
//! All paths are copied into NUL-terminated buffers, and all descriptors leave
//! this module as [`OwnedFd`] values.

use std::ffi::CString;
use std::io;
use std::ops::{BitOr, BitOrAssign};
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::Duration;

use crate::{CInt, CUInt};

/// `AT_FDCWD`
pub const AT_FDCWD: RawFd = -100;
/// `AT_SYMLINK_NOFOLLOW`
pub const AT_SYMLINK_NOFOLLOW: CInt = 0x100;
/// `AT_EMPTY_PATH`
pub const AT_EMPTY_PATH: CInt = 0x1000;

/// `F_ADD_SEALS`
pub const F_ADD_SEALS: CInt = 1033;
/// `F_GET_SEALS`
pub const F_GET_SEALS: CInt = 1034;
/// `F_DUPFD`
#[cfg(test)]
const F_DUPFD: CInt = 0;
/// `F_GETFD`
#[cfg(test)]
const F_GETFD: CInt = 1;

/// `__NR_openat2` on the 64-bit Linux syscall tables.
const SYS_OPENAT2: i64 = 437;
/// `__NR_pidfd_getfd` on the 64-bit Linux syscall tables.
const SYS_PIDFD_GETFD: i64 = 438;
/// `ENOSYS`
const ENOSYS: CInt = 38;

/// Flags for [`statx`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AtFlags(u32);

impl AtFlags {
    /// No flags.
    pub const NONE: Self = Self(0);
    /// Do not follow a trailing symbolic link.
    pub const SYMLINK_NOFOLLOW: Self = Self(AT_SYMLINK_NOFOLLOW as u32);
    /// Operate on `dirfd` itself when the path is empty.
    pub const EMPTY_PATH: Self = Self(AT_EMPTY_PATH as u32);

    /// The raw flag bits.
    pub fn bits(self) -> CInt {
        self.0 as CInt
    }
}

impl BitOr for AtFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for AtFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// Fields requested from [`statx`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatxMask(u32);

impl StatxMask {
    /// File type.
    pub const TYPE: Self = Self(0x1);
    /// Permission bits.
    pub const MODE: Self = Self(0x2);
    /// Link count.
    pub const NLINK: Self = Self(0x4);
    /// Owner user id.
    pub const UID: Self = Self(0x8);
    /// Owner group id.
    pub const GID: Self = Self(0x10);
    /// Access time.
    pub const ATIME: Self = Self(0x20);
    /// Modification time.
    pub const MTIME: Self = Self(0x40);
    /// Status change time.
    pub const CTIME: Self = Self(0x80);
    /// Inode number.
    pub const INO: Self = Self(0x100);
    /// File size.
    pub const SIZE: Self = Self(0x200);
    /// Allocated blocks.
    pub const BLOCKS: Self = Self(0x400);
    /// Birth time.
    pub const BTIME: Self = Self(0x800);
    /// The traditional `stat` fields (`STATX_BASIC_STATS`).
    pub const BASIC_STATS: Self = Self(0x7ff);
    /// Mount id.
    pub const MNT_ID: Self = Self(0x1000);
    /// Everything this crate exposes.
    pub const ALL: Self = Self(0xfff);

    /// The raw mask bits.
    pub fn bits(self) -> u32 {
        self.0
    }
}

impl BitOr for StatxMask {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for StatxMask {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// A timestamp returned by [`statx`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatxTimestamp {
    /// Seconds since the Unix epoch.
    pub sec: i64,
    /// Nanoseconds within the second.
    pub nsec: u32,
}

impl StatxTimestamp {
    /// The timestamp as a duration since the Unix epoch, if it is not
    /// negative.
    pub fn as_duration(&self) -> Option<Duration> {
        if self.sec < 0 || self.nsec >= 1_000_000_000 {
            None
        } else {
            Some(Duration::new(self.sec as u64, self.nsec))
        }
    }
}

/// Owned copy of `struct statx`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Statx {
    /// Which of the remaining fields the kernel filled in.
    pub mask: u32,
    /// Preferred I/O block size.
    pub block_size: u32,
    /// File attributes.
    pub attributes: u64,
    /// Hard link count.
    pub nlink: u32,
    /// Owner user id.
    pub uid: u32,
    /// Owner group id.
    pub gid: u32,
    /// File type and permission bits.
    pub mode: u16,
    /// Inode number.
    pub inode: u64,
    /// File size in bytes.
    pub size: u64,
    /// Allocated blocks (512-byte units).
    pub blocks: u64,
    /// Last access time.
    pub atime: StatxTimestamp,
    /// Creation time.
    pub btime: StatxTimestamp,
    /// Status change time.
    pub ctime: StatxTimestamp,
    /// Last modification time.
    pub mtime: StatxTimestamp,
    /// Device id of the file itself.
    pub rdev_major: u32,
    /// Minor part of the file's device id.
    pub rdev_minor: u32,
    /// Major part of the containing device.
    pub dev_major: u32,
    /// Minor part of the containing device.
    pub dev_minor: u32,
    /// Mount id of the containing mount.
    pub mount_id: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct StatxTimestampRaw {
    tv_sec: i64,
    tv_nsec: u32,
    reserved: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct StatxRaw {
    mask: u32,
    blksize: u32,
    attributes: u64,
    nlink: u32,
    uid: u32,
    gid: u32,
    mode: u16,
    spare0: u16,
    ino: u64,
    size: u64,
    blocks: u64,
    attributes_mask: u64,
    atime: StatxTimestampRaw,
    btime: StatxTimestampRaw,
    ctime: StatxTimestampRaw,
    mtime: StatxTimestampRaw,
    rdev_major: u32,
    rdev_minor: u32,
    dev_major: u32,
    dev_minor: u32,
    mnt_id: u64,
    dio_mem_align: u32,
    dio_offset_align: u32,
    spare: [u64; 12],
}

fn timestamp(raw: StatxTimestampRaw) -> StatxTimestamp {
    StatxTimestamp {
        sec: raw.tv_sec,
        nsec: raw.tv_nsec,
    }
}

impl StatxRaw {
    fn into_statx(self) -> Statx {
        Statx {
            mask: self.mask,
            block_size: self.blksize,
            attributes: self.attributes,
            nlink: self.nlink,
            uid: self.uid,
            gid: self.gid,
            mode: self.mode,
            inode: self.ino,
            size: self.size,
            blocks: self.blocks,
            atime: timestamp(self.atime),
            btime: timestamp(self.btime),
            ctime: timestamp(self.ctime),
            mtime: timestamp(self.mtime),
            rdev_major: self.rdev_major,
            rdev_minor: self.rdev_minor,
            dev_major: self.dev_major,
            dev_minor: self.dev_minor,
            mount_id: self.mnt_id,
        }
    }
}

/// `RESOLVE_*` flags for [`openat2`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Resolve(u64);

impl Resolve {
    /// No restrictions.
    pub const NONE: Self = Self(0);
    /// Disallow crossing mount points.
    pub const NO_XDEV: Self = Self(0x01);
    /// Disallow magic links such as `/proc/self/fd`.
    pub const NO_MAGICLINKS: Self = Self(0x02);
    /// Disallow symbolic links.
    pub const NO_SYMLINKS: Self = Self(0x04);
    /// Resolve only paths below the directory descriptor.
    pub const BENEATH: Self = Self(0x08);
    /// Treat the directory descriptor as the root of the path.
    pub const IN_ROOT: Self = Self(0x10);
    /// Reject cached lookups.
    pub const CACHED: Self = Self(0x20);

    /// The raw flag bits.
    pub fn bits(self) -> u64 {
        self.0
    }
}

impl BitOr for Resolve {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for Resolve {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// Arguments for [`openat2`], mirroring `struct open_how`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenHow {
    /// `O_*` flags.
    pub flags: CInt,
    /// Mode used when creating a file.
    pub mode: u32,
    /// Path resolution restrictions.
    pub resolve: Resolve,
}

impl OpenHow {
    /// Builds a request with the given `O_*` flags and creation mode.
    pub fn new(flags: CInt, mode: u32) -> Self {
        Self {
            flags,
            mode,
            resolve: Resolve::NONE,
        }
    }

    /// Adds path resolution restrictions.
    pub fn with_resolve(mut self, resolve: Resolve) -> Self {
        self.resolve = resolve;
        self
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct OpenHowRaw {
    flags: u64,
    mode: u64,
    resolve: u64,
}

/// Flags for [`memfd_create`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemfdFlags(u32);

impl MemfdFlags {
    /// No flags.
    pub const NONE: Self = Self(0);
    /// Close the descriptor on exec.
    pub const CLOEXEC: Self = Self(1);
    /// Allow adding seals later.
    pub const ALLOW_SEALING: Self = Self(2);

    /// The raw flag bits.
    pub fn bits(self) -> u32 {
        self.0
    }
}

impl BitOr for MemfdFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for MemfdFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// Seals applied to a memfd.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seals(u32);

impl Seals {
    /// No seals.
    pub const NONE: Self = Self(0);
    /// Prevent adding further seals.
    pub const SEAL: Self = Self(0x1);
    /// Prevent shrinking.
    pub const SHRINK: Self = Self(0x2);
    /// Prevent growing.
    pub const GROW: Self = Self(0x4);
    /// Prevent writing.
    pub const WRITE: Self = Self(0x8);
    /// Prevent writing to files created from this one.
    pub const FUTURE_WRITE: Self = Self(0x10);
    /// Every seal this crate knows.
    pub const ALL: Self = Self(0x1f);

    /// The raw seal bits.
    pub fn bits(self) -> CInt {
        self.0 as CInt
    }

    /// Whether every bit in `other` is present.
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl BitOr for Seals {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for Seals {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// Flags for [`close_range`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CloseRangeFlags(u32);

impl CloseRangeFlags {
    /// Close the descriptors.
    pub const NONE: Self = Self(0);
    /// Unshare the descriptor table first.
    pub const UNSHARE: Self = Self(1 << 1);
    /// Only set close-on-exec instead of closing.
    pub const CLOEXEC: Self = Self(1 << 2);

    /// The raw flag bits.
    pub fn bits(self) -> u32 {
        self.0
    }
}

impl BitOr for CloseRangeFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// Flags for [`renameat2`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenameFlags(u32);

impl RenameFlags {
    /// Fail if `new` already exists.
    pub const NOREPLACE: Self = Self(1);
    /// Atomically exchange `old` and `new`.
    pub const EXCHANGE: Self = Self(2);
    /// Leave a whiteout at the old location (overlay filesystems).
    pub const WHITEOUT: Self = Self(4);

    /// The raw flag bits.
    pub fn bits(self) -> u32 {
        self.0
    }
}

impl BitOr for RenameFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

mod ffi {
    use super::{CInt, CUInt, OpenHowRaw, StatxRaw};

    unsafe extern "C" {
        pub(super) fn statx(
            dirfd: CInt,
            pathname: *const core::ffi::c_char,
            flags: CInt,
            mask: CUInt,
            statxbuf: *mut StatxRaw,
        ) -> CInt;
        pub(super) fn syscall(number: i64, ...) -> i64;
        pub(super) fn memfd_create(name: *const core::ffi::c_char, flags: CUInt) -> CInt;
        pub(super) fn fcntl(fd: CInt, cmd: CInt, ...) -> CInt;
        pub(super) fn close_range(first: CUInt, last: CUInt, flags: CUInt) -> CInt;
        pub(super) fn renameat2(
            olddirfd: CInt,
            oldpath: *const core::ffi::c_char,
            newdirfd: CInt,
            newpath: *const core::ffi::c_char,
            flags: CUInt,
        ) -> CInt;
    }

    // Referenced so the raw type stays tied to the syscall that fills it.
    pub(super) fn openat2_call(
        dirfd: CInt,
        path: *const core::ffi::c_char,
        how: *const OpenHowRaw,
    ) -> i64 {
        // SAFETY: the caller passes a NUL-terminated path and a live open_how;
        // the size argument is the exact size of the struct the kernel expects.
        unsafe {
            syscall(
                super::SYS_OPENAT2,
                dirfd as u32 as u64,
                path as u64,
                how as u64,
                std::mem::size_of::<OpenHowRaw>() as u64,
            )
        }
    }
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

fn nul_input(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{what} contains an interior NUL"),
    )
}

fn path_cstring(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| nul_input("path"))
}

/// Returns metadata for `path` relative to `dirfd`.
///
/// `dirfd` may be [`AT_FDCWD`], and with [`AtFlags::EMPTY_PATH`] an empty path
/// refers to `dirfd` itself.
pub fn statx(dirfd: RawFd, path: &Path, flags: AtFlags, mask: StatxMask) -> io::Result<Statx> {
    let path = path_cstring(path)?;
    let mut raw = StatxRaw::default();
    // SAFETY: path is NUL-terminated and raw is a writable statx buffer of the
    // full size expected by the kernel.
    if unsafe { ffi::statx(dirfd, path.as_ptr(), flags.bits(), mask.bits(), &mut raw) } < 0 {
        return Err(last_error());
    }
    Ok(raw.into_statx())
}

/// Returns metadata for `path`, following a trailing symlink when requested.
pub fn statx_path(path: &Path, follow_symlinks: bool) -> io::Result<Statx> {
    let flags = if follow_symlinks {
        AtFlags::NONE
    } else {
        AtFlags::SYMLINK_NOFOLLOW
    };
    statx(
        AT_FDCWD,
        path,
        flags,
        StatxMask::BASIC_STATS | StatxMask::MNT_ID,
    )
}

fn map_openat2_error(err: io::Error) -> io::Error {
    if err.raw_os_error() == Some(ENOSYS) {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "openat2 is not available on this kernel",
        )
    } else {
        err
    }
}

/// Opens `path` relative to `dirfd` with `how` describing flags and resolution.
///
/// # Errors
///
/// Returns [`io::ErrorKind::Unsupported`] when the kernel predates `openat2`
/// (Linux 5.6), and the usual `ENOENT`, `ELOOP`, `EXDEV` or `EACCES` errors for
/// rejected paths.
pub fn openat2(dirfd: RawFd, path: &Path, how: &OpenHow) -> io::Result<OwnedFd> {
    let path = path_cstring(path)?;
    let raw = OpenHowRaw {
        flags: how.flags as u32 as u64,
        mode: u64::from(how.mode),
        resolve: how.resolve.bits(),
    };
    let rc = ffi::openat2_call(dirfd, path.as_ptr(), &raw);
    if rc < 0 {
        return Err(map_openat2_error(last_error()));
    }
    let fd = CInt::try_from(rc)
        .map_err(|_| io::Error::other("openat2 returned an out-of-range descriptor"))?;
    // SAFETY: fd is a fresh descriptor owned by us.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Creates an anonymous, sealable in-memory file.
pub fn memfd_create(name: &str, flags: MemfdFlags) -> io::Result<OwnedFd> {
    let name = CString::new(name).map_err(|_| nul_input("name"))?;
    // SAFETY: name is NUL-terminated and flags is a plain integer word.
    let fd = unsafe { ffi::memfd_create(name.as_ptr(), flags.bits()) };
    if fd < 0 {
        return Err(last_error());
    }
    // SAFETY: fd is a fresh descriptor owned by us.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Adds seals to a memfd created with [`MemfdFlags::ALLOW_SEALING`].
pub fn add_seals(fd: RawFd, seals: Seals) -> io::Result<()> {
    // SAFETY: F_ADD_SEALS takes an integer seal mask as its third argument.
    if unsafe { ffi::fcntl(fd, F_ADD_SEALS, seals.bits()) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Returns the seals currently applied to a memfd.
pub fn get_seals(fd: RawFd) -> io::Result<Seals> {
    // SAFETY: F_GET_SEALS takes no extra argument.
    let rc = unsafe { ffi::fcntl(fd, F_GET_SEALS) };
    if rc < 0 {
        Err(last_error())
    } else {
        Ok(Seals(rc as u32))
    }
}

/// Closes (or marks close-on-exec) every descriptor in `first..=last`.
///
/// # Errors
///
/// Returns `EINVAL` when `first` is greater than `last`.
pub fn close_range(first: u32, last: u32, flags: CloseRangeFlags) -> io::Result<()> {
    // SAFETY: close_range has no memory-safety preconditions.
    if unsafe { ffi::close_range(first, last, flags.bits()) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Renames `old` to `new`, applying `flags`.
pub fn renameat2(old: &Path, new: &Path, flags: RenameFlags) -> io::Result<()> {
    let old = path_cstring(old)?;
    let new = path_cstring(new)?;
    // SAFETY: both paths are NUL-terminated and the descriptors are AT_FDCWD.
    if unsafe { ffi::renameat2(AT_FDCWD, old.as_ptr(), AT_FDCWD, new.as_ptr(), flags.bits()) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Duplicates `target_fd` from the process behind `pidfd`.
///
/// `flags` is currently zero. The caller needs ptrace attach permission over
/// the target process.
pub fn pidfd_getfd(pidfd: RawFd, target_fd: RawFd, flags: u32) -> io::Result<OwnedFd> {
    // SAFETY: the syscall takes three integers and returns a descriptor or
    // -errno; the descriptor is adopted only after the success check.
    let rc = unsafe {
        ffi::syscall(
            SYS_PIDFD_GETFD,
            pidfd as u32 as u64,
            target_fd as u32 as u64,
            u64::from(flags),
        )
    };
    if rc < 0 {
        return Err(last_error());
    }
    let fd = CInt::try_from(rc)
        .map_err(|_| io::Error::other("pidfd_getfd returned an out-of-range descriptor"))?;
    // SAFETY: fd is a fresh descriptor owned by us.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(test)]
fn dup_from(fd: RawFd, min: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: F_DUPFD takes an integer minimum descriptor and returns a new
    // descriptor, which is adopted only after the success check.
    let new = unsafe { ffi::fcntl(fd, F_DUPFD, min) };
    if new < 0 {
        return Err(last_error());
    }
    // SAFETY: new is a fresh descriptor owned by us.
    Ok(unsafe { OwnedFd::from_raw_fd(new) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{O_CLOEXEC, O_RDONLY, open_directory};
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, symlink};

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "rusty_sys_fs_{tag}_{}_{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("t")
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn statx_matches_std_metadata() {
        let dir = temp_dir("statx");
        let path = dir.join("file.bin");
        std::fs::write(&path, b"statx payload").unwrap();
        let info = statx_path(&path, true).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(info.size, meta.len());
        assert_eq!(u64::from(info.mode), meta.mode() as u64);
        assert_eq!(info.uid, meta.uid());
        assert_eq!(info.gid, meta.gid());
        assert_eq!(info.inode, meta.ino());
        assert_eq!(info.mtime.sec, meta.mtime());
        assert!(info.mask & StatxMask::SIZE.bits() != 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn statx_reports_symlinks_without_following() {
        let dir = temp_dir("statx_link");
        let target = dir.join("target");
        let link = dir.join("link");
        std::fs::write(&target, b"x").unwrap();
        symlink(&target, &link).unwrap();
        let nofollow = statx_path(&link, false).unwrap();
        let followed = statx_path(&link, true).unwrap();
        assert_eq!(nofollow.mode & 0o170000, 0o120000);
        assert_eq!(followed.mode & 0o170000, 0o100000);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn openat2_resolves_under_directory() {
        let dir = temp_dir("openat2");
        std::fs::write(dir.join("data"), b"beneath").unwrap();
        let dirfd = open_directory(&dir).unwrap();
        let how = OpenHow::new(O_RDONLY, 0).with_resolve(Resolve::BENEATH);
        let fd = openat2(dirfd.as_raw_fd(), Path::new("data"), &how).unwrap();
        let mut buf = [0u8; 7];
        assert_eq!(crate::read(fd.as_raw_fd(), &mut buf).unwrap(), 7);
        assert_eq!(&buf, b"beneath");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn openat2_rejects_symlinks_and_escapes() {
        let dir = temp_dir("openat2_reject");
        std::fs::write(dir.join("target"), b"x").unwrap();
        symlink(dir.join("target"), dir.join("link")).unwrap();
        let dirfd = open_directory(&dir).unwrap();
        let no_symlinks = OpenHow::new(O_RDONLY, 0).with_resolve(Resolve::NO_SYMLINKS);
        let err = openat2(dirfd.as_raw_fd(), Path::new("link"), &no_symlinks).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(40)); // ELOOP
        let beneath = OpenHow::new(O_RDONLY, 0).with_resolve(Resolve::BENEATH);
        let err = openat2(dirfd.as_raw_fd(), Path::new("../escape"), &beneath).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(18)); // EXDEV
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn openat2_maps_missing_syscall_to_unsupported() {
        let mapped = map_openat2_error(io::Error::from_raw_os_error(ENOSYS));
        assert_eq!(mapped.kind(), io::ErrorKind::Unsupported);
        let other = map_openat2_error(io::Error::from_raw_os_error(2));
        assert_eq!(other.raw_os_error(), Some(2));
    }

    #[test]
    fn memfd_write_read_and_seals() {
        let fd = memfd_create(
            "rusty_sys_memfd",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )
        .unwrap();
        let raw = fd.as_raw_fd();
        let mut file = std::fs::File::from(fd);
        file.write_all(b"memfd bytes").unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut buf = String::new();
        file.read_to_string(&mut buf).unwrap();
        assert_eq!(buf, "memfd bytes");

        let seals = Seals::WRITE | Seals::SHRINK | Seals::GROW | Seals::SEAL;
        add_seals(raw, seals).unwrap();
        let current = get_seals(raw).unwrap();
        assert!(current.contains(seals));
        assert!(
            file.write_all(b"x").is_err(),
            "SEAL_WRITE must reject writes"
        );
        assert!(
            file.set_len(0).is_err(),
            "SEAL_SHRINK must reject shrinking"
        );
    }

    #[test]
    fn close_range_closes_a_dup_set() {
        use std::os::fd::IntoRawFd;

        let (reader, _writer) = crate::pipe2(O_CLOEXEC).unwrap();
        let first = dup_from(reader.as_raw_fd(), 120).unwrap();
        let second = dup_from(reader.as_raw_fd(), 121).unwrap();
        let low = first.into_raw_fd();
        let high = second.into_raw_fd();
        assert_eq!(high, low + 1);
        close_range(low as u32, high as u32, CloseRangeFlags::NONE).unwrap();
        for fd in [low, high] {
            let err = get_seals(fd).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(9)); // EBADF
        }
    }

    #[test]
    fn close_range_can_set_cloexec() {
        let (reader, _writer) = crate::pipe2(0).unwrap();
        let dup = dup_from(reader.as_raw_fd(), 130).unwrap();
        let fd = dup.as_raw_fd();
        close_range(fd as u32, fd as u32, CloseRangeFlags::CLOEXEC).unwrap();
        // F_GETFD reports descriptor flags without an extra argument.
        // SAFETY: F_GETFD only reads a flag from a live descriptor.
        let flags = unsafe { ffi::fcntl(fd, F_GETFD) };
        assert!(flags >= 0 && flags & 1 != 0);
    }

    #[test]
    fn renameat2_exchanges_files() {
        let dir = temp_dir("rename_exchange");
        let a = dir.join("a");
        let b = dir.join("b");
        std::fs::write(&a, b"aaa").unwrap();
        std::fs::write(&b, b"bbb").unwrap();
        renameat2(&a, &b, RenameFlags::EXCHANGE).unwrap();
        assert_eq!(std::fs::read(&a).unwrap(), b"bbb");
        assert_eq!(std::fs::read(&b).unwrap(), b"aaa");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn renameat2_noreplace_refuses_existing_target() {
        let dir = temp_dir("rename_noreplace");
        let a = dir.join("a");
        let b = dir.join("b");
        let c = dir.join("c");
        std::fs::write(&a, b"aaa").unwrap();
        std::fs::write(&b, b"bbb").unwrap();
        let err = renameat2(&a, &b, RenameFlags::NOREPLACE).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(17)); // EEXIST
        renameat2(&a, &c, RenameFlags::NOREPLACE).unwrap();
        assert!(!a.exists());
        assert_eq!(std::fs::read(&c).unwrap(), b"aaa");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pidfd_getfd_duplicates_a_child_descriptor() {
        use crate::{Signal, pidfd_open, posix_spawn};
        let mut child =
            posix_spawn(Path::new("/bin/sleep"), &["sleep", "30"], &[], None, None).unwrap();
        let pidfd = pidfd_open(child.pid(), 0).unwrap();
        match pidfd_getfd(pidfd.as_raw_fd(), 0, 0) {
            Ok(dup) => {
                assert!(dup.as_raw_fd() >= 0);
            }
            // EPERM: ptrace restrictions; ENOSYS: kernel too old.
            Err(err) if matches!(err.raw_os_error(), Some(1) | Some(38)) => {}
            Err(err) => panic!("pidfd_getfd failed: {err}"),
        }
        child.kill(Signal::Term).unwrap();
        child.wait().unwrap();
    }
}
