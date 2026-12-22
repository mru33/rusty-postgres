//! Small filesystem helpers shared by the WAL modules.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::Path;

use crate::error::WalError;

/// Flushes a directory's entries (creates, renames, unlinks) to stable storage.
pub(crate) fn fsync_dir(dir: &Path) -> io::Result<()> {
    let fd = rusty_sys::open_path(dir, rusty_sys::O_RDONLY | rusty_sys::O_CLOEXEC, 0)?;
    rusty_sys::fsync(fd.as_raw_fd())
}

/// Writes `bytes` to `path` atomically.
///
/// The data goes to `<name>.tmp`, is fsynced, renamed over the target and the
/// parent directory is fsynced.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), WalError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .ok_or_else(|| WalError::InvalidConfig("path has no file name".to_string()))?;
    let tmp = parent.join(format!("{}.tmp", file_name.to_string_lossy()));
    {
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.flush()?;
        rusty_sys::fsync(file.as_raw_fd())?;
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(WalError::Io(err));
    }
    fsync_dir(parent)?;
    Ok(())
}
