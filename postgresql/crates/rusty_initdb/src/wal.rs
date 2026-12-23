//! WAL bootstrap: the control file, its first checkpoint and the first segment.
//!
//! A fresh cluster starts on the first timeline at the first LSN. The control
//! file records that checkpoint so recovery has a defined starting point, and
//! the segment containing the checkpoint is created so the WAL writer has a
//! file to append to.

use std::fs;
use std::path::{Path, PathBuf};

use rusty_wal::{
    ControlFile, ControlFileState, DEFAULT_SEGMENT_SIZE, Lsn, SegmentNaming, TimelineId,
};

use crate::control::ClusterControl;
use crate::error::InitdbError;
use crate::layout::{FILE_MODE, set_mode};

/// Name of the control file inside `global/`.
pub const CONTROL_FILE_NAME: &str = "pg_control";

/// The WAL state created by `initdb`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalBootstrap {
    /// The control file that was written.
    pub control: ControlFile,
    /// The checkpoint LSN, the first LSN of the first segment.
    pub checkpoint_lsn: Lsn,
    /// Path of the first WAL segment.
    pub first_segment: PathBuf,
}

/// Writes `pg_control`, creates the first WAL segment and records the
/// data-checksum flag in the control file.
///
/// `wal_segment_size` must be a power of two that evenly divides the 4 GiB WAL
/// log space; [`rusty_wal::SegmentNaming`] enforces that.
pub fn initialize(
    pgdata: &Path,
    system_identifier: u64,
    data_checksums: bool,
    wal_segment_size: u64,
    sync: bool,
) -> Result<WalBootstrap, InitdbError> {
    let naming = SegmentNaming::new(TimelineId::FIRST, wal_segment_size)?;
    let checkpoint_lsn = naming.segment_start(0);
    let control = ControlFile::new(system_identifier, wal_segment_size, TimelineId::FIRST)
        .with_lsns(checkpoint_lsn, checkpoint_lsn)
        .with_state(ControlFileState::ShutDown);
    ClusterControl::new(control.clone(), data_checksums).write(pgdata, sync)?;
    let first_segment = naming.path(pgdata.join("pg_wal"), 0);
    create_segment(&first_segment, wal_segment_size, sync)?;
    Ok(WalBootstrap {
        control,
        checkpoint_lsn,
        first_segment,
    })
}

/// Creates an empty WAL segment, preserving the contents of one that exists.
///
/// The file is extended to the segment size rather than written, so a fresh
/// segment is cheap to create and its tail reads as zeroes.
fn create_segment(path: &Path, segment_size: u64, sync: bool) -> Result<(), InitdbError> {
    let file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|error| InitdbError::io(path, error))?;
    let len = file
        .metadata()
        .map_err(|error| InitdbError::io(path, error))?
        .len();
    if len < segment_size {
        file.set_len(segment_size)
            .map_err(|error| InitdbError::io(path, error))?;
    }
    if sync {
        file.sync_all()
            .map_err(|error| InitdbError::io(path, error))?;
    }
    set_mode(path, FILE_MODE).map_err(|error| InitdbError::io(path, error))
}

/// Returns the first segment's file name for the default segment size.
pub fn first_segment_name() -> Result<String, InitdbError> {
    first_segment_name_for(DEFAULT_SEGMENT_SIZE)
}

/// Returns the first segment's file name for `wal_segment_size`.
pub fn first_segment_name_for(wal_segment_size: u64) -> Result<String, InitdbError> {
    let naming = SegmentNaming::new(TimelineId::FIRST, wal_segment_size)?;
    Ok(naming.file_name(0))
}
