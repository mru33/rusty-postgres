//! Base backups for physical standbys.
//!
//! A base backup copies a data directory while pinning the WAL range needed to
//! make the copy consistent.  The result contains the copied relation files,
//! the WAL segments covering `[checkpoint_lsn, end_lsn)`, a `backup_label`
//! naming the starting point, and a `tablespace_map`.
//!
//! This is the local half of the `BASE_BACKUP` command subset: labels, a target
//! directory and optional WAL streaming.  Network transfer and tar output are
//! left to callers.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_wal::{Lsn, SegmentNaming, TimelineId};

use crate::error::ReplicationError;
use crate::protocol::BaseBackupRequest;

/// Name of the backup label file written into the target directory.
pub const BACKUP_LABEL_FILE: &str = "backup_label";

/// Name of the tablespace map file written into the target directory.
pub const TABLESPACE_MAP_FILE: &str = "tablespace_map";

/// Directory name for WAL inside a data directory.
pub const WAL_DIR_NAME: &str = "pg_wal";

const SKIPPED_TOP_LEVEL: &[&str] = &[
    WAL_DIR_NAME,
    "pg_replslot",
    "pg_stat_tmp",
    "pg_dynshmem",
    "postmaster.pid",
    "postmaster.opts",
    BACKUP_LABEL_FILE,
    TABLESPACE_MAP_FILE,
];

/// Where a base backup reads from and writes to.
#[derive(Clone, Debug)]
pub struct BaseBackupConfig {
    /// Cluster data directory to copy.
    pub data_dir: PathBuf,
    /// WAL directory holding the segments for the consistent range.
    pub wal_dir: PathBuf,
    /// Directory that receives the copy.
    pub target_dir: PathBuf,
    /// WAL segment size in bytes.
    pub segment_size: u64,
    /// Timeline of the WAL being copied.
    pub timeline: TimelineId,
    /// LSN of the checkpoint that starts the backup.
    pub checkpoint_lsn: Lsn,
    /// LSN at which the backup stopped, exclusive.
    pub end_lsn: Lsn,
}

impl BaseBackupConfig {
    /// Creates a configuration for copying `data_dir` into `target_dir`.
    ///
    /// The LSN range defaults to `0/0..0/0`; set it with
    /// [`BaseBackupConfig::with_lsn_range`].
    pub fn new(
        data_dir: impl Into<PathBuf>,
        wal_dir: impl Into<PathBuf>,
        target_dir: impl Into<PathBuf>,
        segment_size: u64,
    ) -> Self {
        Self {
            data_dir: data_dir.into(),
            wal_dir: wal_dir.into(),
            target_dir: target_dir.into(),
            segment_size,
            timeline: TimelineId::FIRST,
            checkpoint_lsn: Lsn::ZERO,
            end_lsn: Lsn::ZERO,
        }
    }

    /// Sets the timeline.
    pub fn with_timeline(mut self, timeline: TimelineId) -> Self {
        self.timeline = timeline;
        self
    }

    /// Sets the checkpoint and end LSNs.
    pub fn with_lsn_range(mut self, checkpoint_lsn: Lsn, end_lsn: Lsn) -> Self {
        self.checkpoint_lsn = checkpoint_lsn;
        self.end_lsn = end_lsn;
        self
    }
}

/// Options controlling what the backup includes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BaseBackupOptions {
    /// Label recorded in `backup_label`.
    pub label: String,
    /// Whether to assemble the WAL range into a stream.
    pub wal: bool,
    /// Whether throttling and checkpoint waits are skipped.
    pub fast: bool,
    /// Optional throttling limit in bytes per second.
    pub max_rate: Option<u64>,
}

impl Default for BaseBackupOptions {
    fn default() -> Self {
        Self {
            label: "base backup".to_owned(),
            wal: false,
            fast: false,
            max_rate: None,
        }
    }
}

impl BaseBackupOptions {
    /// Converts a protocol request into local options.
    pub fn from_request(request: &BaseBackupRequest) -> Self {
        Self {
            label: request.label.clone(),
            wal: request.wal,
            fast: request.fast,
            max_rate: request.max_rate,
        }
    }

    /// Sets the label.
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    /// Enables WAL streaming.
    pub fn with_wal(mut self, wal: bool) -> Self {
        self.wal = wal;
        self
    }
}

