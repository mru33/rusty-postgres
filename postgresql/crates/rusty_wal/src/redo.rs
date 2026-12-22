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

use crate::error::WalError;
use crate::lsn::Lsn;
use crate::reader::WalReader;
use crate::record::WalRecord;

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

    use super::{
        PAGE_IMAGE_RMID, PageImage, PageImageResourceManager, RecoveryManager, ResourceManager,
    };
    use crate::error::WalError;
    use crate::lsn::Lsn;
    use crate::reader::WalReader;
    use crate::record::WalRecord;
    use crate::test_support::TempDir;
    use crate::timeline::TimelineId;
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
}
