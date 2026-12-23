//! WAL segment sizing, naming and lifecycle.
//!
//! WAL segment files live under `pg_wal` and are named with PostgreSQL's
//! 24-hex-digit convention:
//!
//! ```text
//! TTTTTTTTLLLLLLLLSSSSSSSS
//! ```
//!
//! where `TTTTTTTT` is the timeline, `LLLLLLLL` is the log number and
//! `SSSSSSSS` is the segment number within that log.  A segment holds
//! `segment_size` bytes; the default is 16 MiB.
//!
//! Segments no longer needed for crash recovery can be marked for archival by
//! renaming them to `<name>.ready`.  An archiver consumes the `.ready` file and
//! the name may later be recycled (reused) for a new segment.  [`SegmentNaming`]
//! exposes both operations; callers are responsible for making sure a segment
//! is no longer needed before recycling it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::error::WalError;
use crate::fsutil::fsync_dir;
use crate::lsn::Lsn;
use crate::timeline::TimelineId;

/// Default WAL segment size (16 MiB), matching PostgreSQL's default.
pub const DEFAULT_SEGMENT_SIZE: u64 = 16 * 1024 * 1024;

/// Largest supported WAL segment size (1 GiB).
pub const MAX_SEGMENT_SIZE: u64 = 1024 * 1024 * 1024;

const LOG_SIZE: u64 = 0x1_0000_0000;

/// Maps LSNs to WAL segment files for one timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentNaming {
    timeline: TimelineId,
    segment_size: u64,
}

impl SegmentNaming {
    /// Creates a naming scheme.
    ///
    /// `segment_size` must be non-zero, at most [`MAX_SEGMENT_SIZE`] and must
    /// evenly divide the 4 GiB `XLogId` space so that names stay unambiguous.
    /// Small sizes are accepted to make tests fast.
    pub fn new(timeline: TimelineId, segment_size: u64) -> Result<Self, WalError> {
        if segment_size == 0 {
            return Err(WalError::InvalidConfig(
                "WAL segment size must be non-zero".to_string(),
            ));
        }
        if segment_size > MAX_SEGMENT_SIZE {
            return Err(WalError::InvalidConfig(format!(
                "WAL segment size {segment_size} exceeds the {MAX_SEGMENT_SIZE}-byte maximum"
            )));
        }
        if LOG_SIZE % segment_size != 0 {
            return Err(WalError::InvalidConfig(format!(
                "WAL segment size {segment_size} must evenly divide {LOG_SIZE}"
            )));
        }
        Ok(Self {
            timeline,
            segment_size,
        })
    }

    /// The timeline used in segment names.
    pub fn timeline(&self) -> TimelineId {
        self.timeline
    }

    /// The configured segment size in bytes.
    pub fn segment_size(&self) -> u64 {
        self.segment_size
    }

    /// Number of segments per 4 GiB log.
    pub fn segments_per_log(&self) -> u64 {
        LOG_SIZE / self.segment_size
    }

    /// The segment number containing `lsn`.
    pub fn segment_number(&self, lsn: Lsn) -> u64 {
        lsn.segment_number(self.segment_size)
    }

    /// The first LSN of segment `segment`.
    pub fn segment_start(&self, segment: u64) -> Lsn {
        Lsn::new(segment.saturating_mul(self.segment_size))
    }

    /// The active file name for `segment` (24 uppercase hex digits).
    pub fn file_name(&self, segment: u64) -> String {
        let per_log = self.segments_per_log();
        let log = segment / per_log;
        let seg = segment % per_log;
        format!("{:08X}{:08X}{:08X}", self.timeline.as_u32(), log, seg)
    }

    /// The `.ready` archival name for `segment`.
    pub fn ready_file_name(&self, segment: u64) -> String {
        format!("{}.ready", self.file_name(segment))
    }

    /// The `.sealed` name for a completed segment.
    pub fn sealed_file_name(&self, segment: u64) -> String {
        format!("{}.sealed", self.file_name(segment))
    }

    /// The `.tmp` name used while a segment is being promoted.
    pub fn tmp_file_name(&self, segment: u64) -> String {
        format!("{}.tmp", self.file_name(segment))
    }

    /// The `.done` archive-status name for `segment`.
    pub fn done_file_name(&self, segment: u64) -> String {
        format!("{}.done", self.file_name(segment))
    }

    /// Parses a 24-hex-digit segment file name (without suffix).
    ///
    /// Returns `None` when the name is malformed or belongs to another
    /// timeline.
    pub fn segment_from_file_name(&self, name: &str) -> Option<u64> {
        if name.len() != 24 || !name.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let timeline = u32::from_str_radix(&name[0..8], 16).ok()?;
        if timeline != self.timeline.as_u32() {
            return None;
        }
        let log = u64::from_str_radix(&name[8..16], 16).ok()?;
        let seg = u64::from_str_radix(&name[16..24], 16).ok()?;
        if seg >= self.segments_per_log() {
            return None;
        }
        Some(log * self.segments_per_log() + seg)
    }

