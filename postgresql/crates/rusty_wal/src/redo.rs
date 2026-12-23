//! Redo framework.
//!
//! Each subsystem that writes WAL implements [`ResourceManager`]: it declares
//! an `rmid` and knows how to replay its own records.  [`RecoveryManager`]
//! dispatches records from a [`crate::reader::WalReader`] to those resources
//! starting at a checkpoint's redo LSN.
//!
//! Redo must be idempotent: after a crash PostgreSQL may replay a record that
//! was already applied before the checkpoint, so applying it twice must leave
//! the same state.  `RecoveryManager` also suppresses duplicates within one
//! run by remembering the last applied LSN.
//!
//! [`PageImageResourceManager`] is a small resource manager used by tests: it
//! stores full page images and optionally hands each one to a callback,
//! standing in for a buffer manager that would write the page to disk.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::commit_ts::{CommitTimestampRecord, CommitTimestampStore, XACT_COMMIT};
use crate::error::WalError;
use crate::lsn::Lsn;
use crate::pitr::{
    EndOfRecoveryRecord, RecoveryFinish, RecoveryOutcome, RecoveryPause, RecoveryTarget,
    RecoveryTargetAction, RecoveryTargetConfig, RestorePointRecord, SharedRecoveryPause,
};
use crate::reader::WalReader;
use crate::record::WalRecord;
use crate::timeline::TimelineId;
use crate::two_phase::{XACT_COMMIT_PREPARED, XACT_RMID};
use crate::writer::WalWriter;

/// A subsystem that can replay its own WAL records.
pub trait ResourceManager {
    /// The resource-manager id stored in this manager's records.
    fn rmid(&self) -> u8;

    /// Replays one record.
    ///
    /// Implementations must be idempotent: replaying the same record twice
    /// must produce the same state as replaying it once.
    fn redo(&mut self, record: &WalRecord) -> Result<(), WalError>;
}

/// Replays WAL records from a checkpoint LSN into registered resources.
pub struct RecoveryManager {
    resources: BTreeMap<u8, Box<dyn ResourceManager>>,
    redo_lsn: Lsn,
    last_applied: Option<Lsn>,
    end_lsn: Lsn,
    applied: u64,
    skipped: u64,
    target: RecoveryTarget,
    target_inclusive: bool,
    target_action: RecoveryTargetAction,
    target_timeline: Option<TimelineId>,
    current_timeline: TimelineId,
    commit_store: Option<CommitTimestampStore>,
    pause: SharedRecoveryPause,
}

impl RecoveryManager {
    /// Creates a manager that starts replaying at `redo_lsn`.
    pub fn new(redo_lsn: Lsn) -> Self {
        Self {
            resources: BTreeMap::new(),
            redo_lsn,
            last_applied: None,
            end_lsn: redo_lsn,
            applied: 0,
            skipped: 0,
            target: RecoveryTarget::None,
            target_inclusive: true,
            target_action: RecoveryTargetAction::Promote,
            target_timeline: None,
            current_timeline: TimelineId::FIRST,
            commit_store: None,
            pause: Arc::new(RecoveryPause::new()),
        }
    }

