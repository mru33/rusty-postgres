//! Commit timestamps.
//!
//! `XACT_COMMIT` records carry the commit time for a transaction.  A
//! [`CommitTimestampStore`] persists them in SLRU-style segment files under
//! `pg_commit_ts`, one 20-byte checksummed entry per xid slot.  Old segments
//! can be truncated when no consumer needs them any more.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use rusty_storage::crc32c;

use crate::error::WalError;
use crate::fsutil::fsync_dir;
use crate::lsn::Lsn;
use crate::record::WalRecord;
use crate::two_phase::XACT_RMID;

/// WAL info tag for a commit record carrying a timestamp.
pub const XACT_COMMIT: u8 = 0x40;

/// Size of one commit-timestamp SLRU entry.
pub const COMMIT_TS_ENTRY_SIZE: usize = 20;

/// Default number of xid slots per SLRU segment.
pub const DEFAULT_COMMIT_TS_ENTRIES: u32 = 1024;

const ENTRY_VALID: u32 = 1;

/// A commit record's timestamp payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitTimestampRecord {
    /// Commit time in microseconds since the Unix epoch.
    pub timestamp: i64,
}

impl CommitTimestampRecord {
    /// Creates a record payload.
    pub fn new(timestamp: i64) -> Self {
        Self { timestamp }
    }

    /// Encodes the timestamp as eight little-endian bytes.
    pub fn encode(&self) -> Vec<u8> {
        self.timestamp.to_le_bytes().to_vec()
    }

    /// Decodes a timestamp payload.
    pub fn decode(payload: &[u8]) -> Result<Self, WalError> {
        if payload.len() != 8 {
            return Err(WalError::corrupt(format!(
                "commit timestamp payload is {} bytes, expected 8",
                payload.len()
            )));
        }
        Ok(Self {
            timestamp: i64::from_le_bytes(payload.try_into().expect("eight-byte slice")),
        })
    }

    /// Converts this payload into a WAL record.
    pub fn to_record(self, prev: Lsn, xid: u32) -> WalRecord {
        WalRecord::new(prev, xid, XACT_RMID, XACT_COMMIT, self.encode())
    }

    /// Decodes a commit-timestamp WAL record.
    pub fn from_record(record: &WalRecord) -> Result<Self, WalError> {
        if record.rmid != XACT_RMID || record.info != XACT_COMMIT {
            return Err(WalError::corrupt(format!(
                "record rmid={} info={} is not a commit timestamp record",
                record.rmid, record.info
            )));
        }
        Self::decode(&record.payload)
    }
}

/// SLRU-style storage for commit timestamps, keyed by xid.
#[derive(Clone, Debug)]
pub struct CommitTimestampStore {
    dir: PathBuf,
    entries_per_segment: u32,
}

impl CommitTimestampStore {
    /// Creates a store with a non-zero number of entries per segment.
    pub fn new(dir: impl Into<PathBuf>, entries_per_segment: u32) -> Result<Self, WalError> {
        if entries_per_segment == 0 {
            return Err(WalError::InvalidConfig(
                "commit timestamp entries per segment must be non-zero".to_string(),
            ));
        }
        Ok(Self {
            dir: dir.into(),
            entries_per_segment,
        })
    }

