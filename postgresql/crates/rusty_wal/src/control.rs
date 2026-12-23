//! Checkpoint metadata and the checkpointer.
//!
//! `pg_control` records the durable state needed to start recovery: the
//! checkpoint and redo LSNs, the timeline, the system identifier and the WAL
//! segment size.  It is written atomically (temp file, `fsync`, rename,
//! directory `fsync`) and carries a CRC32C so a torn or damaged copy is
//! detected instead of trusted.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusty_storage::crc32c;

use crate::error::WalError;
use crate::fsutil::write_atomic;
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
        write_atomic(path.as_ref(), &self.encode())
    }
}

/// Policy for deciding when to run a checkpoint and how fast to finish it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CheckpointConfig {
    /// Maximum time between checkpoints.
    pub timeout: Duration,
    /// WAL volume that forces a checkpoint.
    pub max_wal_size: u64,
    /// Fraction of `timeout` the checkpoint should take to complete.
    ///
    /// `0.5` spreads the work over half the timeout, leaving the rest as
    /// headroom; `1.0` uses the whole interval.
    pub completion_target: f64,
}

impl Default for CheckpointConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(300),
            max_wal_size: 1024 * 1024 * 1024,
            completion_target: 0.5,
        }
    }
}

impl CheckpointConfig {
    /// Creates a validated configuration.
    pub fn new(
        timeout: Duration,
        max_wal_size: u64,
        completion_target: f64,
    ) -> Result<Self, WalError> {
        if max_wal_size == 0 {
            return Err(WalError::InvalidConfig(
                "checkpoint max_wal_size must be non-zero".to_string(),
            ));
        }
        if !completion_target.is_finite() || completion_target <= 0.0 || completion_target > 1.0 {
            return Err(WalError::InvalidConfig(format!(
                "checkpoint completion_target {completion_target} must be in (0, 1]"
            )));
        }
        Ok(Self {
            timeout,
            max_wal_size,
            completion_target,
        })
    }

    /// Duration the checkpoint should be spread over.
    pub fn target_duration(&self) -> Duration {
        self.timeout.mul_f64(self.completion_target)
    }
}

/// Why a checkpoint was requested.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckpointTrigger {
    /// The checkpoint timeout elapsed.
    Time,
    /// `max_wal_size` worth of WAL accumulated.
    WalSize,
}

/// One slice of a checkpoint's write work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckpointBatch {
    /// First LSN in the slice.
    pub start_lsn: Lsn,
    /// One past the last LSN in the slice.
    pub end_lsn: Lsn,
}

impl CheckpointBatch {
    /// Bytes covered by the slice.
    pub fn bytes(&self) -> u64 {
        self.end_lsn
            .as_u64()
            .saturating_sub(self.start_lsn.as_u64())
    }
}

/// A checkpoint that a [`Checkpointer`] decided to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointPlan {
    /// LSN of the checkpoint's start.
    pub checkpoint_lsn: Lsn,
    /// LSN from which recovery must replay.
    pub redo_lsn: Lsn,
    /// LSN reached when the decision was made.
    pub end_lsn: Lsn,
    /// What triggered the checkpoint.
    pub trigger: CheckpointTrigger,
    /// Duration over which writes should be spread.
    pub target_duration: Duration,
    /// Write slices, in order.
    pub batches: Vec<CheckpointBatch>,
}

impl CheckpointPlan {
    /// Total WAL bytes covered by the plan.
    pub fn total_bytes(&self) -> u64 {
        self.batches.iter().map(CheckpointBatch::bytes).sum()
    }

    /// Number of write slices.
    pub fn batch_count(&self) -> usize {
        self.batches.len()
    }

    /// How long to wait before starting batch `completed` when `elapsed` has
    /// already passed since the checkpoint started.
    ///
    /// This is the pacing function behind `completion_target`: the ideal
    /// progress is linear, and a batch that is ahead of it waits.
    pub fn pacing_delay(&self, completed: usize, elapsed: Duration) -> Duration {
        if self.batches.is_empty() {
            return Duration::ZERO;
        }
        let fraction = completed.min(self.batches.len()) as f64 / self.batches.len() as f64;
        self.target_duration
            .mul_f64(fraction)
            .saturating_sub(elapsed)
    }
}

/// Stateful checkpoint trigger that remembers the last completed checkpoint.
#[derive(Clone, Debug)]
pub struct CheckpointPolicy {
    config: CheckpointConfig,
    last_checkpoint_time: Option<Instant>,
    last_checkpoint_lsn: Lsn,
}

impl Default for CheckpointPolicy {
    fn default() -> Self {
        Self {
            config: CheckpointConfig::default(),
            last_checkpoint_time: None,
            last_checkpoint_lsn: Lsn::ZERO,
        }
    }
}

impl CheckpointPolicy {
    /// Creates a policy with a validated configuration.
    pub fn new(config: CheckpointConfig) -> Result<Self, WalError> {
        let config = CheckpointConfig::new(
            config.timeout,
            config.max_wal_size,
            config.completion_target,
        )?;
        Ok(Self {
            config,
            last_checkpoint_time: None,
            last_checkpoint_lsn: Lsn::ZERO,
        })
    }

