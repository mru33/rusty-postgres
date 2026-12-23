//! `pg_controldata`-style rendering of the WAL control file.
//!
//! [`ControlData::read`] gathers the fields of `global/pg_control` together
//! with the catalog version and the data-checksum flag from `cluster.meta`.
//! [`ControlData::format`] prints them with PostgreSQL's label layout so that
//! operators and scripts recognise the output.

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::Path;

use rusty_wal::{ControlFile, ControlFileState, Lsn, TimelineId};

use crate::cluster::ClusterError;
use crate::metadata::{path_in as metadata_path, read_metadata};

/// File name of the control file inside `global/`.
pub const CONTROL_FILE_NAME: &str = "pg_control";

/// Width of the label column in the text output.
pub const LABEL_WIDTH: usize = 38;

/// The control file fields shown by `pg_controldata`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlData {
    /// Version of the control file's binary layout.
    pub pg_control_version: u32,
    /// Catalog definitions version from `cluster.meta`.
    pub catalog_version: u32,
    /// State of the cluster when the control file was written.
    pub cluster_state: ControlFileState,
    /// Last completed checkpoint.
    pub checkpoint_lsn: Lsn,
    /// Start of redo after a crash.
    pub redo_lsn: Lsn,
    /// Current timeline.
    pub timeline: TimelineId,
    /// Cluster identifier.
    pub system_identifier: u64,
    /// Data page checksum version: 1 when enabled, 0 when disabled.
    pub checksum_version: u32,
    /// WAL segment size in bytes.
    pub wal_segment_size: u64,
}

impl ControlData {
    /// Reads the control file and metadata of a data directory.
    ///
    /// # Errors
    ///
    /// Returns [`ClusterError::MissingFile`] when a file is absent,
    /// [`ClusterError::InvalidControlFile`] when `pg_control` is damaged, and
    /// [`ClusterError::InvalidMetadata`] when `cluster.meta` is damaged or
    /// belongs to an unsupported layout.
    pub fn read(pgdata: &Path) -> Result<Self, ClusterError> {
        let path = pgdata.join("global").join(CONTROL_FILE_NAME);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(ClusterError::MissingFile {
                    path,
                    what: CONTROL_FILE_NAME,
                });
            }
            Err(error) => {
                return Err(ClusterError::Io {
                    path,
                    source: error,
                });
            }
        };
        let control = ControlFile::decode(&bytes)
            .map_err(|error| ClusterError::InvalidControlFile(error.to_string()))?;
        let pg_control_version = if bytes.len() >= 8 {
            u32::from_le_bytes(bytes[4..8].try_into().expect("four-byte slice"))
        } else {
            0
        };
        let metadata = read_metadata(&metadata_path(pgdata))
            .map_err(|error| ClusterError::InvalidMetadata(error.to_string()))?;
        Ok(Self {
            pg_control_version,
            catalog_version: metadata.catalog_format_version,
            cluster_state: control.state,
            checkpoint_lsn: control.checkpoint_lsn,
            redo_lsn: control.redo_lsn,
            timeline: control.timeline,
            system_identifier: control.system_identifier,
            checksum_version: if metadata.data_checksums { 1 } else { 0 },
            wal_segment_size: control.wal_segment_size,
        })
    }

    /// Renders the fields in PostgreSQL's `pg_controldata` text layout.
    pub fn format(&self) -> String {
        let mut out = String::new();
        push_line(
            &mut out,
            "pg_control version number:",
            &self.pg_control_version.to_string(),
        );
        push_line(
            &mut out,
            "Catalog version number:",
            &self.catalog_version.to_string(),
        );
        push_line(
            &mut out,
            "Database cluster state:",
            state_name(self.cluster_state),
        );
        push_line(
            &mut out,
            "Latest checkpoint location:",
            &self.checkpoint_lsn.to_string(),
        );
        push_line(
            &mut out,
            "Latest checkpoint's REDO location:",
            &self.redo_lsn.to_string(),
        );
        push_line(
            &mut out,
            "Latest checkpoint's TimeLineID:",
            &self.timeline.as_u32().to_string(),
        );
        push_line(
            &mut out,
            "Database system identifier:",
            &self.system_identifier.to_string(),
        );
        push_line(
            &mut out,
            "Data page checksum version:",
            &self.checksum_version.to_string(),
        );
        push_line(
            &mut out,
            "Bytes per WAL segment:",
            &self.wal_segment_size.to_string(),
        );
        out
    }
}

fn push_line(out: &mut String, label: &str, value: &str) {
    let _ = writeln!(out, "{label:<width$}{value}", width = LABEL_WIDTH);
}

/// PostgreSQL's name for a control file state.
pub const fn state_name(state: ControlFileState) -> &'static str {
    match state {
        ControlFileState::Starting => "starting up",
        ControlFileState::Running => "in production",
        ControlFileState::ShutDown => "shut down",
        ControlFileState::CrashRecovery => "in crash recovery",
        ControlFileState::InArchiveRecovery => "in archive recovery",
    }
}

#[cfg(test)]
mod tests {
    use super::ControlData;
    use rusty_wal::{ControlFileState, Lsn, TimelineId};

    fn sample() -> ControlData {
        ControlData {
            pg_control_version: 1,
            catalog_version: 1,
            cluster_state: ControlFileState::ShutDown,
            checkpoint_lsn: Lsn::ZERO,
            redo_lsn: Lsn::ZERO,
            timeline: TimelineId::FIRST,
            system_identifier: 42,
            checksum_version: 1,
            wal_segment_size: 16 * 1024 * 1024,
        }
    }

    #[test]
    fn output_matches_the_postgresql_layout() {
        let expected = "\
pg_control version number:            1
Catalog version number:               1
Database cluster state:               shut down
Latest checkpoint location:           0/0
Latest checkpoint's REDO location:    0/0
Latest checkpoint's TimeLineID:       1
Database system identifier:           42
Data page checksum version:           1
Bytes per WAL segment:                16777216
";
        assert_eq!(sample().format(), expected);
    }
}