    /// Registers a resource manager, replacing any with the same `rmid`.
    pub fn register<R: ResourceManager + 'static>(&mut self, resource: R) {
        self.resources.insert(resource.rmid(), Box::new(resource));
    }

    /// The LSN redo starts from.
    pub fn redo_lsn(&self) -> Lsn {
        self.redo_lsn
    }

    /// The end-of-recovery LSN: just past the last replayed record.
    pub fn end_lsn(&self) -> Lsn {
        self.end_lsn
    }

    /// Number of records applied in this run.
    pub fn applied(&self) -> u64 {
        self.applied
    }

    /// Number of records skipped as already applied.
    pub fn skipped(&self) -> u64 {
        self.skipped
    }

    /// Replays every record at or after the redo LSN and returns the
    /// end-of-recovery LSN.
    pub fn recover(&mut self, reader: &mut WalReader) -> Result<Lsn, WalError> {
        while let Some(record) = reader.next_record()? {
            if record.lsn < self.redo_lsn {
                continue;
            }
            self.apply(&record)?;
            self.end_lsn = record.lsn + record.total_len() as u64;
        }
        Ok(self.end_lsn)
    }

    /// Installs a recovery target and its action.
    pub fn set_recovery_target(&mut self, config: RecoveryTargetConfig) {
        self.target = config.target;
        self.target_inclusive = config.inclusive;
        self.target_action = config.action;
        self.target_timeline = config.target_timeline;
    }

    /// The installed recovery target.
    pub fn recovery_target(&self) -> &RecoveryTarget {
        &self.target
    }

    /// Timeline requested by the target configuration.
    pub fn target_timeline(&self) -> Option<TimelineId> {
        self.target_timeline
    }

    /// Timeline the manager will promote to.
    pub fn current_timeline(&self) -> TimelineId {
        self.current_timeline
    }

    /// Sets the timeline the manager starts on.
    pub fn set_current_timeline(&mut self, timeline: TimelineId) {
        self.current_timeline = timeline;
    }

    /// Makes a commit-timestamp store available to time targets.
    pub fn set_commit_timestamp_store(&mut self, store: CommitTimestampStore) {
        self.commit_store = Some(store);
    }

    /// A handle that can promote a paused recovery from another thread.
    pub fn pause_handle(&self) -> SharedRecoveryPause {
        Arc::clone(&self.pause)
    }

    /// Replays until the configured target and reports where it stopped.
    ///
    /// Records after the target are not read.  An inclusive target applies the
    /// matching record; an exclusive target stops before it.  LSN targets are
    /// compared with each record's starting LSN.
    pub fn recover_to_target(
        &mut self,
        reader: &mut WalReader,
    ) -> Result<RecoveryOutcome, WalError> {
        let mut reached = false;
        let mut stop_lsn = self.end_lsn;
        while let Some(record) = reader.next_record()? {
            if record.lsn < self.redo_lsn {
                continue;
            }
            if self.record_matches_target(&record)? {
                reached = true;
                if self.target_inclusive {
                    self.apply(&record)?;
                    stop_lsn = record.lsn + record.total_len() as u64;
                    self.end_lsn = stop_lsn;
                } else {
                    stop_lsn = record.lsn;
                }
                break;
            }
            self.apply(&record)?;
            self.end_lsn = record.lsn + record.total_len() as u64;
            stop_lsn = self.end_lsn;
        }
        if !reached {
            stop_lsn = self.end_lsn;
        }
        Ok(RecoveryOutcome {
            reached,
            stop_lsn,
            action: self.target_action,
        })
    }

    fn record_matches_target(&self, record: &WalRecord) -> Result<bool, WalError> {
        match &self.target {
            RecoveryTarget::None => Ok(false),
            RecoveryTarget::Lsn(target) => Ok(record.lsn >= *target),
            RecoveryTarget::Xid(target) => Ok(record.xid == *target && is_commit_record(record)),
            RecoveryTarget::Time(target) => {
                if !is_commit_record(record) {
                    return Ok(false);
                }
                let Some(timestamp) = self.commit_timestamp_for(record)? else {
                    return Ok(false);
                };
                let committed = system_time_from_micros(timestamp)?;
                Ok(committed >= *target)
            }
            RecoveryTarget::Name(target) => match RestorePointRecord::from_record(record) {
                Ok(point) => Ok(point.name == *target),
                Err(_) => Ok(false),
            },
        }
    }

    fn commit_timestamp_for(&self, record: &WalRecord) -> Result<Option<i64>, WalError> {
        if let Some(store) = &self.commit_store
            && let Some(timestamp) = store.get(record.xid)?
        {
            return Ok(Some(timestamp));
        }
        if record.info == XACT_COMMIT {
            return Ok(CommitTimestampRecord::from_record(record)
                .ok()
                .map(|commit| commit.timestamp));
        }
        Ok(None)
    }

    /// Switches to the target timeline and writes the end-of-recovery record.
    pub fn promote(&mut self, writer: &mut WalWriter) -> Result<Lsn, WalError> {
        let timeline = self
            .target_timeline
            .unwrap_or_else(|| TimelineId::new(self.current_timeline.as_u32().saturating_add(1)));
        let record = EndOfRecoveryRecord {
            timeline,
            end_lsn: writer.write_lsn(),
        }
        .to_record(writer.prev_lsn());
        let lsn = writer.append_record(&record)?;
        writer.flush()?;
        self.current_timeline = timeline;
        self.target_timeline = Some(timeline);
        self.end_lsn = writer.write_lsn();
        Ok(lsn)
    }

    /// Performs the action requested by `outcome`.
    ///
    /// `Pause` blocks until [`RecoveryManager::pause_handle`] is promoted.
    pub fn finish(
        &mut self,
        outcome: &RecoveryOutcome,
        writer: &mut WalWriter,
    ) -> Result<RecoveryFinish, WalError> {
        match outcome.action {
            RecoveryTargetAction::Promote => {
                let end_record_lsn = self.promote(writer)?;
                Ok(RecoveryFinish::Promoted {
                    timeline: self.current_timeline,
                    end_record_lsn,
                })
            }
            RecoveryTargetAction::Pause => {
                self.pause.pause();
                let end_record_lsn = self.promote(writer)?;
                Ok(RecoveryFinish::Promoted {
                    timeline: self.current_timeline,
                    end_record_lsn,
                })
            }
            RecoveryTargetAction::Shutdown => Ok(RecoveryFinish::Shutdown {
                stop_lsn: outcome.stop_lsn,
            }),
        }
    }

    /// Applies one record, skipping it if it is not newer than the last one.
    pub fn apply(&mut self, record: &WalRecord) -> Result<(), WalError> {
        if let Some(last) = self.last_applied
            && record.lsn <= last
        {
            self.skipped += 1;
            return Ok(());
        }
        let Some(resource) = self.resources.get_mut(&record.rmid) else {
            return Err(WalError::UnknownResourceManager(record.rmid));
        };
        resource.redo(record)?;
        self.last_applied = Some(record.lsn);
        self.applied += 1;
        Ok(())
    }
}

