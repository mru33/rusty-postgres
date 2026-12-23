//! Recovery targets, signals and point-in-time recovery records.
//!
//! A recovery target stops redo at an LSN, transaction id, commit time or
//! named restore point.  The target action decides what happens next: pause
//! for an explicit promotion, promote immediately, or shut down.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::error::WalError;
use crate::fsutil::fsync_dir;
use crate::lsn::Lsn;
use crate::record::WalRecord;
use crate::timeline::TimelineId;

/// Resource-manager id for point-in-time recovery records.
pub const PITR_RMID: u8 = 6;

/// Info tag for a named restore point.
pub const RESTORE_POINT_INFO: u8 = 1;

/// Info tag for the end-of-recovery record.
pub const END_OF_RECOVERY_INFO: u8 = 2;

/// Where redo should stop.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum RecoveryTarget {
    /// Replay to the end of the available WAL.
    #[default]
    None,
    /// Stop at a log sequence number.
    Lsn(Lsn),
    /// Stop at a transaction commit.
    Xid(u32),
    /// Stop at the first commit at or after this time.
    Time(SystemTime),
    /// Stop at a named restore point.
    Name(String),
}

/// What to do when the target is reached.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RecoveryTargetAction {
    /// Wait until `promote()` is called.
    Pause,
    /// Switch timeline and finish recovery.
    #[default]
    Promote,
    /// Exit cleanly without promoting.
    Shutdown,
}

/// Parsed recovery-target settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryTargetConfig {
    /// The target itself.
    pub target: RecoveryTarget,
    /// Whether a record exactly at the target is included.
    pub inclusive: bool,
    /// Action taken after reaching the target.
    pub action: RecoveryTargetAction,
    /// Timeline to switch to on promotion.
    pub target_timeline: Option<TimelineId>,
}

impl Default for RecoveryTargetConfig {
    fn default() -> Self {
        Self::none()
    }
}

impl RecoveryTargetConfig {
    /// A configuration that replays to the end of WAL and promotes.
    pub fn none() -> Self {
        Self {
            target: RecoveryTarget::None,
            inclusive: true,
            action: RecoveryTargetAction::Promote,
            target_timeline: None,
        }
    }

    /// Parses PostgreSQL-style `recovery_target*` settings.
    ///
    /// Recognised keys are `recovery_target_lsn`, `recovery_target_xid`,
    /// `recovery_target_time`, `recovery_target_name`,
    /// `recovery_target_inclusive`, `recovery_target_action` and
    /// `recovery_target_timeline`.  Time values accept Unix seconds or
    /// `@<unix-seconds>`.
    pub fn from_settings(settings: &BTreeMap<String, String>) -> Result<Self, WalError> {
        let mut target: Option<RecoveryTarget> = None;
        let mut inclusive = true;
        let mut action = RecoveryTargetAction::Promote;
        let mut target_timeline = None;
        for (key, value) in settings {
            match key.as_str() {
                "recovery_target_lsn" => {
                    set_target(&mut target, RecoveryTarget::Lsn(parse_lsn(value)?))?
                }
                "recovery_target_xid" => {
                    let xid = value.parse::<u32>().map_err(|_| {
                        WalError::InvalidConfig(format!("invalid recovery_target_xid {value:?}"))
                    })?;
                    set_target(&mut target, RecoveryTarget::Xid(xid))?
                }
                "recovery_target_time" => {
                    set_target(&mut target, RecoveryTarget::Time(parse_time(value)?))?
                }
                "recovery_target_name" => {
                    set_target(&mut target, RecoveryTarget::Name(value.clone()))?
                }
                "recovery_target_inclusive" => inclusive = parse_bool(value)?,
                "recovery_target_action" => action = parse_action(value)?,
                "recovery_target_timeline" => {
                    target_timeline = parse_timeline(value)?;
                }
                _ => {}
            }
        }
        Ok(Self {
            target: target.unwrap_or(RecoveryTarget::None),
            inclusive,
            action,
            target_timeline,
        })
    }
}