    /// The current configuration.
    pub fn config(&self) -> CheckpointConfig {
        self.config
    }

    /// Replaces the configuration.
    pub fn set_config(&mut self, config: CheckpointConfig) -> Result<(), WalError> {
        self.config = CheckpointConfig::new(
            config.timeout,
            config.max_wal_size,
            config.completion_target,
        )?;
        Ok(())
    }

    /// LSN of the last completed checkpoint.
    pub fn last_checkpoint_lsn(&self) -> Lsn {
        self.last_checkpoint_lsn
    }

    /// Time of the last completed checkpoint, if any.
    pub fn last_checkpoint_time(&self) -> Option<Instant> {
        self.last_checkpoint_time
    }

    /// Decides whether a checkpoint is due at `now` with WAL at `current_lsn`.
    ///
    /// The first call only establishes a baseline and returns `None`.
    pub fn plan(&mut self, now: Instant, current_lsn: Lsn) -> Option<CheckpointPlan> {
        let Some(last_time) = self.last_checkpoint_time else {
            self.last_checkpoint_time = Some(now);
            self.last_checkpoint_lsn = current_lsn;
            return None;
        };
        let elapsed = now.saturating_duration_since(last_time);
        let wal_bytes = current_lsn
            .as_u64()
            .saturating_sub(self.last_checkpoint_lsn.as_u64());
        let trigger = if wal_bytes >= self.config.max_wal_size {
            CheckpointTrigger::WalSize
        } else if elapsed >= self.config.timeout {
            CheckpointTrigger::Time
        } else {
            return None;
        };
        let start = self.last_checkpoint_lsn;
        let total = wal_bytes;
        let batch_count = 8u64;
        let batches = (0..batch_count)
            .map(|index| CheckpointBatch {
                start_lsn: start + total * index / batch_count,
                end_lsn: start + total * (index + 1) / batch_count,
            })
            .collect();
        Some(CheckpointPlan {
            checkpoint_lsn: current_lsn,
            redo_lsn: self.last_checkpoint_lsn,
            end_lsn: current_lsn,
            trigger,
            target_duration: self.config.target_duration(),
            batches,
        })
    }

    /// Records that a checkpoint finished at `lsn`.
    pub fn mark_completed(&mut self, now: Instant, lsn: Lsn) {
        self.last_checkpoint_time = Some(now);
        self.last_checkpoint_lsn = lsn;
    }
}

