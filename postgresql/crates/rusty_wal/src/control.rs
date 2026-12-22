//! Checkpoint metadata and the checkpointer.
//!
//! `pg_control` records the durable state needed to start recovery: the
//! checkpoint and redo LSNs, the timeline, the system identifier and the WAL
//! segment size.  It is written atomically (temp file, `fsync`, rename,
//! directory `fsync`) and carries a CRC32C so a torn or damaged copy is
//! detected instead of trusted.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use rusty_storage::crc32c;

use crate::error::WalError;
use crate::fsutil::fsync_dir;
use crate::lsn::Lsn;
use crate::segment::SegmentNaming;
use crate::timeline::TimelineId;

/// Size of the serialized control file in bytes.
pub const CONTROL_FILE_SIZE: usize = 64;

const MAGIC: u32 = 0x5250_4743;
const FORMAT_VERSION: u32 = 1;
const CHECKSUM_OFFSET: usize = 60;

/// State stored in the control file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlFileState {
    /// The server is starting up.
    Starting,
    /// The server is running normally.
    Running,
    /// The server shut down cleanly.
    ShutDown,
    /// The server is performing crash recovery.
    CrashRecovery,
    /// The server is replaying archived WAL.
    InArchiveRecovery,
}

impl ControlFileState {
    /// The on-disk byte for this state.
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Starting => 0,
            Self::Running => 1,
            Self::ShutDown => 2,
            Self::CrashRecovery => 3,
            Self::InArchiveRecovery => 4,
        }
    }

    /// Decodes an on-disk state byte.
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Starting),
            1 => Some(Self::Running),
            2 => Some(Self::ShutDown),
            3 => Some(Self::CrashRecovery),
            4 => Some(Self::InArchiveRecovery),
            _ => None,
        }
    }
}

/// The durable checkpoint state stored in `pg_control`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlFile {
    /// Unique identifier of the database cluster.
    pub system_identifier: u64,
    /// LSN of the last completed checkpoint.
    pub checkpoint_lsn: Lsn,
    /// LSN at which redo must start after a crash.
    pub redo_lsn: Lsn,
    /// Current timeline.
    pub timeline: TimelineId,
    /// WAL segment size used by the cluster.
    pub wal_segment_size: u64,
    /// State of the server when the file was written.
    pub state: ControlFileState,
}

impl ControlFile {
    /// Creates a control file with zero LSNs and [`ControlFileState::ShutDown`].
    pub fn new(system_identifier: u64, wal_segment_size: u64, timeline: TimelineId) -> Self {
        Self {
            system_identifier,
            checkpoint_lsn: Lsn::ZERO,
            redo_lsn: Lsn::ZERO,
            timeline,
            wal_segment_size,
            state: ControlFileState::ShutDown,
        }
    }

    /// Returns a copy with the checkpoint and redo LSNs set.
    pub fn with_lsns(mut self, checkpoint_lsn: Lsn, redo_lsn: Lsn) -> Self {
        self.checkpoint_lsn = checkpoint_lsn;
        self.redo_lsn = redo_lsn;
        self
    }

    /// Returns a copy with a different state.
    pub fn with_state(mut self, state: ControlFileState) -> Self {
        self.state = state;
        self
    }

    /// Serializes the control file, appending its CRC32C.
    pub fn encode(&self) -> [u8; CONTROL_FILE_SIZE] {
        let mut bytes = [0u8; CONTROL_FILE_SIZE];
        bytes[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        bytes[4..8].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.system_identifier.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.checkpoint_lsn.as_u64().to_le_bytes());
        bytes[24..32].copy_from_slice(&self.redo_lsn.as_u64().to_le_bytes());
        bytes[32..36].copy_from_slice(&self.timeline.as_u32().to_le_bytes());
        bytes[36..44].copy_from_slice(&self.wal_segment_size.to_le_bytes());
        bytes[44] = self.state.as_u8();
        let checksum = crc32c(&bytes[..CHECKSUM_OFFSET]);
        bytes[CHECKSUM_OFFSET..].copy_from_slice(&checksum.to_le_bytes());
        bytes
    }

