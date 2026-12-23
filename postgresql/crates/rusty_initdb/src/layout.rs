//! Directory creation and permission handling for the data directory.

use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::error::InitdbError;

/// Permission bits for the data directory and its subdirectories.
pub const DATA_DIR_MODE: u32 = 0o700;
/// Permission bits for files inside the data directory.
pub const FILE_MODE: u32 = 0o600;
/// Permission bits for directories when group access is allowed.
pub const GROUP_DIR_MODE: u32 = 0o750;
/// Permission bits for files when group access is allowed.
pub const GROUP_FILE_MODE: u32 = 0o640;
/// Name of the cluster format version file.
pub const VERSION_FILE: &str = "PG_VERSION";
/// Subdirectories created below `PGDATA`.
///
/// `base/1` is the per-database directory for the bootstrap database, which is
/// where [`rusty_catalog::CatalogStore`] keeps its system relation heaps.
pub const DATA_DIRECTORIES: &[&str] = &[
    "base",
    "base/1",
    "global",
    "pg_wal",
    "pg_xact",
    "pg_twophase",
    "pg_multixact",
    "pg_subtrans",
    "pg_tblspc",
    "pg_stat",
    "pg_stat_tmp",
    "pg_replslot",
];
/// Configuration files written below `PGDATA`.
pub const CONFIG_FILES: &[&str] = &[
    "pg_hba.conf",
    "pg_ident.conf",
    "postgresql.conf",
    "postgresql.auto.conf",
];

/// Returns `true` if the path contains a NUL byte, which no operating-system
/// path API accepts.
pub fn contains_nul(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().contains(&0)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str().encode_wide().any(|unit| unit == 0)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        false
    }
}