fn set_target(slot: &mut Option<RecoveryTarget>, value: RecoveryTarget) -> Result<(), WalError> {
    if slot.replace(value).is_some() {
        return Err(WalError::InvalidConfig(
            "only one recovery target may be configured".to_string(),
        ));
    }
    Ok(())
}

fn parse_lsn(text: &str) -> Result<Lsn, WalError> {
    let (high, low) = text
        .split_once('/')
        .ok_or_else(|| WalError::InvalidConfig(format!("invalid LSN {text:?}; expected X/Y")))?;
    let high = u64::from_str_radix(high, 16)
        .map_err(|_| WalError::InvalidConfig(format!("invalid LSN {text:?}")))?;
    let low = u64::from_str_radix(low, 16)
        .map_err(|_| WalError::InvalidConfig(format!("invalid LSN {text:?}")))?;
    if high > u64::from(u32::MAX) || low > u64::from(u32::MAX) {
        return Err(WalError::InvalidConfig(format!(
            "LSN {text:?} is out of range"
        )));
    }
    Ok(Lsn::new((high << 32) | low))
}

fn parse_time(text: &str) -> Result<SystemTime, WalError> {
    let seconds = text.strip_prefix('@').unwrap_or(text);
    let seconds = seconds.parse::<u64>().map_err(|_| {
        WalError::InvalidConfig(format!(
            "invalid recovery_target_time {text:?}; expected Unix seconds or @seconds"
        ))
    })?;
    Ok(UNIX_EPOCH + Duration::from_secs(seconds))
}

fn parse_bool(text: &str) -> Result<bool, WalError> {
    match text.to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Ok(true),
        "off" | "false" | "no" | "0" => Ok(false),
        _ => Err(WalError::InvalidConfig(format!("invalid boolean {text:?}"))),
    }
}

fn parse_action(text: &str) -> Result<RecoveryTargetAction, WalError> {
    match text.to_ascii_lowercase().as_str() {
        "pause" => Ok(RecoveryTargetAction::Pause),
        "promote" => Ok(RecoveryTargetAction::Promote),
        "shutdown" => Ok(RecoveryTargetAction::Shutdown),
        _ => Err(WalError::InvalidConfig(format!(
            "invalid recovery_target_action {text:?}"
        ))),
    }
}

fn parse_timeline(text: &str) -> Result<Option<TimelineId>, WalError> {
    match text.to_ascii_lowercase().as_str() {
        "latest" | "current" => Ok(None),
        _ => {
            let timeline = text.parse::<u32>().map_err(|_| {
                WalError::InvalidConfig(format!("invalid recovery_target_timeline {text:?}"))
            })?;
            Ok(Some(TimelineId::new(timeline)))
        }
    }
}

/// A signal file that tells the server to enter recovery or standby mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoverySignal {
    /// `recovery.signal`: perform archive recovery.
    Recovery,
    /// `standby.signal`: enter standby mode.
    Standby,
}

impl RecoverySignal {
    /// The signal file name.
    pub const fn file_name(self) -> &'static str {
        match self {
            Self::Recovery => "recovery.signal",
            Self::Standby => "standby.signal",
        }
    }

    /// The signal file path under `dir`.
    pub fn path(self, dir: impl AsRef<Path>) -> PathBuf {
        dir.as_ref().join(self.file_name())
    }

    /// Whether the signal file exists.
    pub fn exists(self, dir: impl AsRef<Path>) -> bool {
        self.path(dir).exists()
    }

    /// Detects a signal file, rejecting the ambiguous both-present state.
    pub fn detect(dir: impl AsRef<Path>) -> Result<Option<Self>, WalError> {
        let dir = dir.as_ref();
        let recovery = Self::Recovery.exists(dir);
        let standby = Self::Standby.exists(dir);
        match (recovery, standby) {
            (true, true) => Err(WalError::InvalidConfig(
                "both recovery.signal and standby.signal are present".to_string(),
            )),
            (true, false) => Ok(Some(Self::Recovery)),
            (false, true) => Ok(Some(Self::Standby)),
            (false, false) => Ok(None),
        }
    }

    /// Creates the signal file, syncing it and the directory.
    pub fn create(self, dir: impl AsRef<Path>) -> Result<PathBuf, WalError> {
        let dir = dir.as_ref();
        fs::create_dir_all(dir)?;
        let path = self.path(dir);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => {
                file.sync_all()?;
                fsync_dir(dir)?;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(WalError::Io(err)),
        }
        Ok(path)
    }

    /// Removes the signal file, syncing the directory when it existed.
    pub fn remove(self, dir: impl AsRef<Path>) -> Result<bool, WalError> {
        let dir = dir.as_ref();
        match fs::remove_file(self.path(dir)) {
            Ok(()) => {
                fsync_dir(dir)?;
                Ok(true)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(WalError::Io(err)),
        }
    }
}

