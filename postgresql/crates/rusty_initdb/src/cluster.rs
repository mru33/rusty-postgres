//! Cluster validation and upgrade compatibility checks.
//!
//! [`check_cluster`] inspects a data directory the way `pg_controldata` and
//! `pg_upgrade` do: it reads `PG_VERSION`, the bootstrap metadata in
//! `global/cluster.meta`, the durable catalog header `catalog.meta` and the
//! WAL control file `global/pg_control`, and reports the first inconsistency
//! as a typed [`ClusterError`] rather than a bare string.
//!
//! [`check_upgrade`] compares the layout version recorded in a data directory
//! with the layout of the target binary. `pg_upgrade` is only allowed within a
//! major layout, so a directory from another major layout is refused.

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rusty_catalog::{CATALOG_META_FILE, CatalogMeta};
use rusty_wal::ControlFile;

use crate::init::CLUSTER_FORMAT_VERSION;
use crate::layout::VERSION_FILE;
use crate::metadata::{
    CLUSTER_LAYOUT_VERSION, ClusterMetadata, LayoutVersion, METADATA_FILE, path_in as metadata_path,
};

const CONTROL_FILE: &str = "pg_control";

/// Everything [`check_cluster`] and [`check_upgrade`] can report.
///
/// Each variant names one inconsistency, so callers can react to, for
/// example, a system identifier mismatch without parsing a message.
#[derive(Debug)]
pub enum ClusterError {
    /// An operating-system operation failed.
    Io {
        /// The path the operation was working on.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
    /// A file the cluster cannot work without is absent.
    MissingFile {
        /// The path that was expected.
        path: PathBuf,
        /// A human-readable name for the file.
        what: &'static str,
    },
    /// `PG_VERSION` does not match the version this build understands.
    UnsupportedVersion {
        /// The version found in `PG_VERSION`.
        found: String,
        /// The version this build supports.
        expected: String,
    },
    /// The layout recorded in `cluster.meta` belongs to another major layout.
    UnsupportedLayout {
        /// The layout found on disk.
        found: LayoutVersion,
        /// The layout this build supports.
        supported: LayoutVersion,
    },
    /// `cluster.meta` could not be decoded.
    InvalidMetadata(String),
    /// `catalog.meta` could not be decoded.
    InvalidCatalogMeta(String),
    /// `pg_control` could not be decoded.
    InvalidControlFile(String),
    /// `cluster.meta` and `pg_control` disagree about the cluster identifier.
    SystemIdentifierMismatch {
        /// The identifier recorded in `cluster.meta`.
        metadata: u64,
        /// The identifier recorded in `pg_control`.
        control: u64,
    },
    /// `cluster.meta` and `pg_control` disagree about the WAL segment size.
    SegmentSizeMismatch {
        /// The segment size recorded in `cluster.meta`.
        metadata: u64,
        /// The segment size recorded in `pg_control`.
        control: u64,
    },
    /// `pg_upgrade` cannot bridge the two layouts.
    IncompatibleUpgrade {
        /// The layout of the data directory.
        data: LayoutVersion,
        /// The layout of the target binary.
        target: LayoutVersion,
    },
    /// The data directory was written by a newer layout than the binary knows.
    DataDirectoryNewer {
        /// The layout of the data directory.
        data: LayoutVersion,
        /// The layout of the target binary.
        target: LayoutVersion,
    },
}

impl ClusterError {
    fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

impl fmt::Display for ClusterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::MissingFile { path, what } => {
                write!(f, "missing {what}: {}", path.display())
            }
            Self::UnsupportedVersion { found, expected } => write!(
                f,
                "data directory was initialized by an unsupported version: \
                 PG_VERSION is {found}, this build supports {expected}"
            ),
            Self::UnsupportedLayout { found, supported } => write!(
                f,
                "data directory was initialized by an unsupported version: \
                 layout {found}, this build supports {supported}"
            ),
            Self::InvalidMetadata(reason) => write!(f, "cluster.meta is invalid: {reason}"),
            Self::InvalidCatalogMeta(reason) => write!(f, "catalog.meta is invalid: {reason}"),
            Self::InvalidControlFile(reason) => write!(f, "pg_control is invalid: {reason}"),
            Self::SystemIdentifierMismatch { metadata, control } => write!(
                f,
                "system identifier mismatch: cluster.meta has {metadata}, pg_control has {control}"
            ),
            Self::SegmentSizeMismatch { metadata, control } => write!(
                f,
                "WAL segment size mismatch: cluster.meta has {metadata}, pg_control has {control}"
            ),
            Self::IncompatibleUpgrade { data, target } => write!(
                f,
                "cannot upgrade data directory layout {data} with target binary layout {target}: \
                 pg_upgrade requires the same major layout"
            ),
            Self::DataDirectoryNewer { data, target } => write!(
                f,
                "data directory layout {data} is newer than target binary layout {target}; \
                 the binary cannot read it"
            ),
        }
    }
}