fn is_commit_record(record: &WalRecord) -> bool {
    record.rmid == XACT_RMID && matches!(record.info, XACT_COMMIT | XACT_COMMIT_PREPARED)
}

fn system_time_from_micros(micros: i64) -> Result<SystemTime, WalError> {
    if micros >= 0 {
        UNIX_EPOCH
            .checked_add(Duration::from_micros(micros as u64))
            .ok_or_else(|| WalError::InvalidConfig("commit timestamp is out of range".to_string()))
    } else {
        UNIX_EPOCH
            .checked_sub(Duration::from_micros(micros.unsigned_abs()))
            .ok_or_else(|| WalError::InvalidConfig("commit timestamp is out of range".to_string()))
    }
}

/// Resource-manager id used by [`PageImageResourceManager`].
pub const PAGE_IMAGE_RMID: u8 = 1;

/// A full page image keyed by block number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageImage {
    /// Block (page) number the image belongs to.
    pub block: u32,
    /// Raw page contents.
    pub page: Vec<u8>,
}

impl PageImage {
    /// Encodes the image as `block (u32 LE) || page bytes`.
    pub fn encode(&self) -> Vec<u8> {
        let mut payload = Vec::with_capacity(4 + self.page.len());
        payload.extend_from_slice(&self.block.to_le_bytes());
        payload.extend_from_slice(&self.page);
        payload
    }

    /// Decodes a payload produced by [`PageImage::encode`].
    pub fn decode(payload: &[u8]) -> Result<Self, WalError> {
        if payload.len() < 4 {
            return Err(WalError::corrupt(
                "page image payload is shorter than 4 bytes",
            ));
        }
        let block = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
        Ok(Self {
            block,
            page: payload[4..].to_vec(),
        })
    }
}

