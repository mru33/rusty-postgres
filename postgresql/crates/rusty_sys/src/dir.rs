//! Directory durability: flushing directory entries and whole filesystems.
//!
//! Creating or renaming a file is only durable once its parent directory has
//! been flushed. [`fsync_directory`] opens the directory, flushes it and closes
//! it again; [`syncfs`] flushes every dirty inode of the filesystem behind a
//! descriptor.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::Path;

use crate::{CInt, O_CLOEXEC, O_RDONLY, fsync, open_path};

/// `O_DIRECTORY`
pub const O_DIRECTORY: CInt = 0o200000;

mod ffi {
    use super::CInt;

    unsafe extern "C" {
        pub(super) fn syncfs(fd: CInt) -> CInt;
    }
}

/// Opens `path` as a read-only directory descriptor.
///
/// # Errors
///
/// Returns `ENOTDIR` when `path` is not a directory.
pub fn open_directory(path: &Path) -> io::Result<OwnedFd> {
    open_path(path, O_RDONLY | O_DIRECTORY | O_CLOEXEC, 0)
}

/// Flushes the directory entries of `path` to stable storage.
///
/// Call this after creating, renaming or unlinking entries in the directory.
pub fn fsync_directory(path: &Path) -> io::Result<()> {
    let dir = open_directory(path)?;
    fsync(dir.as_raw_fd())
}

/// Flushes every dirty inode and metadata of the filesystem containing `fd`.
///
/// Unlike [`fsync`], which only covers one file, this waits for all pending
/// writes on the filesystem.
pub fn syncfs(fd: RawFd) -> io::Result<()> {
    // SAFETY: syncfs has no memory-safety preconditions beyond a valid fd.
    if unsafe { ffi::syncfs(fd) } < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_can_be_opened_and_flushed() {
        let dir = std::env::temp_dir().join(format!("rusty_sys_dir_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("entry");
        std::fs::write(&file, b"data").unwrap();

        let handle = open_directory(&dir).unwrap();
        fsync(handle.as_raw_fd()).unwrap();
        syncfs(handle.as_raw_fd()).unwrap();
        drop(handle);

        fsync_directory(&dir).unwrap();
        assert!(open_directory(&file).is_err());

        std::fs::remove_file(&file).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }
}