#[derive(Debug, Default)]
struct PauseState {
    paused: bool,
    promoted: bool,
}

/// A condition variable used by the pause action.
#[derive(Debug, Default)]
pub struct RecoveryPause {
    state: Mutex<PauseState>,
    condvar: Condvar,
}

impl RecoveryPause {
    /// Creates a pause gate.
    pub fn new() -> Self {
        Self::default()
    }

    /// Blocks until [`RecoveryPause::promote`] is called.
    ///
    /// A promotion that happened before the pause is not forgotten.
    pub fn pause(&self) {
        let mut state = lock_pause(&self.state);
        state.paused = true;
        while !state.promoted {
            state = self
                .condvar
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        state.paused = false;
    }

    /// Releases a paused recovery.
    pub fn promote(&self) {
        let mut state = lock_pause(&self.state);
        state.promoted = true;
        self.condvar.notify_all();
    }

    /// Whether a thread is currently waiting.
    pub fn is_paused(&self) -> bool {
        lock_pause(&self.state).paused
    }

    /// Whether promotion has been requested.
    pub fn is_promoted(&self) -> bool {
        lock_pause(&self.state).promoted
    }
}

fn lock_pause(state: &Mutex<PauseState>) -> MutexGuard<'_, PauseState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A shared pause gate.
pub type SharedRecoveryPause = Arc<RecoveryPause>;

/// A `pg_create_restore_point`-style named WAL record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestorePointRecord {
    /// Restore-point name.
    pub name: String,
}

impl RestorePointRecord {
    /// Encodes `len (u16) || name`.
    pub fn encode(&self) -> Result<Vec<u8>, WalError> {
        let bytes = self.name.as_bytes();
        let len = u16::try_from(bytes.len())
            .map_err(|_| WalError::InvalidConfig("restore point name is too long".to_string()))?;
        let mut out = Vec::with_capacity(2 + bytes.len());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(bytes);
        Ok(out)
    }

    /// Decodes a restore-point payload.
    pub fn decode(payload: &[u8]) -> Result<Self, WalError> {
        if payload.len() < 2 {
            return Err(WalError::corrupt("restore point payload is truncated"));
        }
        let len = u16::from_le_bytes([payload[0], payload[1]]) as usize;
        if payload.len() != 2 + len {
            return Err(WalError::corrupt("restore point length mismatch"));
        }
        let name = String::from_utf8(payload[2..].to_vec())
            .map_err(|_| WalError::corrupt("restore point name is not valid UTF-8"))?;
        Ok(Self { name })
    }

    /// Converts this payload into a WAL record.
    pub fn to_record(&self, prev: Lsn) -> Result<WalRecord, WalError> {
        Ok(WalRecord::new(
            prev,
            0,
            PITR_RMID,
            RESTORE_POINT_INFO,
            self.encode()?,
        ))
    }

    /// Decodes a restore-point WAL record.
    pub fn from_record(record: &WalRecord) -> Result<Self, WalError> {
        if record.rmid != PITR_RMID || record.info != RESTORE_POINT_INFO {
            return Err(WalError::corrupt(format!(
                "record rmid={} info={} is not a restore point",
                record.rmid, record.info
            )));
        }
        Self::decode(&record.payload)
    }
}