/// Writes checkpoint metadata into a control file.
#[derive(Clone, Debug)]
pub struct Checkpointer {
    path: PathBuf,
    system_identifier: u64,
    wal_segment_size: u64,
    timeline: TimelineId,
    policy: CheckpointPolicy,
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
            policy: CheckpointPolicy::default(),
        }
    }

    /// The control file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The current checkpoint policy state.
    pub fn policy(&self) -> &CheckpointPolicy {
        &self.policy
    }

    /// Replaces the checkpoint configuration.
    pub fn set_checkpoint_config(&mut self, config: CheckpointConfig) -> Result<(), WalError> {
        self.policy.set_config(config)
    }

    /// Decides whether a checkpoint is due and, if so, returns its plan.
    pub fn decide_checkpoint(&mut self, now: Instant, current_lsn: Lsn) -> Option<CheckpointPlan> {
        self.policy.plan(now, current_lsn)
    }

    /// Completes a planned checkpoint, recording `redo_lsn` and `end_lsn` in
    /// the control file atomically.
    pub fn complete_checkpoint(
        &mut self,
        now: Instant,
        plan: &CheckpointPlan,
        end_lsn: Lsn,
    ) -> Result<ControlFile, WalError> {
        let control = self.write_checkpoint(end_lsn, plan.redo_lsn, ControlFileState::Running)?;
        self.policy.mark_completed(now, end_lsn);
        Ok(control)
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
    use std::time::{Duration, Instant};

    use super::{
        CONTROL_FILE_SIZE, CheckpointConfig, CheckpointPolicy, CheckpointTrigger, Checkpointer,
        ControlFile, ControlFileState,
    };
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

    #[test]
    fn timeout_triggers_a_checkpoint() {
        let config = CheckpointConfig::new(Duration::from_secs(10), 1_000_000, 0.5).unwrap();
        let mut policy = CheckpointPolicy::new(config).unwrap();
        let start = Instant::now();
        assert!(policy.plan(start, Lsn::new(100)).is_none());
        assert!(
            policy
                .plan(start + Duration::from_secs(9), Lsn::new(200))
                .is_none()
        );
        let plan = policy
            .plan(start + Duration::from_secs(10), Lsn::new(300))
            .unwrap();
        assert_eq!(plan.trigger, CheckpointTrigger::Time);
        assert_eq!(plan.redo_lsn, Lsn::new(100));
        assert_eq!(plan.end_lsn, Lsn::new(300));
        assert_eq!(plan.checkpoint_lsn, Lsn::new(300));
    }

    #[test]
    fn wal_volume_triggers_a_checkpoint() {
        let config = CheckpointConfig::new(Duration::from_secs(3600), 100, 0.5).unwrap();
        let mut policy = CheckpointPolicy::new(config).unwrap();
        let start = Instant::now();
        assert!(policy.plan(start, Lsn::ZERO).is_none());
        assert!(policy.plan(start, Lsn::new(99)).is_none());
        let plan = policy.plan(start, Lsn::new(100)).unwrap();
        assert_eq!(plan.trigger, CheckpointTrigger::WalSize);
    }

    #[test]
    fn completion_target_paces_checkpoint_writes() {
        let config = CheckpointConfig::new(Duration::from_secs(8), 1_000_000, 0.5).unwrap();
        assert_eq!(config.target_duration(), Duration::from_secs(4));
        let mut policy = CheckpointPolicy::new(config).unwrap();
        let start = Instant::now();
        policy.plan(start, Lsn::ZERO);
        let plan = policy
            .plan(start + Duration::from_secs(8), Lsn::new(800))
            .unwrap();
        assert_eq!(plan.total_bytes(), 800);
        assert_eq!(plan.batch_count(), 8);
        assert_eq!(plan.batches[0].start_lsn, Lsn::ZERO);
        assert_eq!(plan.batches[7].end_lsn, Lsn::new(800));
        assert_eq!(plan.pacing_delay(2, Duration::ZERO), Duration::from_secs(1));
        assert_eq!(
            plan.pacing_delay(4, Duration::from_secs(1)),
            Duration::from_secs(1)
        );
        assert_eq!(plan.pacing_delay(4, Duration::from_secs(5)), Duration::ZERO);
    }

    #[test]
    fn checkpointer_completes_and_records_both_lsns() {
        let dir = TempDir::new("control_policy");
        let path = dir.path().join("pg_control");
        let mut checkpointer = Checkpointer::new(&path, 1, 1024, TimelineId::FIRST);
        checkpointer
            .set_checkpoint_config(
                CheckpointConfig::new(Duration::from_secs(1), 10_000, 1.0).unwrap(),
            )
            .unwrap();
        let start = Instant::now();
        assert!(
            checkpointer
                .decide_checkpoint(start, Lsn::new(50))
                .is_none()
        );
        let plan = checkpointer
            .decide_checkpoint(start + Duration::from_secs(1), Lsn::new(150))
            .unwrap();
        let written = checkpointer
            .complete_checkpoint(start + Duration::from_secs(1), &plan, Lsn::new(160))
            .unwrap();
        let read = ControlFile::read(&path).unwrap();
        assert_eq!(read, written);
        assert_eq!(read.checkpoint_lsn, Lsn::new(160));
        assert_eq!(read.redo_lsn, Lsn::new(50));
        assert_eq!(read.state, ControlFileState::Running);
        assert_eq!(checkpointer.policy().last_checkpoint_lsn(), Lsn::new(160));
        assert!(!dir.path().join("pg_control.tmp").exists());
    }

    #[test]
    fn checkpoint_config_is_validated() {
        assert!(CheckpointConfig::new(Duration::from_secs(1), 0, 0.5).is_err());
        assert!(CheckpointConfig::new(Duration::from_secs(1), 10, 0.0).is_err());
        assert!(CheckpointConfig::new(Duration::from_secs(1), 10, 1.5).is_err());
        assert!(CheckpointConfig::new(Duration::from_secs(1), 10, f64::NAN).is_err());
        assert!(CheckpointConfig::new(Duration::from_secs(1), 10, 1.0).is_ok());
    }

    #[test]
    fn marking_a_checkpoint_resets_the_trigger_window() {
        let config = CheckpointConfig::new(Duration::from_secs(10), 1_000, 0.5).unwrap();
        let mut policy = CheckpointPolicy::new(config).unwrap();
        let start = Instant::now();
        assert!(policy.plan(start, Lsn::ZERO).is_none());
        let plan = policy
            .plan(start + Duration::from_secs(10), Lsn::new(100))
            .unwrap();
        assert_eq!(plan.trigger, CheckpointTrigger::Time);
        policy.mark_completed(start + Duration::from_secs(10), Lsn::new(100));
        assert!(
            policy
                .plan(start + Duration::from_secs(11), Lsn::new(150))
                .is_none()
        );
        assert!(
            policy
                .plan(start + Duration::from_secs(20), Lsn::new(200))
                .is_some()
        );
    }

    #[test]
    fn wal_size_wins_when_both_triggers_are_ready() {
        let config = CheckpointConfig::new(Duration::from_secs(1), 100, 0.5).unwrap();
        let mut policy = CheckpointPolicy::new(config).unwrap();
        let start = Instant::now();
        assert!(policy.plan(start, Lsn::ZERO).is_none());
        let plan = policy
            .plan(start + Duration::from_secs(2), Lsn::new(100))
            .unwrap();
        assert_eq!(plan.trigger, CheckpointTrigger::WalSize);
    }
}