    /// The checksum that would be stored for this control file.
    pub fn checksum(&self) -> u32 {
        crc32c(&self.encode()[..CHECKSUM_OFFSET])
    }

    /// Decodes and validates a control file.
    pub fn decode(bytes: &[u8]) -> Result<Self, WalError> {
        if bytes.len() < CONTROL_FILE_SIZE {
            return Err(WalError::corrupt("control file is truncated"));
        }
        let magic = u32::from_le_bytes(bytes[0..4].try_into().expect("four-byte slice"));
        if magic != MAGIC {
            return Err(WalError::corrupt(format!(
                "control file magic {magic:#010X} is not {MAGIC:#010X}"
            )));
        }
        let version = u32::from_le_bytes(bytes[4..8].try_into().expect("four-byte slice"));
        if version != FORMAT_VERSION {
            return Err(WalError::corrupt(format!(
                "control file version {version} is not {FORMAT_VERSION}"
            )));
        }
        let stored = u32::from_le_bytes(
            bytes[CHECKSUM_OFFSET..CONTROL_FILE_SIZE]
                .try_into()
                .expect("four-byte slice"),
        );
        let actual = crc32c(&bytes[..CHECKSUM_OFFSET]);
        if stored != actual {
            return Err(WalError::corrupt(format!(
                "control file checksum mismatch: stored {stored:#010X}, computed {actual:#010X}"
            )));
        }
        let system_identifier =
            u64::from_le_bytes(bytes[8..16].try_into().expect("eight-byte slice"));
        let checkpoint_lsn = Lsn::new(u64::from_le_bytes(
            bytes[16..24].try_into().expect("eight-byte slice"),
        ));
        let redo_lsn = Lsn::new(u64::from_le_bytes(
            bytes[24..32].try_into().expect("eight-byte slice"),
        ));
        let timeline = TimelineId::new(u32::from_le_bytes(
            bytes[32..36].try_into().expect("four-byte slice"),
        ));
        let wal_segment_size =
            u64::from_le_bytes(bytes[36..44].try_into().expect("eight-byte slice"));
        let state = ControlFileState::from_u8(bytes[44]).ok_or_else(|| {
            WalError::corrupt(format!("unknown control file state {}", bytes[44]))
        })?;
        SegmentNaming::new(timeline, wal_segment_size).map_err(|err| {
            WalError::corrupt(format!("control file has an invalid segment size: {err}"))
        })?;
        Ok(Self {
            system_identifier,
            checkpoint_lsn,
            redo_lsn,
            timeline,
            wal_segment_size,
            state,
        })
    }

    /// Reads and validates a control file.
    pub fn read(path: impl AsRef<Path>) -> Result<Self, WalError> {
        let bytes = fs::read(path)?;
        Self::decode(&bytes)
    }

    /// Writes the control file atomically.
    ///
    /// The data goes to `<name>.tmp`, is fsynced, renamed over the target and
    /// the parent directory is fsynced.
    pub fn write_atomic(&self, path: impl AsRef<Path>) -> Result<(), WalError> {
        let path = path.as_ref();
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let file_name = path
            .file_name()
            .ok_or_else(|| WalError::InvalidConfig("control file path has no name".to_string()))?;
        let tmp = parent.join(format!("{}.tmp", file_name.to_string_lossy()));
        {
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&tmp)?;
            file.write_all(&self.encode())?;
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
}

/// Writes checkpoint metadata into a control file.
#[derive(Clone, Debug)]
pub struct Checkpointer {
    path: PathBuf,
    system_identifier: u64,
    wal_segment_size: u64,
    timeline: TimelineId,
}

impl Checkpointer {
    /// Creates a checkpointer for the control file at `path`.
    pub fn new(
        path: impl Into<PathBuf>,
        system_identifier: u64,
        wal_segment_size: u64,
        timeline: TimelineId,
    ) -> Self {
        Self {
            path: path.into(),
            system_identifier,
            wal_segment_size,
            timeline,
        }
    }