/// Summary of a completed base backup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BaseBackupResult {
    /// Checkpoint LSN the backup started from.
    pub start_lsn: Lsn,
    /// LSN at which the backup stopped.
    pub end_lsn: Lsn,
    /// Timeline of the copied WAL.
    pub timeline: TimelineId,
    /// Number of data files copied.
    pub files_copied: usize,
    /// Number of data bytes copied.
    pub bytes_copied: u64,
    /// WAL segment numbers copied into the target.
    pub wal_segments: Vec<u64>,
    /// WAL bytes in `[start_lsn, end_lsn)` when streaming was requested.
    pub wal_stream: Vec<u8>,
}

/// Performs a base backup according to `config` and `options`.
///
/// # Errors
///
/// Returns [`ReplicationError::InvalidLsn`] when `end_lsn` precedes
/// `checkpoint_lsn`, [`ReplicationError::Config`] when the target is inside the
/// data directory or already holds a backup, [`ReplicationError::Corrupt`]
/// when a WAL segment needed for consistency is missing, and I/O errors when
/// copying fails.
pub fn perform_base_backup(
    config: &BaseBackupConfig,
    options: &BaseBackupOptions,
) -> Result<BaseBackupResult, ReplicationError> {
    if config.end_lsn < config.checkpoint_lsn {
        return Err(ReplicationError::InvalidLsn(config.end_lsn));
    }
    fs::create_dir_all(&config.target_dir)?;
    if config.target_dir.join(BACKUP_LABEL_FILE).exists() {
        return Err(ReplicationError::Config(format!(
            "target directory {:?} already contains a backup",
            config.target_dir
        )));
    }
    let data_root = fs::canonicalize(&config.data_dir)?;
    let target_root = fs::canonicalize(&config.target_dir)?;
    if target_root.starts_with(&data_root) {
        return Err(ReplicationError::Config(
            "target directory must not be inside the data directory".to_owned(),
        ));
    }

    let tablespaces = collect_tablespaces(&config.data_dir)?;
    let (files_copied, bytes_copied) = copy_tree(&config.data_dir, &config.target_dir, true)?;

    let naming = SegmentNaming::new(config.timeline, config.segment_size)?;
    let wal_target = config.target_dir.join(WAL_DIR_NAME);
    fs::create_dir_all(&wal_target)?;
    let first_segment = naming.segment_number(config.checkpoint_lsn);
    let last_probe = if config.end_lsn > config.checkpoint_lsn {
        config.end_lsn - 1
    } else {
        config.end_lsn
    };
    let last_segment = naming.segment_number(last_probe);
    let mut wal_segments = Vec::new();
    let mut wal_stream = Vec::new();
    for segment in first_segment..=last_segment {
        let source = naming.path(&config.wal_dir, segment);
        let bytes = match fs::read(&source) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(ReplicationError::corrupt(format!(
                    "WAL segment {} is missing from {:?}",
                    naming.file_name(segment),
                    config.wal_dir
                )));
            }
            Err(err) => return Err(ReplicationError::Io(err)),
        };
        fs::copy(&source, naming.path(&wal_target, segment))?;
        wal_segments.push(segment);
        if options.wal {
            let start = if segment == first_segment {
                config.checkpoint_lsn.offset_in_segment(config.segment_size) as usize
            } else {
                0
            };
            let end = if segment == last_segment {
                config.end_lsn.offset_in_segment(config.segment_size) as usize
            } else {
                bytes.len()
            };
            let end = if end == 0 { bytes.len() } else { end };
            let start = start.min(bytes.len());
            let end = end.min(bytes.len());
            if start <= end {
                wal_stream.extend_from_slice(&bytes[start..end]);
            }
        }
    }

    write_backup_label(config, options)?;
    write_tablespace_map(&config.target_dir, &tablespaces)?;

    Ok(BaseBackupResult {
        start_lsn: config.checkpoint_lsn,
        end_lsn: config.end_lsn,
        timeline: config.timeline,
        files_copied,
        bytes_copied,
        wal_segments,
        wal_stream,
    })
}