/// The end-of-recovery WAL record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndOfRecoveryRecord {
    /// Timeline chosen by promotion.
    pub timeline: TimelineId,
    /// LSN at which recovery ended.
    pub end_lsn: Lsn,
}

impl EndOfRecoveryRecord {
    /// Encodes `timeline (u32) || end_lsn (u64)`.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(12);
        out.extend_from_slice(&self.timeline.as_u32().to_le_bytes());
        out.extend_from_slice(&self.end_lsn.as_u64().to_le_bytes());
        out
    }

    /// Decodes an end-of-recovery payload.
    pub fn decode(payload: &[u8]) -> Result<Self, WalError> {
        if payload.len() != 12 {
            return Err(WalError::corrupt(format!(
                "end-of-recovery payload is {} bytes, expected 12",
                payload.len()
            )));
        }
        Ok(Self {
            timeline: TimelineId::new(u32::from_le_bytes(
                payload[0..4].try_into().expect("four-byte slice"),
            )),
            end_lsn: Lsn::new(u64::from_le_bytes(
                payload[4..12].try_into().expect("eight-byte slice"),
            )),
        })
    }

    /// Converts this payload into a WAL record.
    pub fn to_record(&self, prev: Lsn) -> WalRecord {
        WalRecord::new(prev, 0, PITR_RMID, END_OF_RECOVERY_INFO, self.encode())
    }

    /// Decodes an end-of-recovery WAL record.
    pub fn from_record(record: &WalRecord) -> Result<Self, WalError> {
        if record.rmid != PITR_RMID || record.info != END_OF_RECOVERY_INFO {
            return Err(WalError::corrupt(format!(
                "record rmid={} info={} is not an end-of-recovery record",
                record.rmid, record.info
            )));
        }
        Self::decode(&record.payload)
    }
}

/// What happened when recovery finished.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoveryFinish {
    /// A new timeline was chosen and the end-of-recovery record was written.
    Promoted {
        /// New timeline.
        timeline: TimelineId,
        /// LSN of the end-of-recovery record.
        end_record_lsn: Lsn,
    },
    /// The shutdown action completed without promoting.
    Shutdown {
        /// LSN where recovery stopped.
        stop_lsn: Lsn,
    },
}