    /// Creates a store with [`DEFAULT_COMMIT_TS_ENTRIES`] per segment.
    pub fn default_in(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            entries_per_segment: DEFAULT_COMMIT_TS_ENTRIES,
        }
    }

    /// The storage directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Entries per segment.
    pub fn entries_per_segment(&self) -> u32 {
        self.entries_per_segment
    }

    /// Segment number for `xid`.
    pub fn segment_for(&self, xid: u32) -> u64 {
        u64::from(xid / self.entries_per_segment)
    }

    /// Slot within a segment for `xid`.
    pub fn slot_for(&self, xid: u32) -> u32 {
        xid % self.entries_per_segment
    }

    /// File path for a segment.
    pub fn path_for_segment(&self, segment: u64) -> PathBuf {
        self.dir.join(format!("{segment:08X}"))
    }

    /// Writes (`xid`, `timestamp`), syncing the file and, when it was created,
    /// the directory.
    pub fn write(&self, xid: u32, timestamp: i64) -> Result<(), WalError> {
        fs::create_dir_all(&self.dir)?;
        let path = self.path_for_segment(self.segment_for(xid));
        let existed = path.exists();
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)?;
        let slot = self.slot_for(xid);
        let offset = u64::from(slot) * COMMIT_TS_ENTRY_SIZE as u64;
        let mut entry = [0u8; COMMIT_TS_ENTRY_SIZE];
        entry[0..8].copy_from_slice(&timestamp.to_le_bytes());
        entry[8..12].copy_from_slice(&ENTRY_VALID.to_le_bytes());
        entry[12..16].copy_from_slice(&slot.to_le_bytes());
        let crc = crc32c(&entry[..16]);
        entry[16..20].copy_from_slice(&crc.to_le_bytes());
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(&entry)?;
        file.flush()?;
        rusty_sys::fdatasync(file.as_raw_fd())?;
        drop(file);
        if !existed {
            fsync_dir(&self.dir)?;
        }
        Ok(())
    }

    /// Reads the timestamp for `xid`.
    ///
    /// Missing or never-written entries return `None`; a checksum or slot
    /// mismatch returns [`WalError::Corrupt`].
    pub fn get(&self, xid: u32) -> Result<Option<i64>, WalError> {
        let path = self.path_for_segment(self.segment_for(xid));
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(WalError::Io(err)),
        };
        let slot = self.slot_for(xid);
        let offset = u64::from(slot) * COMMIT_TS_ENTRY_SIZE as u64;
        file.seek(SeekFrom::Start(offset))?;
        let mut entry = [0u8; COMMIT_TS_ENTRY_SIZE];
        match file.read_exact(&mut entry) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(err) => return Err(WalError::Io(err)),
        }
        let status = u32::from_le_bytes(entry[8..12].try_into().expect("four-byte slice"));
        if status != ENTRY_VALID {
            return Ok(None);
        }
        let stored_slot = u32::from_le_bytes(entry[12..16].try_into().expect("four-byte slice"));
        if stored_slot != slot {
            return Err(WalError::corrupt(format!(
                "commit timestamp entry for xid {xid} has slot {stored_slot}, expected {slot}"
            )));
        }
        let stored_crc = u32::from_le_bytes(entry[16..20].try_into().expect("four-byte slice"));
        if crc32c(&entry[..16]) != stored_crc {
            return Err(WalError::corrupt(format!(
                "commit timestamp checksum mismatch for xid {xid}"
            )));
        }
        Ok(Some(i64::from_le_bytes(
            entry[0..8].try_into().expect("eight-byte slice"),
        )))
    }

    /// Applies an `XACT_COMMIT` WAL record to the store.
    ///
    /// Returns `None` for other record types.
    pub fn apply_record(&self, record: &WalRecord) -> Result<Option<i64>, WalError> {
        if record.rmid != XACT_RMID || record.info != XACT_COMMIT {
            return Ok(None);
        }
        let timestamp = CommitTimestampRecord::from_record(record)?.timestamp;
        self.write(record.xid, timestamp)?;
        Ok(Some(timestamp))
    }

    /// Removes every segment older than the one containing `before_xid`.
    ///
    /// Returns the removed segment numbers.  The directory is fsynced when
    /// anything was removed.
    pub fn truncate(&self, before_xid: u32) -> Result<Vec<u64>, WalError> {
        let oldest = self.segment_for(before_xid);
        let mut removed = Vec::new();
        let read_dir = match fs::read_dir(&self.dir) {
            Ok(read_dir) => read_dir,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(removed),
            Err(err) => return Err(WalError::Io(err)),
        };
        for entry in read_dir {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.len() != 8 || !name.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                continue;
            }
            let Ok(segment) = u64::from_str_radix(&name, 16) else {
                continue;
            };
            if segment < oldest {
                fs::remove_file(entry.path())?;
                removed.push(segment);
            }
        }
        if !removed.is_empty() {
            fsync_dir(&self.dir)?;
            removed.sort_unstable();
        }
        Ok(removed)
    }

    /// The lowest segment number present on disk.
    pub fn oldest_segment(&self) -> Result<Option<u64>, WalError> {
        let mut oldest = None;
        let read_dir = match fs::read_dir(&self.dir) {
            Ok(read_dir) => read_dir,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(WalError::Io(err)),
        };
        for entry in read_dir {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.len() != 8 || !name.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                continue;
            }
            if let Ok(segment) = u64::from_str_radix(&name, 16) {
                oldest = Some(oldest.map_or(segment, |current: u64| current.min(segment)));
            }
        }
        Ok(oldest)
    }
}