fn copy_tree(
    source: &Path,
    target: &Path,
    top_level: bool,
) -> Result<(usize, u64), ReplicationError> {
    fs::create_dir_all(target)?;
    let mut files = 0usize;
    let mut bytes = 0u64;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        if top_level && SKIPPED_TOP_LEVEL.contains(&name.as_ref()) {
            continue;
        }
        if name.ends_with(".tmp") || name == ".DS_Store" {
            continue;
        }
        let file_type = entry.file_type()?;
        let destination = target.join(&file_name);
        if file_type.is_dir() {
            let (child_files, child_bytes) = copy_tree(&entry.path(), &destination, false)?;
            files += child_files;
            bytes += child_bytes;
        } else if file_type.is_file() {
            bytes += fs::copy(entry.path(), &destination)?;
            files += 1;
        }
    }
    Ok((files, bytes))
}

fn collect_tablespaces(data_dir: &Path) -> Result<Vec<(String, String)>, ReplicationError> {
    let tblspc = data_dir.join("pg_tblspc");
    let entries = match fs::read_dir(&tblspc) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(ReplicationError::Io(err)),
    };
    let mut tablespaces = Vec::new();
    for entry in entries {
        let entry = entry?;
        let oid = entry.file_name().to_string_lossy().into_owned();
        let path = match fs::read_link(entry.path()) {
            Ok(path) => path,
            Err(_) => entry.path(),
        };
        tablespaces.push((oid, path.to_string_lossy().into_owned()));
    }
    tablespaces.sort();
    Ok(tablespaces)
}

