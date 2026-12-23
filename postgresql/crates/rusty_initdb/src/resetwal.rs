//! `pg_resetwal`: repair and rewind a cluster's WAL control state.
//!
//! A cluster whose `pg_control` or WAL directory is unusable can be brought
//! back to a startable state by rewriting the control file, discarding the old
//! WAL segments and updating the catalog header's next transaction id and OID.
//! Because that discards recovery information, a damaged control file is only
//! accepted with `--force`.

use std::fs::{self, OpenOptions};
use std::path::Path;

use rusty_catalog::meta::{read_meta, write_meta};
use rusty_catalog::{CatalogMeta, FIRST_NORMAL_OBJECT_ID, Oid};
use rusty_wal::{ControlFile, ControlFileState, Lsn, SegmentNaming, TimelineId};

use crate::control::ClusterControl;
use crate::error::InitdbError;
use crate::layout::{FILE_MODE, set_mode};

/// Options for one `pg_resetwal` run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResetOptions {
    /// Proceed even when the control file cannot be validated.
    pub force: bool,
    /// New next transaction id.
    pub next_xid: Option<u32>,
    /// New next OID.
    pub next_oid: Option<u32>,
    /// New first WAL segment name, 24 hexadecimal digits.
    pub next_wal_file: Option<String>,
    /// Keep the existing WAL files instead of removing them.
    pub no_rename: bool,
    /// Set the checkpoint to the end of the last WAL segment.
    pub end_of_wal: bool,
    /// Reset the catalog generation and applied LSN to zero.
    pub minimal: bool,
}

/// The state written by a successful reset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResetOutcome {
    /// The rewritten control file.
    pub control: ControlFile,
    /// Next transaction id after the reset.
    pub next_xid: u32,
    /// Next OID after the reset.
    pub next_oid: u32,
    /// First WAL segment after the reset.
    pub wal_segment: String,
}

/// Rewrites the control file, WAL directory and catalog header of `pgdata`.
///
/// # Errors
///
/// Returns [`InitdbError`] when the control file is corrupt and `force` is not
/// set, when a requested id is invalid, or when a file cannot be written.
pub fn reset(pgdata: &Path, options: &ResetOptions) -> Result<ResetOutcome, InitdbError> {
    let mut control = read_control(pgdata, options.force)?;
    let segment_size = control.control().wal_segment_size;
    let mut timeline = control.control().timeline;
    if timeline == TimelineId::INVALID {
        timeline = TimelineId::FIRST;
    }
    let naming = SegmentNaming::new(timeline, segment_size)?;

    let (timeline, segment) = if let Some(name) = &options.next_wal_file {
        parse_wal_file(name, segment_size)?
    } else if options.end_of_wal {
        let next = last_segment(pgdata, &naming)?.map_or(0, |last| last + 1);
        (timeline, next)
    } else {
        (
            timeline,
            control.control().checkpoint_lsn.as_u64() / segment_size,
        )
    };
    let checkpoint = Lsn::new(segment * segment_size);
    {
        let rewritten = control.control_mut();
        rewritten.timeline = timeline;
        rewritten.wal_segment_size = segment_size;
        rewritten.checkpoint_lsn = checkpoint;
        rewritten.redo_lsn = checkpoint;
        rewritten.state = ControlFileState::ShutDown;
    }
    control.write(pgdata, true)?;

    reset_wal(pgdata, timeline, segment_size, segment, options.no_rename)?;

    let mut meta = match read_meta(pgdata) {
        Ok(meta) => meta,
        Err(_) if options.force => CatalogMeta::new(FIRST_NORMAL_OBJECT_ID, 1),
        Err(error) => return Err(InitdbError::Catalog(error)),
    };
    if let Some(xid) = options.next_xid {
        meta.next_xid = xid;
    }
    if let Some(oid) = options.next_oid {
        let oid = Oid::new(oid);
        if !oid.is_valid() {
            return Err(InitdbError::InvalidOption(format!(
                "next OID {oid} is not a valid object identifier"
            )));
        }
        meta.next_oid = oid;
    }
    if options.minimal {
        meta.generation = 0;
        meta.applied_lsn = 0;
    }
    write_meta(pgdata, &meta)?;

    let naming = SegmentNaming::new(timeline, segment_size)?;
    Ok(ResetOutcome {
        control: control.control().clone(),
        next_xid: meta.next_xid,
        next_oid: meta.next_oid.value(),
        wal_segment: naming.file_name(segment),
    })
}

