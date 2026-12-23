//! The error type shared by every `initdb` operation.

use std::error::Error;
use std::fmt;
use std::io;
use std::path::PathBuf;

use rusty_catalog::CatalogError;
use rusty_wal::WalError;

/// Everything that can make `initdb` fail.
#[derive(Debug)]
pub enum InitdbError {
    /// An operating-system operation failed.
    Io {
        /// The path the operation was working on.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
    /// A command-line option is unknown or has an invalid value.
    InvalidOption(String),
    /// `-D`/`--pgdata` was not supplied.
    MissingDataDirectory,
    /// The data directory exists, is not empty, and `--force` was not given.
    DirectoryNotEmpty(PathBuf),
    /// The data directory path is empty, contains a NUL byte, or is not a
    /// directory.
    InvalidPath(PathBuf),
    /// The catalog rejected a bootstrap operation.
    Catalog(CatalogError),
    /// The WAL control file could not be written or read.
    Wal(WalError),
    /// A catalog snapshot is malformed, truncated, or fails its checksum.
    Snapshot(String),
    /// The bootstrap metadata record is malformed or fails its checksum.
    Metadata(String),
    /// The tool was started as `root`.
    RunningAsRoot,
}

impl InitdbError {
    /// Builds an [`InitdbError::Io`] that remembers which path failed.
    pub fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

impl fmt::Display for InitdbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::InvalidOption(reason) => write!(f, "invalid option: {reason}"),
            Self::MissingDataDirectory => {
                f.write_str("no data directory specified; use -D or --pgdata")
            }
            Self::DirectoryNotEmpty(path) => write!(
                f,
                "directory \"{}\" exists but is not empty; remove its contents or use --force",
                path.display()
            ),
            Self::InvalidPath(path) => {
                write!(f, "invalid data directory path: {}", path.display())
            }
            Self::Catalog(err) => write!(f, "catalog bootstrap failed: {err}"),
            Self::Wal(err) => write!(f, "control file failed: {err}"),
            Self::Snapshot(reason) => write!(f, "catalog snapshot is invalid: {reason}"),
            Self::Metadata(reason) => write!(f, "bootstrap metadata is invalid: {reason}"),
            Self::RunningAsRoot => f.write_str(
                "cannot be run as root; the data directory must be owned by the user that runs the server",
            ),
        }
    }
}

impl Error for InitdbError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Catalog(err) => Some(err),
            Self::Wal(err) => Some(err),
            _ => None,
        }
    }
}

impl From<CatalogError> for InitdbError {
    fn from(err: CatalogError) -> Self {
        Self::Catalog(err)
    }
}

impl From<WalError> for InitdbError {
    fn from(err: WalError) -> Self {
        Self::Wal(err)
    }
}

#[cfg(test)]
mod tests {
    use super::InitdbError;
    use std::error::Error;
    use std::io;

    #[test]
    fn io_error_reports_the_path_and_has_a_source() {
        let err = InitdbError::io("/tmp/pgdata", io::Error::from(io::ErrorKind::NotFound));
        assert!(err.to_string().contains("/tmp/pgdata"));
        assert!(err.source().is_some());
    }

    #[test]
    fn simple_errors_have_no_source() {
        assert!(InitdbError::MissingDataDirectory.source().is_none());
        assert!(InitdbError::RunningAsRoot.to_string().contains("root"));
    }
}