fn write_backup_label(
    config: &BaseBackupConfig,
    options: &BaseBackupOptions,
) -> Result<(), ReplicationError> {
    let label = build_backup_label(
        &options.label,
        config.checkpoint_lsn,
        config.timeline,
        config.segment_size,
        SystemTime::now(),
    )?;
    let path = config.target_dir.join(BACKUP_LABEL_FILE);
    let mut file = fs::File::create(path)?;
    file.write_all(label.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

/// Builds the contents of a `backup_label` file.
///
/// # Errors
///
/// Returns [`ReplicationError::Config`] when the segment naming for the
/// timeline and segment size cannot be constructed.
pub fn build_backup_label(
    label: &str,
    start_lsn: Lsn,
    timeline: TimelineId,
    segment_size: u64,
    time: SystemTime,
) -> Result<String, ReplicationError> {
    let naming = SegmentNaming::new(timeline, segment_size)?;
    let start_file = naming.file_name(naming.segment_number(start_lsn));
    Ok(format!(
        "START WAL LOCATION: {start} (file {start_file})\n\
         CHECKPOINT LOCATION: {start}\n\
         BACKUP METHOD: streamed\n\
         BACKUP FROM: primary\n\
         START TIME: {time}\n\
         LABEL: {label}\n\
         START TIMELINE: {timeline}\n",
        start = start_lsn,
        time = format_utc(time),
        label = label,
        timeline = timeline.as_u32(),
    ))
}

/// Builds the contents of a `tablespace_map` file from `data_dir/pg_tblspc`.
///
/// # Errors
///
/// Returns an I/O error when the tablespace directory cannot be read.
pub fn build_tablespace_map(data_dir: &Path) -> Result<String, ReplicationError> {
    let tablespaces = collect_tablespaces(data_dir)?;
    Ok(format_tablespace_map(&tablespaces))
}

fn format_tablespace_map(tablespaces: &[(String, String)]) -> String {
    let mut contents = String::new();
    for (oid, path) in tablespaces {
        contents.push_str(oid);
        contents.push(' ');
        contents.push_str(path);
        contents.push('\n');
    }
    contents
}

fn write_tablespace_map(
    target_dir: &Path,
    tablespaces: &[(String, String)],
) -> Result<(), ReplicationError> {
    let contents = format_tablespace_map(tablespaces);
    let mut file = fs::File::create(target_dir.join(TABLESPACE_MAP_FILE))?;
    file.write_all(contents.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

/// Formats a timestamp as PostgreSQL's `YYYY-MM-DD HH:MM:SS UTC`.
///
/// Times before the Unix epoch are clamped to the epoch.
pub fn format_utc(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let days = (seconds / 86_400) as i64;
    let remainder = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = remainder / 3_600;
    let minute = (remainder % 3_600) / 60;
    let second = remainder % 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC")
}

/// Converts days since 1970-01-01 into a proleptic Gregorian date.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use rusty_wal::{Lsn, SegmentNaming, TimelineId};

    use super::{
        BACKUP_LABEL_FILE, BaseBackupConfig, BaseBackupOptions, TABLESPACE_MAP_FILE, format_utc,
        perform_base_backup,
    };
    use crate::error::ReplicationError;
    use crate::protocol::BaseBackupRequest;
    use crate::test_support::TempDir;

    const SEGMENT_SIZE: u64 = 64;

    fn write(path: &std::path::Path, contents: &[u8]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, contents).unwrap();
    }

    fn data_dir(tag: &str) -> (TempDir, TempDir, TempDir) {
        let data = TempDir::new(&format!("{tag}_data"));
        let wal = TempDir::new(&format!("{tag}_wal"));
        let target = TempDir::new(&format!("{tag}_target"));
        write(&data.path().join("base/1/1234"), b"relation bytes");
        write(&data.path().join("global/pg_control"), b"control");
        write(&data.path().join("postmaster.pid"), b"1234");
        write(&data.path().join("base/1/1234.tmp"), b"temporary");
        (data, wal, target)
    }

    fn write_wal(wal: &TempDir, segment: u64, fill: u8) {
        let naming = SegmentNaming::new(TimelineId::FIRST, SEGMENT_SIZE).unwrap();
        write(
            &naming.path(wal.path(), segment),
            &[fill; SEGMENT_SIZE as usize],
        );
    }

    #[test]
    fn copies_the_data_directory() {
        let (data, wal, target) = data_dir("backup_copy");
        write_wal(&wal, 0, 0xAA);
        let config = BaseBackupConfig::new(data.path(), wal.path(), target.path(), SEGMENT_SIZE)
            .with_lsn_range(Lsn::new(10), Lsn::new(20));
        let result =
            perform_base_backup(&config, &BaseBackupOptions::default().with_label("nightly"))
                .unwrap();
        assert_eq!(result.start_lsn, Lsn::new(10));
        assert_eq!(result.end_lsn, Lsn::new(20));
        assert_eq!(result.files_copied, 2);
        assert_eq!(result.bytes_copied, 14 + 7);
        assert!(target.path().join("base/1/1234").exists());
        assert!(target.path().join("global/pg_control").exists());
        assert!(!target.path().join("postmaster.pid").exists());
        assert!(!target.path().join("base/1/1234.tmp").exists());
        let label = std::fs::read_to_string(target.path().join(BACKUP_LABEL_FILE)).unwrap();
        assert!(label.contains("LABEL: nightly"), "{label}");
        assert!(label.contains("START WAL LOCATION: 0/A"), "{label}");
        assert!(label.contains("START TIMELINE: 1"), "{label}");
        assert_eq!(
            std::fs::read_to_string(target.path().join(TABLESPACE_MAP_FILE)).unwrap(),
            ""
        );
    }

    #[test]
    fn wal_range_is_copied_and_streamed() {
        let (data, wal, target) = data_dir("backup_wal");
        write_wal(&wal, 0, 0xA0);
        write_wal(&wal, 1, 0xB0);
        let config = BaseBackupConfig::new(data.path(), wal.path(), target.path(), SEGMENT_SIZE)
            .with_lsn_range(Lsn::new(10), Lsn::new(SEGMENT_SIZE + 20));
        let result = perform_base_backup(
            &config,
            &BaseBackupOptions::default()
                .with_label("stream")
                .with_wal(true),
        )
        .unwrap();
        assert_eq!(result.wal_segments, [0, 1]);
        let mut expected = vec![0xA0; SEGMENT_SIZE as usize - 10];
        expected.extend(std::iter::repeat_n(0xB0, 20));
        assert_eq!(result.wal_stream, expected);
        let naming = SegmentNaming::new(TimelineId::FIRST, SEGMENT_SIZE).unwrap();
        assert!(
            target
                .path()
                .join("pg_wal")
                .join(naming.file_name(0))
                .exists()
        );
        assert!(
            target
                .path()
                .join("pg_wal")
                .join(naming.file_name(1))
                .exists()
        );
    }

    #[test]
    fn wal_stream_is_empty_without_the_wal_option() {
        let (data, wal, target) = data_dir("backup_no_wal");
        write_wal(&wal, 0, 0xA0);
        let config = BaseBackupConfig::new(data.path(), wal.path(), target.path(), SEGMENT_SIZE)
            .with_lsn_range(Lsn::new(1), Lsn::new(5));
        let result =
            perform_base_backup(&config, &BaseBackupOptions::default().with_label("no wal"))
                .unwrap();
        assert_eq!(result.wal_segments, [0]);
        assert!(result.wal_stream.is_empty());
    }

    #[test]
    fn missing_wal_segment_is_an_error() {
        let (data, wal, target) = data_dir("backup_missing_wal");
        let config = BaseBackupConfig::new(data.path(), wal.path(), target.path(), SEGMENT_SIZE)
            .with_lsn_range(Lsn::ZERO, Lsn::new(100));
        let err = perform_base_backup(&config, &BaseBackupOptions::default()).unwrap_err();
        assert!(err.is_corrupt(), "{err}");
    }

    #[test]
    fn backwards_range_is_rejected() {
        let (data, wal, target) = data_dir("backup_backwards");
        let config = BaseBackupConfig::new(data.path(), wal.path(), target.path(), SEGMENT_SIZE)
            .with_lsn_range(Lsn::new(100), Lsn::new(50));
        assert!(matches!(
            perform_base_backup(&config, &BaseBackupOptions::default()),
            Err(ReplicationError::InvalidLsn(_))
        ));
    }

    #[test]
    fn target_inside_data_dir_is_rejected() {
        let (data, wal, _) = data_dir("backup_inside");
        let target = data.path().join("backup_target");
        std::fs::create_dir_all(&target).unwrap();
        let config = BaseBackupConfig::new(data.path(), wal.path(), target.as_path(), SEGMENT_SIZE);
        assert!(matches!(
            perform_base_backup(&config, &BaseBackupOptions::default()),
            Err(ReplicationError::Config(_))
        ));
    }

    #[test]
    fn existing_backup_target_is_rejected() {
        let (data, wal, target) = data_dir("backup_existing");
        write(&target.path().join(BACKUP_LABEL_FILE), b"old backup");
        let config = BaseBackupConfig::new(data.path(), wal.path(), target.path(), SEGMENT_SIZE);
        assert!(matches!(
            perform_base_backup(&config, &BaseBackupOptions::default()),
            Err(ReplicationError::Config(_))
        ));
    }

    #[test]
    fn tablespace_map_lists_tablespaces() {
        let (data, wal, target) = data_dir("backup_tablespace");
        write_wal(&wal, 0, 0);
        let tblspc = data.path().join("pg_tblspc/16384");
        std::fs::create_dir_all(&tblspc).unwrap();
        let config = BaseBackupConfig::new(data.path(), wal.path(), target.path(), SEGMENT_SIZE)
            .with_lsn_range(Lsn::ZERO, Lsn::new(1));
        perform_base_backup(&config, &BaseBackupOptions::default()).unwrap();
        let map = std::fs::read_to_string(target.path().join(TABLESPACE_MAP_FILE)).unwrap();
        assert!(map.starts_with("16384 "), "{map}");
        assert!(
            map.contains(&tblspc.to_string_lossy().into_owned()),
            "{map}"
        );
    }

    #[test]
    fn request_options_are_carried_over() {
        let request = BaseBackupRequest::new("label")
            .with_target("/tmp/x")
            .with_wal(true)
            .with_fast(true)
            .with_max_rate(42);
        let options = BaseBackupOptions::from_request(&request);
        assert_eq!(options.label, "label");
        assert!(options.wal);
        assert!(options.fast);
        assert_eq!(options.max_rate, Some(42));
    }

    #[test]
    fn utc_formatting_is_correct() {
        assert_eq!(format_utc(UNIX_EPOCH), "1970-01-01 00:00:00 UTC");
        assert_eq!(
            format_utc(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
            "2023-11-14 22:13:20 UTC"
        );
        assert_eq!(
            format_utc(UNIX_EPOCH + Duration::from_secs(86_400 * 365)),
            "1971-01-01 00:00:00 UTC"
        );
    }
}