impl Error for ClusterError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// The identity and settings read from a validated data directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClusterInfo {
    /// Contents of `PG_VERSION`, without the trailing newline.
    pub version: String,
    /// On-disk layout version from `cluster.meta`.
    pub layout: LayoutVersion,
    /// Server encoding code.
    pub encoding: u32,
    /// Locale recorded at bootstrap.
    pub locale: String,
    /// Cluster identifier shared by `cluster.meta` and `pg_control`.
    pub system_identifier: u64,
    /// Whether heap pages carry data checksums.
    pub data_checksums: bool,
}

/// Validates a data directory and returns its identity.
///
/// `PG_VERSION` must name this build's cluster format, `cluster.meta` must be
/// decodable with a supported layout, `catalog.meta` must be a valid catalog
/// header, and `pg_control` must decode and agree with `cluster.meta` on the
/// system identifier and WAL segment size.
///
/// # Errors
///
/// Returns one [`ClusterError`] variant per inconsistency; the first one
/// found is reported.
pub fn check_cluster(pgdata: &Path) -> Result<ClusterInfo, ClusterError> {
    let version = read_version(pgdata)?;
    let metadata = read_cluster_metadata(pgdata)?;
    if !metadata.layout.is_compatible_with(CLUSTER_LAYOUT_VERSION) {
        return Err(ClusterError::UnsupportedLayout {
            found: metadata.layout,
            supported: CLUSTER_LAYOUT_VERSION,
        });
    }
    read_catalog_meta(pgdata)?;
    let control = read_control(pgdata)?;
    if metadata.system_identifier != control.system_identifier {
        return Err(ClusterError::SystemIdentifierMismatch {
            metadata: metadata.system_identifier,
            control: control.system_identifier,
        });
    }
    if metadata.wal_segment_size != control.wal_segment_size {
        return Err(ClusterError::SegmentSizeMismatch {
            metadata: metadata.wal_segment_size,
            control: control.wal_segment_size,
        });
    }
    Ok(ClusterInfo {
        version,
        layout: metadata.layout,
        encoding: metadata.encoding,
        locale: metadata.locale,
        system_identifier: metadata.system_identifier,
        data_checksums: metadata.data_checksums,
    })
}

/// What an upgrade check concluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpgradeAction {
    /// The data directory already matches the target layout.
    None,
    /// Run `pg_upgrade` to move the directory to the target layout.
    RunPgUpgrade,
}

impl UpgradeAction {
    /// A short description for command-line output.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "no upgrade required",
            Self::RunPgUpgrade => "pg_upgrade required",
        }
    }
}

/// The result of a successful [`check_upgrade`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpgradeCheck {
    /// Layout recorded in the data directory.
    pub data_layout: LayoutVersion,
    /// Layout of the target binary.
    pub target_layout: LayoutVersion,
    /// What has to happen next.
    pub action: UpgradeAction,
}

/// Compares a data directory's layout with a target binary's layout.
///
/// The two layouts must share a major component. Within one major layout an
/// older directory is upgraded with `pg_upgrade`, an equal directory needs
/// nothing, and a newer directory is refused because the binary cannot read
/// it.
///
/// # Errors
///
/// Returns [`ClusterError::IncompatibleUpgrade`] when the major layouts
/// differ, [`ClusterError::DataDirectoryNewer`] when the directory is newer
/// than the binary, or a read error from `cluster.meta`.
pub fn check_upgrade(pgdata: &Path, target: LayoutVersion) -> Result<UpgradeCheck, ClusterError> {
    let metadata = read_cluster_metadata(pgdata)?;
    let data = metadata.layout;
    if data.major() != target.major() {
        return Err(ClusterError::IncompatibleUpgrade { data, target });
    }
    if data > target {
        return Err(ClusterError::DataDirectoryNewer { data, target });
    }
    let action = if data < target {
        UpgradeAction::RunPgUpgrade
    } else {
        UpgradeAction::None
    };
    Ok(UpgradeCheck {
        data_layout: data,
        target_layout: target,
        action,
    })
}