/// Result of replaying toward a recovery target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryOutcome {
    /// Whether the target was reached before the end of WAL.
    pub reached: bool,
    /// LSN where replay stopped.
    pub stop_lsn: Lsn,
    /// Action requested at the target.
    pub action: RecoveryTargetAction,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, UNIX_EPOCH};

    use super::{
        EndOfRecoveryRecord, RecoveryPause, RecoverySignal, RecoveryTarget, RecoveryTargetAction,
        RecoveryTargetConfig, RestorePointRecord,
    };
    use crate::lsn::Lsn;
    use crate::test_support::TempDir;
    use crate::timeline::TimelineId;

    fn settings(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    #[test]
    fn parses_lsn_target() {
        let config =
            RecoveryTargetConfig::from_settings(&settings(&[("recovery_target_lsn", "1/16B6C50")]))
                .unwrap();
        assert_eq!(
            config.target,
            RecoveryTarget::Lsn(Lsn::new((1u64 << 32) | 0x16B6C50))
        );
    }

    #[test]
    fn parses_xid_and_name_targets() {
        let config =
            RecoveryTargetConfig::from_settings(&settings(&[("recovery_target_xid", "1234")]))
                .unwrap();
        assert_eq!(config.target, RecoveryTarget::Xid(1234));
        let config = RecoveryTargetConfig::from_settings(&settings(&[(
            "recovery_target_name",
            "before-upgrade",
        )]))
        .unwrap();
        assert_eq!(
            config.target,
            RecoveryTarget::Name("before-upgrade".to_string())
        );
    }

    #[test]
    fn parses_time_target() {
        let config = RecoveryTargetConfig::from_settings(&settings(&[(
            "recovery_target_time",
            "@1700000000",
        )]))
        .unwrap();
        assert_eq!(
            config.target,
            RecoveryTarget::Time(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        );
        let config =
            RecoveryTargetConfig::from_settings(&settings(&[("recovery_target_time", "10")]))
                .unwrap();
        assert_eq!(
            config.target,
            RecoveryTarget::Time(UNIX_EPOCH + Duration::from_secs(10))
        );
    }

    #[test]
    fn parses_inclusive_action_and_timeline() {
        let config = RecoveryTargetConfig::from_settings(&settings(&[
            ("recovery_target_lsn", "0/10"),
            ("recovery_target_inclusive", "off"),
            ("recovery_target_action", "pause"),
            ("recovery_target_timeline", "2"),
        ]))
        .unwrap();
        assert!(!config.inclusive);
        assert_eq!(config.action, RecoveryTargetAction::Pause);
        assert_eq!(config.target_timeline, Some(TimelineId::new(2)));
    }

    #[test]
    fn rejects_multiple_or_invalid_targets() {
        assert!(
            RecoveryTargetConfig::from_settings(&settings(&[
                ("recovery_target_lsn", "0/10"),
                ("recovery_target_xid", "5"),
            ]))
            .is_err()
        );
        assert!(
            RecoveryTargetConfig::from_settings(&settings(&[("recovery_target_lsn", "nope")]))
                .is_err()
        );
        assert!(
            RecoveryTargetConfig::from_settings(&settings(&[(
                "recovery_target_action",
                "explode",
            )]))
            .is_err()
        );
    }

    #[test]
    fn detects_signal_files() {
        let dir = TempDir::new("pitr_signals");
        assert_eq!(RecoverySignal::detect(dir.path()).unwrap(), None);
        RecoverySignal::Recovery.create(dir.path()).unwrap();
        assert_eq!(
            RecoverySignal::detect(dir.path()).unwrap(),
            Some(RecoverySignal::Recovery)
        );
        assert!(RecoverySignal::Recovery.exists(dir.path()));
        assert!(RecoverySignal::Recovery.remove(dir.path()).unwrap());
        assert!(!RecoverySignal::Recovery.remove(dir.path()).unwrap());
        RecoverySignal::Standby.create(dir.path()).unwrap();
        assert_eq!(
            RecoverySignal::detect(dir.path()).unwrap(),
            Some(RecoverySignal::Standby)
        );
        RecoverySignal::Recovery.create(dir.path()).unwrap();
        assert!(RecoverySignal::detect(dir.path()).is_err());
        assert_eq!(RecoverySignal::Recovery.file_name(), "recovery.signal");
    }

    #[test]
    fn pause_waits_for_promote() {
        let pause = Arc::new(RecoveryPause::new());
        let waiter = Arc::clone(&pause);
        let handle = thread::spawn(move || waiter.pause());
        while !pause.is_paused() {
            thread::yield_now();
        }
        assert!(!pause.is_promoted());
        pause.promote();
        handle.join().unwrap();
        assert!(!pause.is_paused());
        assert!(pause.is_promoted());
    }

    #[test]
    fn early_promotion_is_remembered() {
        let pause = RecoveryPause::new();
        pause.promote();
        pause.pause();
        assert!(!pause.is_paused());
    }

    #[test]
    fn restore_point_and_end_of_recovery_records_roundtrip() {
        let point = RestorePointRecord {
            name: "before-upgrade".to_string(),
        };
        let record = point.to_record(Lsn::new(3)).unwrap();
        assert_eq!(RestorePointRecord::from_record(&record).unwrap(), point);
        assert!(
            RestorePointRecord::decode(&[5, 0, b'a'])
                .unwrap_err()
                .is_corrupt()
        );

        let end = EndOfRecoveryRecord {
            timeline: TimelineId::new(2),
            end_lsn: Lsn::new(0x1_0000),
        };
        let record = end.to_record(Lsn::new(4));
        assert_eq!(EndOfRecoveryRecord::from_record(&record).unwrap(), end);
        assert!(
            EndOfRecoveryRecord::decode(&[0; 11])
                .unwrap_err()
                .is_corrupt()
        );
    }
}