    /// The control file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes a checkpoint with the given LSNs and state, returning the
    /// control file that was persisted.
    pub fn write_checkpoint(
        &self,
        checkpoint_lsn: Lsn,
        redo_lsn: Lsn,
        state: ControlFileState,
    ) -> Result<ControlFile, WalError> {
        let control =
            ControlFile::new(self.system_identifier, self.wal_segment_size, self.timeline)
                .with_lsns(checkpoint_lsn, redo_lsn)
                .with_state(state);
        control.write_atomic(&self.path)?;
        Ok(control)
    }
}

#[cfg(test)]
mod tests {
    use super::{CONTROL_FILE_SIZE, Checkpointer, ControlFile, ControlFileState};
    use crate::error::WalError;
    use crate::lsn::Lsn;
    use crate::test_support::TempDir;
    use crate::timeline::TimelineId;

    fn sample() -> ControlFile {
        ControlFile::new(0x1234_5678_9ABC_DEF0, 16 * 1024 * 1024, TimelineId::new(3))
            .with_lsns(Lsn::new(0x1_0000_2000), Lsn::new(0x1_0000_1000))
            .with_state(ControlFileState::CrashRecovery)
    }

    #[test]
    fn control_file_roundtrip() {
        let control = sample();
        let encoded = control.encode();
        assert_eq!(encoded.len(), CONTROL_FILE_SIZE);
        let decoded = ControlFile::decode(&encoded).unwrap();
        assert_eq!(decoded, control);
        assert_eq!(decoded.checksum(), control.checksum());
    }

    #[test]
    fn control_file_detects_corruption() {
        let mut encoded = sample().encode();
        encoded[20] ^= 0x01;
        let err = ControlFile::decode(&encoded).unwrap_err();
        assert!(matches!(err, WalError::Corrupt(_)), "{err}");
    }

    #[test]
    fn control_file_rejects_bad_magic_and_truncation() {
        let mut encoded = sample().encode();
        encoded[0] ^= 0xFF;
        assert!(ControlFile::decode(&encoded).unwrap_err().is_corrupt());
        assert!(
            ControlFile::decode(&sample().encode()[..CONTROL_FILE_SIZE - 1])
                .unwrap_err()
                .is_corrupt()
        );
    }

    #[test]
    fn control_file_atomic_write_roundtrip() {
        let dir = TempDir::new("control_atomic");
        let path = dir.path().join("pg_control");
        let first = sample();
        first.write_atomic(&path).unwrap();
        assert_eq!(ControlFile::read(&path).unwrap(), first);
        assert!(!dir.path().join("pg_control.tmp").exists());

        let second = first.clone().with_state(ControlFileState::Running);
        second.write_atomic(&path).unwrap();
        assert_eq!(ControlFile::read(&path).unwrap(), second);
        assert!(!dir.path().join("pg_control.tmp").exists());
    }

    #[test]
    fn checkpointer_writes_checkpoint_metadata() {
        let dir = TempDir::new("control_checkpointer");
        let path = dir.path().join("pg_control");
        let checkpointer = Checkpointer::new(&path, 99, 1024, TimelineId::new(2));
        assert_eq!(checkpointer.path(), path);
        let written = checkpointer
            .write_checkpoint(Lsn::new(500), Lsn::new(400), ControlFileState::ShutDown)
            .unwrap();
        let read = ControlFile::read(&path).unwrap();
        assert_eq!(read, written);
        assert_eq!(read.system_identifier, 99);
        assert_eq!(read.wal_segment_size, 1024);
        assert_eq!(read.timeline, TimelineId::new(2));
        assert_eq!(read.checkpoint_lsn, Lsn::new(500));
        assert_eq!(read.redo_lsn, Lsn::new(400));
        assert_eq!(read.state, ControlFileState::ShutDown);
    }

    #[test]
    fn control_file_state_encoding_roundtrips() {
        for state in [
            ControlFileState::Starting,
            ControlFileState::Running,
            ControlFileState::ShutDown,
            ControlFileState::CrashRecovery,
            ControlFileState::InArchiveRecovery,
        ] {
            assert_eq!(ControlFileState::from_u8(state.as_u8()), Some(state));
        }
        assert_eq!(ControlFileState::from_u8(255), None);
    }
}