fn read_version(pgdata: &Path) -> Result<String, ClusterError> {
    let path = pgdata.join(VERSION_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(ClusterError::MissingFile {
                path,
                what: "PG_VERSION",
            });
        }
        Err(error) => return Err(ClusterError::io(path, error)),
    };
    let version = text.trim().to_owned();
    if version != CLUSTER_FORMAT_VERSION {
        return Err(ClusterError::UnsupportedVersion {
            found: version,
            expected: CLUSTER_FORMAT_VERSION.to_owned(),
        });
    }
    Ok(version)
}

fn read_cluster_metadata(pgdata: &Path) -> Result<ClusterMetadata, ClusterError> {
    let path = metadata_path(pgdata);
    let bytes = read_required(&path, METADATA_FILE)?;
    ClusterMetadata::decode(&bytes)
        .map_err(|error| ClusterError::InvalidMetadata(error.to_string()))
}

fn read_catalog_meta(pgdata: &Path) -> Result<CatalogMeta, ClusterError> {
    let path = pgdata.join(CATALOG_META_FILE);
    let bytes = read_required(&path, "catalog.meta")?;
    CatalogMeta::decode(&bytes).map_err(|error| ClusterError::InvalidCatalogMeta(error.to_string()))
}

fn read_control(pgdata: &Path) -> Result<ControlFile, ClusterError> {
    let path = pgdata.join("global").join(CONTROL_FILE);
    let bytes = read_required(&path, CONTROL_FILE)?;
    ControlFile::decode(&bytes).map_err(|error| ClusterError::InvalidControlFile(error.to_string()))
}

fn read_required(path: &Path, what: &'static str) -> Result<Vec<u8>, ClusterError> {
    match fs::read(path) {
        Ok(bytes) => Ok(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(ClusterError::MissingFile {
            path: path.to_path_buf(),
            what,
        }),
        Err(error) => Err(ClusterError::io(path, error)),
    }
}

#[cfg(test)]
mod tests {
    use super::{ClusterError, UpgradeAction, check_upgrade};
    use crate::metadata::{ClusterMetadata, LayoutVersion, write_metadata};
    use std::path::PathBuf;

    fn metadata(layout: LayoutVersion) -> ClusterMetadata {
        ClusterMetadata {
            layout,
            created_at: 0,
            catalog_generation: 0,
            system_identifier: 1,
            data_checksums: true,
            wal_segment_size: rusty_wal::DEFAULT_SEGMENT_SIZE,
            encoding: rusty_catalog::ENCODING_UTF8,
            locale: "C".to_owned(),
            catalog_format_version: 1,
            feature_flags: Vec::new(),
        }
    }

    fn write_cluster(layout: LayoutVersion) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "rusty_initdb_upgrade_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        write_metadata(&crate::metadata::path_in(&path), &metadata(layout)).unwrap();
        path
    }

    #[test]
    fn equal_layout_is_already_current() {
        let dir = write_cluster(LayoutVersion::new(2, 3));
        let check = check_upgrade(&dir, LayoutVersion::new(2, 3)).unwrap();
        assert_eq!(check.action, UpgradeAction::None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_older_directory_is_upgraded() {
        let dir = write_cluster(LayoutVersion::new(2, 1));
        let check = check_upgrade(&dir, LayoutVersion::new(2, 3)).unwrap();
        assert_eq!(check.action, UpgradeAction::RunPgUpgrade);
        assert_eq!(check.data_layout, LayoutVersion::new(2, 1));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_newer_directory_is_refused() {
        let dir = write_cluster(LayoutVersion::new(2, 4));
        let err = check_upgrade(&dir, LayoutVersion::new(2, 3)).unwrap_err();
        assert!(matches!(err, ClusterError::DataDirectoryNewer { .. }));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn another_major_layout_is_refused() {
        let dir = write_cluster(LayoutVersion::new(3, 0));
        let err = check_upgrade(&dir, LayoutVersion::new(2, 3)).unwrap_err();
        assert!(matches!(err, ClusterError::IncompatibleUpgrade { .. }));
        assert!(err.to_string().contains("same major layout"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
