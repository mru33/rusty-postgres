//! Small filesystem helpers shared by the WAL modules.

use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

/// Flushes a directory's entries (creates, renames, unlinks) to stable storage.
pub(crate) fn fsync_dir(dir: &Path) -> io::Result<()> {
    let fd = rusty_sys::open_path(dir, rusty_sys::O_RDONLY | rusty_sys::O_CLOEXEC, 0)?;
    rusty_sys::fsync(fd.as_raw_fd())
}