fn read_control(pgdata: &Path, force: bool) -> Result<ClusterControl, InitdbError> {
    match ClusterControl::read(pgdata) {
        Ok(control) => Ok(control),
        Err(_) if force => {
            let metadata = crate::metadata::read_metadata(&crate::metadata::path_in(pgdata)).ok();
            let system_identifier = metadata
                .as_ref()
                .map_or(1, |metadata| metadata.system_identifier);
            let segment_size = metadata
                .as_ref()
                .map_or(rusty_wal::DEFAULT_SEGMENT_SIZE, |metadata| {
                    metadata.wal_segment_size
                });
            let checksums = metadata
                .as_ref()
                .is_some_and(|metadata| metadata.data_checksums);
            let control = ControlFile::new(system_identifier, segment_size, TimelineId::FIRST)
                .with_state(ControlFileState::ShutDown);
            Ok(ClusterControl::new(control, checksums))
        }
        Err(error) => Err(error),
    }
}

/// Parses a 24-hex-digit WAL file name into its timeline and segment number.
pub fn parse_wal_file(name: &str, segment_size: u64) -> Result<(TimelineId, u64), InitdbError> {
    if name.len() != 24 || !name.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(InitdbError::InvalidOption(format!(
            "WAL file name \"{name}\" must be 24 hexadecimal digits"
        )));
    }
    let timeline = TimelineId::new(
        u32::from_str_radix(&name[0..8], 16)
            .map_err(|_| InitdbError::InvalidOption("invalid timeline".to_owned()))?,
    );
    let log = u64::from_str_radix(&name[8..16], 16)
        .map_err(|_| InitdbError::InvalidOption("invalid WAL log number".to_owned()))?;
    let segment = u64::from_str_radix(&name[16..24], 16)
        .map_err(|_| InitdbError::InvalidOption("invalid WAL segment number".to_owned()))?;
    let naming = SegmentNaming::new(timeline, segment_size)?;
    if segment >= naming.segments_per_log() {
        return Err(InitdbError::InvalidOption(format!(
            "WAL segment number {segment} is out of range for a {segment_size}-byte segment"
        )));
    }
    Ok((timeline, log * naming.segments_per_log() + segment))
}

fn last_segment(pgdata: &Path, naming: &SegmentNaming) -> Result<Option<u64>, InitdbError> {
    let directory = pgdata.join("pg_wal");
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(InitdbError::io(&directory, error)),
    };
    let mut last = None;
    for entry in entries {
        let entry = entry.map_err(|error| InitdbError::io(&directory, error))?;
        if let Some(name) = entry.file_name().to_str()
            && let Some(segment) = naming.segment_from_file_name(base_name(name))
        {
            last = Some(last.map_or(segment, |current: u64| current.max(segment)));
        }
    }
    Ok(last)
}

fn reset_wal(
    pgdata: &Path,
    timeline: TimelineId,
    segment_size: u64,
    segment: u64,
    no_rename: bool,
) -> Result<(), InitdbError> {
    let directory = pgdata.join("pg_wal");
    fs::create_dir_all(&directory).map_err(|error| InitdbError::io(&directory, error))?;
    let naming = SegmentNaming::new(timeline, segment_size)?;
    if !no_rename {
        for entry in fs::read_dir(&directory).map_err(|error| InitdbError::io(&directory, error))? {
            let entry = entry.map_err(|error| InitdbError::io(&directory, error))?;
            let path = entry.path();
            if path.is_file()
                && let Some(name) = path.file_name().and_then(|name| name.to_str())
                && naming.segment_from_file_name(base_name(name)).is_some()
            {
                fs::remove_file(&path).map_err(|error| InitdbError::io(&path, error))?;
            }
        }
    }
    let path = naming.path(&directory, segment);
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|error| InitdbError::io(&path, error))?;
    let len = file
        .metadata()
        .map_err(|error| InitdbError::io(&path, error))?
        .len();
    if len != segment_size {
        file.set_len(segment_size)
            .map_err(|error| InitdbError::io(&path, error))?;
    }
    file.sync_all()
        .map_err(|error| InitdbError::io(&path, error))?;
    set_mode(&path, FILE_MODE).map_err(|error| InitdbError::io(&path, error))
}

fn base_name(name: &str) -> &str {
    &name[..name.len().min(24)]
}

#[cfg(test)]
mod tests {
    use super::parse_wal_file;
    use rusty_wal::SegmentNaming;
    use rusty_wal::TimelineId;

    #[test]
    fn wal_file_names_are_parsed() {
        let size = rusty_wal::DEFAULT_SEGMENT_SIZE;
        assert_eq!(
            parse_wal_file("000000010000000000000000", size).unwrap(),
            (TimelineId::FIRST, 0)
        );
        let naming = SegmentNaming::new(TimelineId::new(2), size).unwrap();
        let name = naming.file_name(naming.segments_per_log() + 3);
        assert_eq!(
            parse_wal_file(&name, size).unwrap(),
            (TimelineId::new(2), naming.segments_per_log() + 3)
        );
        assert!(parse_wal_file("not-a-wal-file", size).is_err());
        // Segment 256 does not exist when there are 256 segments per log.
        assert!(parse_wal_file("000000010000000000000100", size).is_err());
        // 1000 does not evenly divide the 4 GiB log space.
        assert!(parse_wal_file("000000010000000000000000", 1000).is_err());
    }
}