/// Joins `path` onto `cwd` when it is relative.
///
/// No lexical cleanup is performed: `.` and `..` components are preserved so
/// the result names the same location the caller asked for.
pub fn make_absolute(path: &Path, cwd: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

/// Validates a data directory argument and makes it absolute.
///
/// An empty path or a path containing a NUL byte is rejected. Relative paths
/// are resolved against the current working directory; the directory does not
/// have to exist yet.
pub fn resolve_data_directory(path: &Path) -> Result<PathBuf, InitdbError> {
    if path.as_os_str().is_empty() || contains_nul(path) {
        return Err(InitdbError::InvalidPath(path.to_path_buf()));
    }
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let cwd = env::current_dir().map_err(|err| InitdbError::io(".", err))?;
    Ok(make_absolute(path, &cwd))
}

/// Creates `PGDATA` (and its parents) or validates an existing directory.
///
/// An existing non-empty directory is an error unless `force` is set, in
/// which case a warning is written to `err` and existing files are left in
/// place. The directory is always given [`DATA_DIR_MODE`] permissions.
pub fn create_data_directory(
    pgdata: &Path,
    force: bool,
    err: &mut dyn Write,
) -> Result<(), InitdbError> {
    match fs::metadata(pgdata) {
        Ok(metadata) => {
            if !metadata.is_dir() {
                return Err(InitdbError::InvalidPath(pgdata.to_path_buf()));
            }
            let mut entries =
                fs::read_dir(pgdata).map_err(|error| InitdbError::io(pgdata, error))?;
            let not_empty = entries.next().is_some();
            if not_empty && !force {
                return Err(InitdbError::DirectoryNotEmpty(pgdata.to_path_buf()));
            }
            if not_empty {
                writeln!(
                    err,
                    "warning: directory \"{}\" is not empty; continuing because --force was given",
                    pgdata.display()
                )
                .map_err(|error| InitdbError::io(pgdata, error))?;
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(pgdata).map_err(|error| InitdbError::io(pgdata, error))?;
        }
        Err(error) => return Err(InitdbError::io(pgdata, error)),
    }
    set_mode(pgdata, DATA_DIR_MODE).map_err(|error| InitdbError::io(pgdata, error))
}

/// Creates every directory in [`DATA_DIRECTORIES`] below `pgdata` with
/// [`DATA_DIR_MODE`] permissions.
pub fn create_subdirectories(pgdata: &Path) -> Result<(), InitdbError> {
    for name in DATA_DIRECTORIES {
        let path = pgdata.join(name);
        fs::create_dir_all(&path).map_err(|error| InitdbError::io(&path, error))?;
        set_mode(&path, DATA_DIR_MODE).map_err(|error| InitdbError::io(&path, error))?;
    }
    Ok(())
}

/// Writes a file below the data directory and gives it [`FILE_MODE`]
/// permissions, fsyncing it before returning.
pub fn write_file(path: &Path, contents: &[u8]) -> Result<(), InitdbError> {
    write_file_with_sync(path, contents, true)
}

/// Writes a file below the data directory, optionally fsyncing it.
pub fn write_file_with_sync(path: &Path, contents: &[u8], sync: bool) -> Result<(), InitdbError> {
    let mut file = fs::File::create(path).map_err(|error| InitdbError::io(path, error))?;
    file.write_all(contents)
        .map_err(|error| InitdbError::io(path, error))?;
    if sync {
        file.sync_all()
            .map_err(|error| InitdbError::io(path, error))?;
    }
    set_mode(path, FILE_MODE).map_err(|error| InitdbError::io(path, error))
}

/// Flushes every file and directory below `root` to disk.
///
/// This is the std-only equivalent of `syncfs`: the filesystem has no
/// standard-wide sync entry point, so each object is fsynced in turn.
pub fn sync_tree(root: &Path) -> Result<(), InitdbError> {
    let metadata = fs::symlink_metadata(root).map_err(|error| InitdbError::io(root, error))?;
    if metadata.is_dir() {
        for entry in fs::read_dir(root).map_err(|error| InitdbError::io(root, error))? {
            let entry = entry.map_err(|error| InitdbError::io(root, error))?;
            sync_tree(&entry.path())?;
        }
    }
    fs::File::open(root)
        .and_then(|file| file.sync_all())
        .map_err(|error| InitdbError::io(root, error))
}

/// Applies private permissions to everything below `root`.
///
/// Directories receive [`DATA_DIR_MODE`] and regular files [`FILE_MODE`].
/// Symbolic links and special files are left alone. This is used after the
/// catalog and WAL have created files of their own so the whole data
/// directory ends up with the same permissions.
pub fn secure_tree(root: &Path) -> Result<(), InitdbError> {
    let metadata = fs::symlink_metadata(root).map_err(|error| InitdbError::io(root, error))?;
    if metadata.is_dir() {
        set_mode(root, DATA_DIR_MODE).map_err(|error| InitdbError::io(root, error))?;
        let entries = fs::read_dir(root).map_err(|error| InitdbError::io(root, error))?;
        for entry in entries {
            let entry = entry.map_err(|error| InitdbError::io(root, error))?;
            secure_tree(&entry.path())?;
        }
    } else if metadata.is_file() {
        set_mode(root, FILE_MODE).map_err(|error| InitdbError::io(root, error))?;
    }
    Ok(())
}

/// Grants group read access to everything below `root`.
///
/// Directories receive [`GROUP_DIR_MODE`] (read and search) and regular files
/// [`GROUP_FILE_MODE`] (read only), matching PostgreSQL's
/// `--allow-group-access`. Symbolic links and special files are left alone.
pub fn grant_group_access(root: &Path) -> Result<(), InitdbError> {
    let metadata = fs::symlink_metadata(root).map_err(|error| InitdbError::io(root, error))?;
    if metadata.is_dir() {
        set_mode(root, GROUP_DIR_MODE).map_err(|error| InitdbError::io(root, error))?;
        let entries = fs::read_dir(root).map_err(|error| InitdbError::io(root, error))?;
        for entry in entries {
            let entry = entry.map_err(|error| InitdbError::io(root, error))?;
            grant_group_access(&entry.path())?;
        }
    } else if metadata.is_file() {
        set_mode(root, GROUP_FILE_MODE).map_err(|error| InitdbError::io(root, error))?;
    }
    Ok(())
}

/// Sets permission bits on a path.
///
/// On Unix the mode is applied exactly. On other platforms this is a no-op,
/// because their permission models do not map onto POSIX mode bits.
pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{contains_nul, make_absolute};
    use std::path::Path;

    #[test]
    fn absolute_paths_are_returned_unchanged() {
        assert_eq!(
            make_absolute(Path::new("/var/lib/pg"), Path::new("/tmp")),
            Path::new("/var/lib/pg")
        );
    }

    #[test]
    fn relative_paths_are_joined_onto_the_working_directory() {
        assert_eq!(
            make_absolute(Path::new("data/sub"), Path::new("/srv/app")),
            Path::new("/srv/app/data/sub")
        );
    }

    #[cfg(unix)]
    #[test]
    fn nul_bytes_are_detected() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        assert!(contains_nul(Path::new(OsStr::from_bytes(b"a\0b"))));
        assert!(!contains_nul(Path::new("a/b")));
    }
}