/// A callback invoked with `(block number, page bytes)` for every applied
/// page image.
pub type PageImageCallback = Box<dyn FnMut(u32, &[u8])>;

/// A resource manager that applies full page images.
///
/// It keeps the latest image per block and, when a callback is configured,
/// invokes it for every redo (even a repeated one) so tests can observe what a
/// real buffer manager would write.
#[derive(Default)]
pub struct PageImageResourceManager {
    pages: BTreeMap<u32, Vec<u8>>,
    callback: Option<PageImageCallback>,
    redos: u64,
}

impl PageImageResourceManager {
    /// Creates a manager without a callback.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a manager that calls `callback` for every applied image.
    pub fn with_callback(callback: PageImageCallback) -> Self {
        Self {
            callback: Some(callback),
            ..Self::default()
        }
    }

    /// The latest image stored for `block`.
    pub fn page(&self, block: u32) -> Option<&[u8]> {
        self.pages.get(&block).map(Vec::as_slice)
    }

    /// Number of distinct blocks with an image.
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Number of redo calls applied.
    pub fn redos(&self) -> u64 {
        self.redos
    }
}

impl ResourceManager for PageImageResourceManager {
    fn rmid(&self) -> u8 {
        PAGE_IMAGE_RMID
    }

    fn redo(&mut self, record: &WalRecord) -> Result<(), WalError> {
        let image = PageImage::decode(&record.payload)?;
        if let Some(callback) = self.callback.as_mut() {
            callback(image.block, &image.page);
        }
        self.pages.insert(image.block, image.page);
        self.redos += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::thread;
    use std::time::{Duration, UNIX_EPOCH};

    use super::{
        PAGE_IMAGE_RMID, PageImage, PageImageResourceManager, RecoveryManager, ResourceManager,
    };
    use crate::commit_ts::{CommitTimestampRecord, CommitTimestampStore};
    use crate::error::WalError;
    use crate::lsn::Lsn;
    use crate::pitr::{
        PITR_RMID, RecoveryFinish, RecoveryOutcome, RecoveryTarget, RecoveryTargetAction,
        RecoveryTargetConfig, RestorePointRecord,
    };
    use crate::reader::WalReader;
    use crate::record::WalRecord;
    use crate::test_support::TempDir;
    use crate::timeline::TimelineId;
    use crate::two_phase::XACT_RMID;
    use crate::writer::{WalConfig, WalWriter};

    fn image_record(lsn: u64, block: u32, page: &[u8]) -> WalRecord {
        WalRecord::new(
            Lsn::ZERO,
            1,
            PAGE_IMAGE_RMID,
            0,
            PageImage {
                block,
                page: page.to_vec(),
            }
            .encode(),
        )
        .with_lsn(Lsn::new(lsn))
    }

    fn write_records(dir: &TempDir) -> (Lsn, Lsn, Lsn, Lsn) {
        let mut writer = WalWriter::create(dir.path(), WalConfig::new(1024)).unwrap();
        let first = writer
            .append(
                1,
                PAGE_IMAGE_RMID,
                0,
                &PageImage {
                    block: 1,
                    page: vec![1; 32],
                }
                .encode(),
            )
            .unwrap();
        let second = writer
            .append(
                1,
                PAGE_IMAGE_RMID,
                0,
                &PageImage {
                    block: 2,
                    page: vec![2; 32],
                }
                .encode(),
            )
            .unwrap();
        let third = writer
            .append(
                1,
                PAGE_IMAGE_RMID,
                0,
                &PageImage {
                    block: 3,
                    page: vec![3; 32],
                }
                .encode(),
            )
            .unwrap();
        writer.flush().unwrap();
        let end = writer.write_lsn();
        drop(writer);
        (first, second, third, end)
    }

    #[test]
    fn page_image_payload_roundtrip() {
        let image = PageImage {
            block: 7,
            page: vec![0xAB; 64],
        };
        let encoded = image.encode();
        assert_eq!(PageImage::decode(&encoded).unwrap(), image);
        assert!(PageImage::decode(&[1, 2, 3]).unwrap_err().is_corrupt());
    }

    #[test]
    fn page_image_manager_writes_through_callback() {
        let seen = Rc::new(RefCell::new(Vec::<(u32, Vec<u8>)>::new()));
        let sink = Rc::clone(&seen);
        let mut manager = PageImageResourceManager::with_callback(Box::new(move |block, page| {
            sink.borrow_mut().push((block, page.to_vec()))
        }));
        let record = image_record(10, 4, &[9u8; 16]);
        manager.redo(&record).unwrap();
        manager.redo(&record).unwrap();
        assert_eq!(manager.page(4), Some(&[9u8; 16][..]));
        assert_eq!(manager.page_count(), 1);
        assert_eq!(manager.redos(), 2);
        let seen = seen.borrow();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0], (4, vec![9u8; 16]));
        assert_eq!(seen[0], seen[1]);
    }

    #[test]
    fn recovery_replays_from_checkpoint_lsn() {
        let dir = TempDir::new("redo_from_checkpoint");
        let (_, second, _, end) = write_records(&dir);
        let seen = Rc::new(RefCell::new(Vec::<u32>::new()));
        let sink = Rc::clone(&seen);
        let manager = PageImageResourceManager::with_callback(Box::new(move |block, _| {
            sink.borrow_mut().push(block);
        }));
        let mut recovery = RecoveryManager::new(second);
        recovery.register(manager);
        let mut reader = WalReader::open(dir.path(), TimelineId::FIRST, 1024, Lsn::ZERO).unwrap();
        assert_eq!(recovery.recover(&mut reader).unwrap(), end);
        assert_eq!(recovery.applied(), 2);
        assert_eq!(recovery.end_lsn(), end);
        assert_eq!(*seen.borrow(), [2, 3]);
    }

    #[test]
    fn recovery_is_idempotent_when_replayed_twice() {
        let dir = TempDir::new("redo_idempotent");
        let (_, second, _, end) = write_records(&dir);
        let writes = Rc::new(RefCell::new(0u32));
        let sink = Rc::clone(&writes);
        let manager = PageImageResourceManager::with_callback(Box::new(move |_, _| {
            *sink.borrow_mut() += 1;
        }));
        let mut recovery = RecoveryManager::new(second);
        recovery.register(manager);
        let mut reader = WalReader::open(dir.path(), TimelineId::FIRST, 1024, Lsn::ZERO).unwrap();
        assert_eq!(recovery.recover(&mut reader).unwrap(), end);
        assert_eq!(*writes.borrow(), 2);

        let mut reader = WalReader::open(dir.path(), TimelineId::FIRST, 1024, Lsn::ZERO).unwrap();
        assert_eq!(recovery.recover(&mut reader).unwrap(), end);
        assert_eq!(*writes.borrow(), 2, "second pass must not reapply records");
        assert_eq!(recovery.applied(), 2);
        assert_eq!(recovery.skipped(), 2);
    }

    #[test]
    fn recovery_without_records_reports_redo_lsn() {
        let dir = TempDir::new("redo_empty");
        let mut writer = WalWriter::create(dir.path(), WalConfig::new(1024)).unwrap();
        writer.append(1, 1, 0, b"not for us").unwrap();
        writer.flush().unwrap();
        let end = writer.write_lsn();
        drop(writer);

        let mut recovery = RecoveryManager::new(end);
        let mut reader = WalReader::open(dir.path(), TimelineId::FIRST, 1024, Lsn::ZERO).unwrap();
        assert_eq!(recovery.recover(&mut reader).unwrap(), end);
        assert_eq!(recovery.applied(), 0);
    }

    #[test]
    fn unknown_resource_manager_is_reported() {
        let mut recovery = RecoveryManager::new(Lsn::ZERO);
        let record = image_record(1, 1, &[0u8; 8]);
        let err = recovery.apply(&record).unwrap_err();
        assert!(matches!(err, WalError::UnknownResourceManager(1)), "{err}");
    }

    struct NoopRm(u8);

    impl ResourceManager for NoopRm {
        fn rmid(&self) -> u8 {
            self.0
        }

        fn redo(&mut self, _record: &WalRecord) -> Result<(), WalError> {
            Ok(())
        }
    }

    fn target_recovery(redo_lsn: Lsn) -> RecoveryManager {
        let mut recovery = RecoveryManager::new(redo_lsn);
        recovery.register(NoopRm(XACT_RMID));
        recovery.register(NoopRm(PITR_RMID));
        recovery
    }

    fn append_log_records(dir: &TempDir, records: &[WalRecord]) -> (Vec<Lsn>, Lsn) {
        let mut writer = WalWriter::create(dir.path(), WalConfig::new(1024)).unwrap();
        let starts = records
            .iter()
            .map(|record| writer.append_record(record).unwrap())
            .collect();
        writer.flush().unwrap();
        let end = writer.write_lsn();
        drop(writer);
        (starts, end)
    }

    #[test]
    fn lsn_target_is_inclusive() {
        let dir = TempDir::new("pitr_lsn_inclusive");
        let records = [
            WalRecord::new(Lsn::ZERO, 1, XACT_RMID, 0, b"a".to_vec()),
            WalRecord::new(Lsn::ZERO, 1, XACT_RMID, 0, b"b".to_vec()),
            WalRecord::new(Lsn::ZERO, 1, XACT_RMID, 0, b"c".to_vec()),
        ];
        let (starts, _) = append_log_records(&dir, &records);
        let mut recovery = target_recovery(Lsn::ZERO);
        recovery.set_recovery_target(RecoveryTargetConfig {
            target: RecoveryTarget::Lsn(starts[1]),
            inclusive: true,
            action: RecoveryTargetAction::Promote,
            target_timeline: None,
        });
        let mut reader = WalReader::open(dir.path(), TimelineId::FIRST, 1024, Lsn::ZERO).unwrap();
        let outcome = recovery.recover_to_target(&mut reader).unwrap();
        assert!(outcome.reached);
        assert_eq!(outcome.stop_lsn, starts[1] + records[1].total_len() as u64);
        assert_eq!(recovery.applied(), 2);
    }

    #[test]
    fn lsn_target_is_exclusive() {
        let dir = TempDir::new("pitr_lsn_exclusive");
        let records = [
            WalRecord::new(Lsn::ZERO, 1, XACT_RMID, 0, b"a".to_vec()),
            WalRecord::new(Lsn::ZERO, 1, XACT_RMID, 0, b"b".to_vec()),
            WalRecord::new(Lsn::ZERO, 1, XACT_RMID, 0, b"c".to_vec()),
        ];
        let (starts, _) = append_log_records(&dir, &records);
        let mut recovery = target_recovery(Lsn::ZERO);
        recovery.set_recovery_target(RecoveryTargetConfig {
            target: RecoveryTarget::Lsn(starts[1]),
            inclusive: false,
            action: RecoveryTargetAction::Promote,
            target_timeline: None,
        });
        let mut reader = WalReader::open(dir.path(), TimelineId::FIRST, 1024, Lsn::ZERO).unwrap();
        let outcome = recovery.recover_to_target(&mut reader).unwrap();
        assert!(outcome.reached);
        assert_eq!(outcome.stop_lsn, starts[1]);
        assert_eq!(recovery.applied(), 1);
    }

    #[test]
    fn xid_target_stops_at_the_commit_record() {
        let dir = TempDir::new("pitr_xid");
        let commits = [
            CommitTimestampRecord::new(10).to_record(Lsn::ZERO, 5),
            CommitTimestampRecord::new(20).to_record(Lsn::ZERO, 6),
            CommitTimestampRecord::new(30).to_record(Lsn::ZERO, 7),
        ];
        let (starts, _) = append_log_records(&dir, &commits);
        let mut recovery = target_recovery(Lsn::ZERO);
        recovery.set_recovery_target(RecoveryTargetConfig {
            target: RecoveryTarget::Xid(6),
            inclusive: true,
            action: RecoveryTargetAction::Promote,
            target_timeline: None,
        });
        let mut reader = WalReader::open(dir.path(), TimelineId::FIRST, 1024, Lsn::ZERO).unwrap();
        let outcome = recovery.recover_to_target(&mut reader).unwrap();
        assert!(outcome.reached);
        assert_eq!(outcome.stop_lsn, starts[1] + commits[1].total_len() as u64);
        assert_eq!(recovery.applied(), 2);
    }

    #[test]
    fn time_target_uses_the_commit_timestamp_store() {
        let dir = TempDir::new("pitr_time");
        let commits = [
            CommitTimestampRecord::new(100).to_record(Lsn::ZERO, 5),
            CommitTimestampRecord::new(100).to_record(Lsn::ZERO, 6),
        ];
        let (starts, _) = append_log_records(&dir, &commits);
        let store_dir = dir.path().join("pg_commit_ts");
        let store = CommitTimestampStore::new(&store_dir, 4).unwrap();
        store.write(5, 200).unwrap();
        store.write(6, 300).unwrap();

        let mut recovery = target_recovery(Lsn::ZERO);
        recovery.set_commit_timestamp_store(store);
        recovery.set_recovery_target(RecoveryTargetConfig {
            target: RecoveryTarget::Time(UNIX_EPOCH + Duration::from_micros(250)),
            inclusive: true,
            action: RecoveryTargetAction::Promote,
            target_timeline: None,
        });
        let mut reader = WalReader::open(dir.path(), TimelineId::FIRST, 1024, Lsn::ZERO).unwrap();
        let outcome = recovery.recover_to_target(&mut reader).unwrap();
        assert!(
            outcome.reached,
            "store timestamps should resolve the target"
        );
        assert_eq!(outcome.stop_lsn, starts[1] + commits[1].total_len() as u64);
    }

    #[test]
    fn name_target_matches_a_restore_point() {
        let dir = TempDir::new("pitr_name");
        let points = [
            RestorePointRecord {
                name: "start".to_string(),
            }
            .to_record(Lsn::ZERO)
            .unwrap(),
            RestorePointRecord {
                name: "before-upgrade".to_string(),
            }
            .to_record(Lsn::ZERO)
            .unwrap(),
            RestorePointRecord {
                name: "after".to_string(),
            }
            .to_record(Lsn::ZERO)
            .unwrap(),
        ];
        let (starts, _) = append_log_records(&dir, &points);
        let mut recovery = target_recovery(Lsn::ZERO);
        recovery.set_recovery_target(RecoveryTargetConfig {
            target: RecoveryTarget::Name("before-upgrade".to_string()),
            inclusive: true,
            action: RecoveryTargetAction::Promote,
            target_timeline: None,
        });
        let mut reader = WalReader::open(dir.path(), TimelineId::FIRST, 1024, Lsn::ZERO).unwrap();
        let outcome = recovery.recover_to_target(&mut reader).unwrap();
        assert!(outcome.reached);
        assert_eq!(outcome.stop_lsn, starts[1] + points[1].total_len() as u64);
        assert_eq!(recovery.applied(), 2);
    }

    #[test]
    fn target_not_reached_at_end_of_wal() {
        let dir = TempDir::new("pitr_not_reached");
        let records = [
            WalRecord::new(Lsn::ZERO, 1, XACT_RMID, 0, b"a".to_vec()),
            WalRecord::new(Lsn::ZERO, 1, XACT_RMID, 0, b"b".to_vec()),
        ];
        let (_, end) = append_log_records(&dir, &records);
        let mut recovery = target_recovery(Lsn::ZERO);
        recovery.set_recovery_target(RecoveryTargetConfig {
            target: RecoveryTarget::Name("missing".to_string()),
            inclusive: true,
            action: RecoveryTargetAction::Promote,
            target_timeline: None,
        });
        let mut reader = WalReader::open(dir.path(), TimelineId::FIRST, 1024, Lsn::ZERO).unwrap();
        let outcome = recovery.recover_to_target(&mut reader).unwrap();
        assert!(!outcome.reached);
        assert_eq!(outcome.stop_lsn, end);
        assert_eq!(recovery.applied(), 2);
    }

    #[test]
    fn pause_action_waits_then_promotes() {
        let dir = TempDir::new("pitr_pause");
        let mut writer = WalWriter::create(dir.path(), WalConfig::new(1024)).unwrap();
        let start = writer.append(1, XACT_RMID, 0, b"target record").unwrap();
        writer.flush().unwrap();

        let mut recovery = target_recovery(Lsn::ZERO);
        recovery.set_recovery_target(RecoveryTargetConfig {
            target: RecoveryTarget::Lsn(start),
            inclusive: true,
            action: RecoveryTargetAction::Pause,
            target_timeline: Some(TimelineId::new(2)),
        });
        let mut reader = WalReader::open(dir.path(), TimelineId::FIRST, 1024, Lsn::ZERO).unwrap();
        let outcome = recovery.recover_to_target(&mut reader).unwrap();
        assert!(outcome.reached);

        let pause = recovery.pause_handle();
        let promoter = thread::spawn(move || {
            while !pause.is_paused() {
                thread::yield_now();
            }
            pause.promote();
        });
        let finish = recovery.finish(&outcome, &mut writer).unwrap();
        promoter.join().unwrap();
        assert!(matches!(
            finish,
            RecoveryFinish::Promoted {
                timeline,
                ..
            } if timeline == TimelineId::new(2)
        ));
    }

    #[test]
    fn promote_switches_timeline_and_writes_the_end_record() {
        let dir = TempDir::new("pitr_promote");
        let mut writer = WalWriter::create(dir.path(), WalConfig::new(1024)).unwrap();
        writer.append(1, XACT_RMID, 0, b"before promote").unwrap();
        writer.flush().unwrap();
        let end_before = writer.write_lsn();

        let mut recovery = target_recovery(Lsn::ZERO);
        recovery.set_recovery_target(RecoveryTargetConfig {
            target: RecoveryTarget::None,
            inclusive: true,
            action: RecoveryTargetAction::Promote,
            target_timeline: Some(TimelineId::new(3)),
        });
        assert_eq!(recovery.current_timeline(), TimelineId::FIRST);
        let end_record_lsn = recovery.promote(&mut writer).unwrap();
        assert_eq!(recovery.current_timeline(), TimelineId::new(3));
        writer.flush().unwrap();
        drop(writer);

        let mut reader = WalReader::open(dir.path(), TimelineId::FIRST, 1024, Lsn::ZERO).unwrap();
        let records: Vec<_> = reader.records().map(|record| record.unwrap()).collect();
        let end = crate::pitr::EndOfRecoveryRecord::from_record(records.last().unwrap()).unwrap();
        assert_eq!(end.timeline, TimelineId::new(3));
        assert_eq!(end.end_lsn, end_before);
        assert_eq!(records.last().unwrap().lsn, end_record_lsn);
    }

    #[test]
    fn shutdown_finish_does_not_promote() {
        let dir = TempDir::new("pitr_shutdown");
        let mut writer = WalWriter::create(dir.path(), WalConfig::new(1024)).unwrap();
        let mut recovery = target_recovery(Lsn::ZERO);
        let outcome = RecoveryOutcome {
            reached: true,
            stop_lsn: Lsn::new(42),
            action: RecoveryTargetAction::Shutdown,
        };
        let before = writer.write_lsn();
        let finish = recovery.finish(&outcome, &mut writer).unwrap();
        assert_eq!(
            finish,
            RecoveryFinish::Shutdown {
                stop_lsn: Lsn::new(42)
            }
        );
        assert_eq!(writer.write_lsn(), before);
        assert_eq!(recovery.current_timeline(), TimelineId::FIRST);
    }
}