#[cfg(test)]
mod tests {
    use super::{CommitTimestampRecord, CommitTimestampStore, XACT_COMMIT};
    use crate::lsn::Lsn;
    use crate::test_support::TempDir;
    use crate::two_phase::XACT_RMID;

    #[test]
    fn commit_timestamp_record_roundtrip() {
        let record = CommitTimestampRecord::new(1_700_000_000_123_456);
        let wal = record.to_record(Lsn::new(5), 99);
        assert_eq!(wal.rmid, XACT_RMID);
        assert_eq!(wal.info, XACT_COMMIT);
        assert_eq!(wal.xid, 99);
        assert_eq!(CommitTimestampRecord::from_record(&wal).unwrap(), record);
        assert_eq!(
            CommitTimestampRecord::decode(&record.encode()).unwrap(),
            record
        );
        assert!(
            CommitTimestampRecord::decode(&[0; 7])
                .unwrap_err()
                .is_corrupt()
        );
    }

    #[test]
    fn store_writes_reads_and_tracks_segments() {
        let dir = TempDir::new("commit_ts_store");
        let store = CommitTimestampStore::new(dir.path().join("pg_commit_ts"), 4).unwrap();
        assert_eq!(store.get(0).unwrap(), None);
        store.write(0, 100).unwrap();
        store.write(3, 103).unwrap();
        store.write(4, 104).unwrap();
        assert_eq!(store.get(0).unwrap(), Some(100));
        assert_eq!(store.get(3).unwrap(), Some(103));
        assert_eq!(store.get(4).unwrap(), Some(104));
        assert_eq!(store.get(1).unwrap(), None);
        assert_eq!(store.oldest_segment().unwrap(), Some(0));
        assert_eq!(store.segment_for(7), 1);
        assert_eq!(store.slot_for(7), 3);
    }

    #[test]
    fn truncation_removes_old_segments() {
        let dir = TempDir::new("commit_ts_truncate");
        let store = CommitTimestampStore::new(dir.path(), 4).unwrap();
        store.write(1, 11).unwrap();
        store.write(5, 55).unwrap();
        assert_eq!(store.oldest_segment().unwrap(), Some(0));
        assert_eq!(store.truncate(4).unwrap(), vec![0]);
        assert_eq!(store.get(1).unwrap(), None);
        assert_eq!(store.get(5).unwrap(), Some(55));
        assert_eq!(store.oldest_segment().unwrap(), Some(1));
        assert!(store.truncate(0).unwrap().is_empty());
    }

    #[test]
    fn store_detects_entry_corruption() {
        let dir = TempDir::new("commit_ts_corrupt");
        let store = CommitTimestampStore::new(dir.path(), 4).unwrap();
        store.write(2, 222).unwrap();
        let path = store.path_for_segment(0);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[2 * super::COMMIT_TS_ENTRY_SIZE] ^= 0xFF;
        std::fs::write(&path, bytes).unwrap();
        assert!(store.get(2).unwrap_err().is_corrupt());
    }

    #[test]
    fn commit_record_updates_the_store() {
        let dir = TempDir::new("commit_ts_apply");
        let store = CommitTimestampStore::default_in(dir.path());
        let record = CommitTimestampRecord::new(42).to_record(Lsn::ZERO, 7);
        assert_eq!(store.apply_record(&record).unwrap(), Some(42));
        assert_eq!(store.get(7).unwrap(), Some(42));
        let other = crate::record::WalRecord::new(Lsn::ZERO, 8, 1, 0, Vec::new());
        assert_eq!(store.apply_record(&other).unwrap(), None);
    }
}