    /// Path of the active file for `segment` inside `dir`.
    pub fn path(&self, dir: impl AsRef<Path>, segment: u64) -> PathBuf {
        dir.as_ref().join(self.file_name(segment))
    }

    /// Path of the `.ready` file for `segment` inside `dir`.
    pub fn ready_path(&self, dir: impl AsRef<Path>, segment: u64) -> PathBuf {
        dir.as_ref().join(self.ready_file_name(segment))
    }

    /// Path of the `.sealed` file for `segment` inside `dir`.
    pub fn sealed_path(&self, dir: impl AsRef<Path>, segment: u64) -> PathBuf {
        dir.as_ref().join(self.sealed_file_name(segment))
    }

    /// Path of the `.tmp` file for `segment` inside `dir`.
    pub fn tmp_path(&self, dir: impl AsRef<Path>, segment: u64) -> PathBuf {
        dir.as_ref().join(self.tmp_file_name(segment))
    }

    /// Path of the `.done` archive-status file for `segment` inside `dir`.
    pub fn done_path(&self, dir: impl AsRef<Path>, segment: u64) -> PathBuf {
        dir.as_ref().join(self.done_file_name(segment))
    }

    /// Renames an active segment to its `.ready` archival name.
    ///
    /// The directory entry is fsynced before returning.
    pub fn archive_ready(&self, dir: impl AsRef<Path>, segment: u64) -> Result<(), WalError> {
        let dir = dir.as_ref();
        fs::rename(self.path(dir, segment), self.ready_path(dir, segment))?;
        fsync_dir(dir)?;
        Ok(())
    }

    /// Recycles a segment name so it can be reused.
    ///
    /// The `.ready` file is removed when present, otherwise the active file is
    /// removed.  The caller must ensure the segment is no longer needed for
    /// crash recovery or archival.
    pub fn recycle(&self, dir: impl AsRef<Path>, segment: u64) -> Result<(), WalError> {
        let dir = dir.as_ref();
        let ready = self.ready_path(dir, segment);
        let target = if ready.exists() {
            ready
        } else {
            self.path(dir, segment)
        };
        match fs::remove_file(&target) {
            Ok(()) => {
                fsync_dir(dir)?;
                Ok(())
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(WalError::Io(err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_SEGMENT_SIZE, SegmentNaming};
    use crate::error::WalError;
    use crate::test_support::TempDir;
    use crate::timeline::TimelineId;

    #[test]
    fn segment_file_name_matches_postgresql_layout() {
        let naming = SegmentNaming::new(TimelineId::FIRST, DEFAULT_SEGMENT_SIZE).unwrap();
        assert_eq!(naming.file_name(0), "000000010000000000000000");
        assert_eq!(naming.file_name(1), "000000010000000000000001");
        assert_eq!(naming.ready_file_name(1), "000000010000000000000001.ready");
        assert_eq!(naming.segments_per_log(), 256);
    }

    #[test]
    fn segment_number_and_start_are_inverse() {
        let naming = SegmentNaming::new(TimelineId::new(2), 64).unwrap();
        for segment in [0u64, 1, 7, 100] {
            let start = naming.segment_start(segment);
            assert_eq!(naming.segment_number(start), segment);
            assert_eq!(start.offset_in_segment(64), 0);
        }
        assert_eq!(naming.file_name(0), "000000020000000000000000");
    }

    #[test]
    fn invalid_segment_sizes_are_rejected() {
        let timeline = TimelineId::FIRST;
        assert!(matches!(
            SegmentNaming::new(timeline, 0),
            Err(WalError::InvalidConfig(_))
        ));
        assert!(matches!(
            SegmentNaming::new(timeline, super::MAX_SEGMENT_SIZE + 1),
            Err(WalError::InvalidConfig(_))
        ));
        assert!(matches!(
            SegmentNaming::new(timeline, 3),
            Err(WalError::InvalidConfig(_))
        ));
    }

    #[test]
    fn archive_and_recycle_segment_names() {
        let dir = TempDir::new("segments");
        let naming = SegmentNaming::new(TimelineId::FIRST, 64).unwrap();
        std::fs::write(naming.path(dir.path(), 3), b"segment data").unwrap();
        naming.archive_ready(dir.path(), 3).unwrap();
        assert!(!naming.path(dir.path(), 3).exists());
        assert!(naming.ready_path(dir.path(), 3).exists());
        naming.recycle(dir.path(), 3).unwrap();
        assert!(!naming.ready_path(dir.path(), 3).exists());
        // Recycling a missing segment is a no-op.
        naming.recycle(dir.path(), 3).unwrap();
    }
}
