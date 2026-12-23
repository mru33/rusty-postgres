//! Two-phase commit WAL records and the prepared-transaction directory.
//!
//! A prepared transaction is made crash-safe in two places: WAL records
//! (`XACT_PREPARE`, `XACT_COMMIT_PREPARED`, `XACT_ABORT_PREPARED`) and a
//! checksummed `pg_twophase/<xid>` file.  Recovery reads the directory to learn
//! which transactions are still prepared, then redo of a commit/abort record
//! resolves them.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rusty_storage::crc32c;

use crate::error::WalError;
use crate::fsutil::{fsync_dir, write_atomic};
use crate::lsn::Lsn;
use crate::record::WalRecord;
use crate::redo::ResourceManager;

/// Resource-manager id for transaction records.
pub const XACT_RMID: u8 = 3;

/// Info tag for a prepare record.
pub const XACT_PREPARE: u8 = 0x10;

/// Info tag for a commit-prepared record.
pub const XACT_COMMIT_PREPARED: u8 = 0x20;

/// Info tag for an abort-prepared record.
pub const XACT_ABORT_PREPARED: u8 = 0x30;

const FILE_MAGIC: u32 = 0x3250_4631;
const FILE_VERSION: u16 = 1;

/// The kind of two-phase commit record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TwoPhaseKind {
    /// A transaction is being prepared.
    Prepare,
    /// A prepared transaction is being committed.
    CommitPrepared,
    /// A prepared transaction is being aborted.
    AbortPrepared,
}

impl TwoPhaseKind {
    /// The WAL info tag for this kind.
    pub const fn info(self) -> u8 {
        match self {
            Self::Prepare => XACT_PREPARE,
            Self::CommitPrepared => XACT_COMMIT_PREPARED,
            Self::AbortPrepared => XACT_ABORT_PREPARED,
        }
    }

    /// Decodes an info tag.
    pub const fn from_info(info: u8) -> Option<Self> {
        match info {
            XACT_PREPARE => Some(Self::Prepare),
            XACT_COMMIT_PREPARED => Some(Self::CommitPrepared),
            XACT_ABORT_PREPARED => Some(Self::AbortPrepared),
            _ => None,
        }
    }
}

/// A two-phase commit record payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TwoPhaseRecord {
    /// Record kind.
    pub kind: TwoPhaseKind,
    /// Global transaction identifier.
    pub gid: String,
    /// Subtransaction xids belonging to the prepared transaction.
    pub subxids: BTreeSet<u32>,
}

impl TwoPhaseRecord {
    /// Builds a record.
    pub fn new(
        kind: TwoPhaseKind,
        gid: impl Into<String>,
        subxids: impl IntoIterator<Item = u32>,
    ) -> Self {
        Self {
            kind,
            gid: gid.into(),
            subxids: subxids.into_iter().collect(),
        }
    }

    /// Encodes the payload.
    pub fn encode(&self) -> Result<Vec<u8>, WalError> {
        let gid = self.gid.as_bytes();
        let gid_len = u16::try_from(gid.len())
            .map_err(|_| WalError::InvalidConfig("GID is too long".to_string()))?;
        let count = u16::try_from(self.subxids.len())
            .map_err(|_| WalError::InvalidConfig("too many subtransaction xids".to_string()))?;
        let mut out = Vec::with_capacity(1 + 2 + gid.len() + 2 + self.subxids.len() * 4);
        out.push(self.kind.info());
        out.extend_from_slice(&gid_len.to_le_bytes());
        out.extend_from_slice(gid);
        out.extend_from_slice(&count.to_le_bytes());
        for xid in &self.subxids {
            out.extend_from_slice(&xid.to_le_bytes());
        }
        Ok(out)
    }

    /// Decodes a payload.
    pub fn decode(payload: &[u8]) -> Result<Self, WalError> {
        let mut cursor = Cursor::new(payload);
        let info = cursor.u8()?;
        let kind = TwoPhaseKind::from_info(info)
            .ok_or_else(|| WalError::corrupt(format!("unknown transaction info tag {info}")))?;
        let gid_len = cursor.u16()? as usize;
        let gid_bytes = cursor.bytes(gid_len)?;
        let gid = String::from_utf8(gid_bytes.to_vec())
            .map_err(|_| WalError::corrupt("GID is not valid UTF-8"))?;
        let count = cursor.u16()? as usize;
        let mut subxids = BTreeSet::new();
        for _ in 0..count {
            subxids.insert(cursor.u32()?);
        }
        if !cursor.is_empty() {
            return Err(WalError::corrupt("trailing bytes in two-phase record"));
        }
        Ok(Self { kind, gid, subxids })
    }

    /// Converts this payload into a WAL record.
    pub fn to_record(&self, prev: Lsn, xid: u32) -> Result<WalRecord, WalError> {
        Ok(WalRecord::new(
            prev,
            xid,
            XACT_RMID,
            self.kind.info(),
            self.encode()?,
        ))
    }

    /// Decodes a WAL record, validating its resource manager and info tag.
    pub fn from_record(record: &WalRecord) -> Result<Self, WalError> {
        if record.rmid != XACT_RMID {
            return Err(WalError::corrupt(format!(
                "record rmid {} is not a transaction record",
                record.rmid
            )));
        }
        let decoded = Self::decode(&record.payload)?;
        if decoded.kind.info() != record.info {
            return Err(WalError::corrupt(
                "transaction info tag does not match payload",
            ));
        }
        Ok(decoded)
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn is_empty(&self) -> bool {
        self.position == self.bytes.len()
    }

    fn remaining(&self) -> usize {
        self.bytes.len() - self.position
    }

    fn bytes(&mut self, len: usize) -> Result<&'a [u8], WalError> {
        if self.remaining() < len {
            return Err(WalError::corrupt("truncated two-phase payload"));
        }
        let start = self.position;
        self.position += len;
        Ok(&self.bytes[start..self.position])
    }

    fn u8(&mut self) -> Result<u8, WalError> {
        Ok(self.bytes(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, WalError> {
        let bytes = self.bytes(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> Result<u32, WalError> {
        let bytes = self.bytes(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }
}

/// A prepared transaction stored in `pg_twophase`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedTransaction {
    /// Transaction id.
    pub xid: u32,
    /// Global transaction identifier.
    pub gid: String,
    /// Subtransaction xids.
    pub subxids: BTreeSet<u32>,
}

impl PreparedTransaction {
    /// Encodes the on-disk representation (including its CRC32C).
    pub fn encode(&self) -> Result<Vec<u8>, WalError> {
        let gid = self.gid.as_bytes();
        let gid_len = u16::try_from(gid.len())
            .map_err(|_| WalError::InvalidConfig("GID is too long".to_string()))?;
        let count = u16::try_from(self.subxids.len())
            .map_err(|_| WalError::InvalidConfig("too many subtransaction xids".to_string()))?;
        let mut out = Vec::new();
        out.extend_from_slice(&FILE_MAGIC.to_le_bytes());
        out.extend_from_slice(&FILE_VERSION.to_le_bytes());
        out.extend_from_slice(&self.xid.to_le_bytes());
        out.extend_from_slice(&gid_len.to_le_bytes());
        out.extend_from_slice(gid);
        out.extend_from_slice(&count.to_le_bytes());
        for xid in &self.subxids {
            out.extend_from_slice(&xid.to_le_bytes());
        }
        let crc = crc32c(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        Ok(out)
    }

    /// Decodes and verifies the on-disk representation.
    pub fn decode(bytes: &[u8]) -> Result<Self, WalError> {
        if bytes.len() < 4 {
            return Err(WalError::corrupt("prepared file is truncated"));
        }
        let (body, crc_bytes) = bytes.split_at(bytes.len() - 4);
        let stored = u32::from_le_bytes(crc_bytes.try_into().expect("four-byte slice"));
        if crc32c(body) != stored {
            return Err(WalError::corrupt("prepared file checksum mismatch"));
        }
        let mut cursor = Cursor::new(body);
        let magic = cursor.u32()?;
        if magic != FILE_MAGIC {
            return Err(WalError::corrupt(format!(
                "prepared file magic {magic:#010X} is not {FILE_MAGIC:#010X}"
            )));
        }
        let version = cursor.u16()?;
        if version != FILE_VERSION {
            return Err(WalError::corrupt(format!(
                "prepared file version {version} is not {FILE_VERSION}"
            )));
        }
        let xid = cursor.u32()?;
        let gid_len = cursor.u16()? as usize;
        let gid = String::from_utf8(cursor.bytes(gid_len)?.to_vec())
            .map_err(|_| WalError::corrupt("GID is not valid UTF-8"))?;
        let count = cursor.u16()? as usize;
        let mut subxids = BTreeSet::new();
        for _ in 0..count {
            subxids.insert(cursor.u32()?);
        }
        if !cursor.is_empty() {
            return Err(WalError::corrupt("trailing bytes in prepared file"));
        }
        Ok(Self { xid, gid, subxids })
    }
}

/// The `pg_twophase` directory.
#[derive(Clone, Debug)]
pub struct PreparedXactDir {
    path: PathBuf,
}

impl PreparedXactDir {
    /// Wraps an existing or future `pg_twophase` directory.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The directory path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The file name for `xid`.
    pub fn file_name(xid: u32) -> String {
        format!("{xid:08X}")
    }

    /// The path for `xid`.
    pub fn path_for(&self, xid: u32) -> PathBuf {
        self.path.join(Self::file_name(xid))
    }

    /// Writes a prepared transaction atomically.
    pub fn write(&self, xact: &PreparedTransaction) -> Result<(), WalError> {
        fs::create_dir_all(&self.path)?;
        write_atomic(&self.path_for(xact.xid), &xact.encode()?)
    }

    /// Reads a prepared transaction.
    pub fn read(&self, xid: u32) -> Result<PreparedTransaction, WalError> {
        let bytes = fs::read(self.path_for(xid))?;
        let xact = PreparedTransaction::decode(&bytes)?;
        if xact.xid != xid {
            return Err(WalError::corrupt(format!(
                "prepared file {xid:08X} contains xid {}",
                xact.xid
            )));
        }
        Ok(xact)
    }

    /// Removes a prepared transaction, syncing the directory when it existed.
    pub fn remove(&self, xid: u32) -> Result<bool, WalError> {
        match fs::remove_file(self.path_for(xid)) {
            Ok(()) => {
                fsync_dir(&self.path)?;
                Ok(true)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(WalError::Io(err)),
        }
    }

    /// Reads every prepared transaction in the directory.
    pub fn list(&self) -> Result<PreparedXacts, WalError> {
        let mut entries = BTreeMap::new();
        let read_dir = match fs::read_dir(&self.path) {
            Ok(read_dir) => read_dir,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(PreparedXacts { entries });
            }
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
            let Ok(xid) = u32::from_str_radix(&name, 16) else {
                continue;
            };
            let xact = self.read(xid)?;
            entries.insert(xid, xact);
        }
        Ok(PreparedXacts { entries })
    }
}

/// An in-memory view of prepared transactions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreparedXacts {
    entries: BTreeMap<u32, PreparedTransaction>,
}

impl PreparedXacts {
    /// Creates an empty view.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of prepared transactions.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no transaction is prepared.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Looks up a transaction by xid.
    pub fn get(&self, xid: u32) -> Option<&PreparedTransaction> {
        self.entries.get(&xid)
    }

    /// Looks up a transaction by GID.
    pub fn by_gid(&self, gid: &str) -> Option<&PreparedTransaction> {
        self.entries.values().find(|xact| xact.gid == gid)
    }

    /// Inserts or replaces a transaction.
    pub fn insert(&mut self, xact: PreparedTransaction) {
        self.entries.insert(xact.xid, xact);
    }

    /// Removes a transaction.
    pub fn remove(&mut self, xid: u32) -> Option<PreparedTransaction> {
        self.entries.remove(&xid)
    }

    /// Iterates over xids in ascending order.
    pub fn xids(&self) -> impl Iterator<Item = u32> + '_ {
        self.entries.keys().copied()
    }

    /// Iterates over prepared transactions in xid order.
    pub fn iter(&self) -> impl Iterator<Item = &PreparedTransaction> + '_ {
        self.entries.values()
    }
}

/// The outcome redo recorded for a prepared transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreparedResolution {
    /// The prepared transaction was committed.
    Committed {
        /// Transaction id.
        xid: u32,
        /// Global transaction identifier.
        gid: String,
    },
    /// The prepared transaction was aborted.
    Aborted {
        /// Transaction id.
        xid: u32,
        /// Global transaction identifier.
        gid: String,
    },
}

impl PreparedResolution {
    /// The resolved xid.
    pub fn xid(&self) -> u32 {
        match self {
            Self::Committed { xid, .. } | Self::Aborted { xid, .. } => *xid,
        }
    }

    /// The resolved GID.
    pub fn gid(&self) -> &str {
        match self {
            Self::Committed { gid, .. } | Self::Aborted { gid, .. } => gid,
        }
    }
}

/// Redo for prepared transactions: recreates prepare files and resolves
/// commit/abort records.
pub struct TwoPhaseManager {
    dir: PreparedXactDir,
    prepared: PreparedXacts,
    resolutions: Vec<PreparedResolution>,
}

impl TwoPhaseManager {
    /// Opens the directory and loads the prepared transactions.
    pub fn open(dir: PreparedXactDir) -> Result<Self, WalError> {
        let prepared = dir.list()?;
        Ok(Self {
            dir,
            prepared,
            resolutions: Vec::new(),
        })
    }

    /// The prepared transactions seen so far.
    pub fn prepared(&self) -> &PreparedXacts {
        &self.prepared
    }

    /// Resolutions performed by redo.
    pub fn resolutions(&self) -> &[PreparedResolution] {
        &self.resolutions
    }

    fn resolve(&mut self, xid: u32, gid: &str, committed: bool) -> Result<(), WalError> {
        let existing_gid = self.prepared.get(xid).map(|xact| xact.gid.clone());
        if let Some(existing) = existing_gid {
            if existing != gid {
                return Err(WalError::corrupt(format!(
                    "prepared transaction {xid} has GID {existing:?}, record has {gid:?}"
                )));
            }
            self.dir.remove(xid)?;
            self.prepared.remove(xid);
        }
        self.resolutions.push(if committed {
            PreparedResolution::Committed {
                xid,
                gid: gid.to_string(),
            }
        } else {
            PreparedResolution::Aborted {
                xid,
                gid: gid.to_string(),
            }
        });
        Ok(())
    }
}

impl ResourceManager for TwoPhaseManager {
    fn rmid(&self) -> u8 {
        XACT_RMID
    }

    fn redo(&mut self, record: &WalRecord) -> Result<(), WalError> {
        let two_phase = TwoPhaseRecord::from_record(record)?;
        match two_phase.kind {
            TwoPhaseKind::Prepare => {
                if self.prepared.get(record.xid).is_none() {
                    let xact = PreparedTransaction {
                        xid: record.xid,
                        gid: two_phase.gid,
                        subxids: two_phase.subxids,
                    };
                    self.dir.write(&xact)?;
                    self.prepared.insert(xact);
                }
                Ok(())
            }
            TwoPhaseKind::CommitPrepared => self.resolve(record.xid, &two_phase.gid, true),
            TwoPhaseKind::AbortPrepared => self.resolve(record.xid, &two_phase.gid, false),
        }
    }
}

/// Writes two-phase records and directory entries in the durable order.
///
/// `prepare` appends and flushes the WAL record before creating the prepared
/// file.  `commit_prepared` and `abort_prepared` append and flush the
/// resolution record before removing it.  Redo of those records is handled by
/// [`TwoPhaseManager`] and is idempotent.
#[derive(Clone, Debug)]
pub struct TwoPhaseCoordinator {
    dir: PreparedXactDir,
}

impl TwoPhaseCoordinator {
    /// Creates a coordinator over a prepared-transaction directory.
    pub fn new(dir: PreparedXactDir) -> Self {
        Self { dir }
    }

    /// The prepared-transaction directory.
    pub fn dir(&self) -> &PreparedXactDir {
        &self.dir
    }

    /// Logs `XACT_PREPARE`, flushes it, then writes `pg_twophase/<xid>`.
    pub fn prepare(
        &self,
        writer: &mut crate::writer::WalWriter,
        xid: u32,
        gid: &str,
        subxids: impl IntoIterator<Item = u32>,
    ) -> Result<Lsn, WalError> {
        let record = TwoPhaseRecord::new(TwoPhaseKind::Prepare, gid, subxids);
        let wal = record.to_record(writer.prev_lsn(), xid)?;
        let lsn = writer.append_record(&wal)?;
        writer.flush()?;
        self.dir.write(&PreparedTransaction {
            xid,
            gid: record.gid,
            subxids: record.subxids,
        })?;
        Ok(lsn)
    }

    /// Logs `XACT_COMMIT_PREPARED`, flushes it, then removes the prepared file.
    pub fn commit_prepared(
        &self,
        writer: &mut crate::writer::WalWriter,
        xid: u32,
    ) -> Result<Lsn, WalError> {
        self.resolve(writer, xid, TwoPhaseKind::CommitPrepared)
    }

    /// Logs `XACT_ABORT_PREPARED`, flushes it, then removes the prepared file.
    pub fn abort_prepared(
        &self,
        writer: &mut crate::writer::WalWriter,
        xid: u32,
    ) -> Result<Lsn, WalError> {
        self.resolve(writer, xid, TwoPhaseKind::AbortPrepared)
    }

    fn resolve(
        &self,
        writer: &mut crate::writer::WalWriter,
        xid: u32,
        kind: TwoPhaseKind,
    ) -> Result<Lsn, WalError> {
        let xact = self.dir.read(xid)?;
        let record = TwoPhaseRecord::new(kind, xact.gid, xact.subxids);
        let wal = record.to_record(writer.prev_lsn(), xid)?;
        let lsn = writer.append_record(&wal)?;
        writer.flush()?;
        self.dir.remove(xid)?;
        Ok(lsn)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{
        PreparedResolution, PreparedTransaction, PreparedXactDir, PreparedXacts,
        TwoPhaseCoordinator, TwoPhaseKind, TwoPhaseManager, TwoPhaseRecord, XACT_RMID,
    };
    use crate::error::WalError;
    use crate::lsn::Lsn;
    use crate::reader::WalReader;
    use crate::record::WalRecord;
    use crate::redo::ResourceManager;
    use crate::test_support::TempDir;
    use crate::timeline::TimelineId;
    use crate::writer::{WalConfig, WalWriter};

    fn sample(kind: TwoPhaseKind) -> TwoPhaseRecord {
        TwoPhaseRecord::new(kind, "gid-42", [7u32, 9, 7])
    }

    #[test]
    fn two_phase_records_roundtrip_for_every_kind() {
        for kind in [
            TwoPhaseKind::Prepare,
            TwoPhaseKind::CommitPrepared,
            TwoPhaseKind::AbortPrepared,
        ] {
            let record = sample(kind);
            assert_eq!(record.subxids, BTreeSet::from([7, 9]));
            let encoded = record.encode().unwrap();
            let decoded = TwoPhaseRecord::decode(&encoded).unwrap();
            assert_eq!(decoded, record);
            let wal = record.to_record(Lsn::new(5), 42).unwrap();
            assert_eq!(wal.rmid, XACT_RMID);
            assert_eq!(wal.info, kind.info());
            assert_eq!(TwoPhaseRecord::from_record(&wal).unwrap(), record);
            assert_eq!(TwoPhaseRecord::from_record(&wal).unwrap().subxids.len(), 2);
        }
    }

    #[test]
    fn two_phase_record_rejects_truncation_and_bad_tags() {
        let encoded = sample(TwoPhaseKind::Prepare).encode().unwrap();
        for cut in 0..encoded.len() {
            assert!(
                TwoPhaseRecord::decode(&encoded[..cut]).is_err(),
                "cut {cut}"
            );
        }
        let mut bad = encoded;
        bad[0] = 0xFF;
        assert!(TwoPhaseRecord::decode(&bad).unwrap_err().is_corrupt());
        let mut trailing = sample(TwoPhaseKind::Prepare).encode().unwrap();
        trailing.push(0);
        assert!(TwoPhaseRecord::decode(&trailing).unwrap_err().is_corrupt());
    }

    #[test]
    fn prepared_directory_roundtrip_and_listing() {
        let dir = TempDir::new("twophase_dir");
        let prepared = PreparedXactDir::new(dir.path().join("pg_twophase"));
        let a = PreparedTransaction {
            xid: 10,
            gid: "alpha".to_string(),
            subxids: BTreeSet::from([1, 2]),
        };
        let b = PreparedTransaction {
            xid: 11,
            gid: "beta".to_string(),
            subxids: BTreeSet::new(),
        };
        prepared.write(&a).unwrap();
        prepared.write(&b).unwrap();
        assert_eq!(prepared.read(10).unwrap(), a);
        let listed = prepared.list().unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed.get(10), Some(&a));
        assert_eq!(listed.by_gid("beta"), Some(&b));
        let xids: Vec<_> = listed.xids().collect();
        assert_eq!(xids, [10, 11]);
        assert_eq!(listed.iter().count(), 2);
        assert!(prepared.remove(10).unwrap());
        assert!(!prepared.remove(10).unwrap());
        assert_eq!(prepared.list().unwrap().len(), 1);
        assert_eq!(PreparedXacts::new().len(), 0);
    }

    #[test]
    fn prepared_file_checksum_detects_corruption() {
        let dir = TempDir::new("twophase_corrupt");
        let prepared = PreparedXactDir::new(dir.path());
        let xact = PreparedTransaction {
            xid: 5,
            gid: "g".to_string(),
            subxids: BTreeSet::from([3]),
        };
        prepared.write(&xact).unwrap();
        let path = prepared.path_for(5);
        let mut bytes = std::fs::read(&path).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0xFF;
        std::fs::write(&path, bytes).unwrap();
        assert!(prepared.read(5).unwrap_err().is_corrupt());
        assert!(prepared.list().unwrap_err().is_corrupt());
    }

    #[test]
    fn redo_commit_prepared_resolves_the_file() {
        let dir = TempDir::new("twophase_commit");
        let prepared_dir = PreparedXactDir::new(dir.path());
        let xact = PreparedTransaction {
            xid: 42,
            gid: "gid-42".to_string(),
            subxids: BTreeSet::from([7]),
        };
        prepared_dir.write(&xact).unwrap();
        let mut manager = TwoPhaseManager::open(prepared_dir.clone()).unwrap();
        assert_eq!(manager.prepared().len(), 1);
        let record = TwoPhaseRecord::new(TwoPhaseKind::CommitPrepared, "gid-42", [7])
            .to_record(Lsn::new(100), 42)
            .unwrap();
        manager.redo(&record).unwrap();
        assert!(manager.prepared().is_empty());
        assert!(!prepared_dir.path_for(42).exists());
        assert_eq!(
            manager.resolutions(),
            &[PreparedResolution::Committed {
                xid: 42,
                gid: "gid-42".to_string()
            }]
        );
    }

    #[test]
    fn redo_abort_prepared_resolves_the_file() {
        let dir = TempDir::new("twophase_abort");
        let prepared_dir = PreparedXactDir::new(dir.path());
        let xact = PreparedTransaction {
            xid: 43,
            gid: "gid-43".to_string(),
            subxids: BTreeSet::new(),
        };
        prepared_dir.write(&xact).unwrap();
        let mut manager = TwoPhaseManager::open(prepared_dir.clone()).unwrap();
        let record = TwoPhaseRecord::new(TwoPhaseKind::AbortPrepared, "gid-43", [])
            .to_record(Lsn::new(101), 43)
            .unwrap();
        manager.redo(&record).unwrap();
        assert!(!prepared_dir.path_for(43).exists());
        assert_eq!(manager.resolutions()[0].xid(), 43);
        assert_eq!(manager.resolutions()[0].gid(), "gid-43");
        assert!(matches!(
            manager.resolutions()[0],
            PreparedResolution::Aborted { .. }
        ));
    }

    #[test]
    fn redo_prepare_recreates_a_missing_file() {
        let dir = TempDir::new("twophase_prepare");
        let prepared_dir = PreparedXactDir::new(dir.path());
        let mut manager = TwoPhaseManager::open(prepared_dir.clone()).unwrap();
        let record = TwoPhaseRecord::new(TwoPhaseKind::Prepare, "recreated", [5, 6])
            .to_record(Lsn::new(50), 77)
            .unwrap();
        manager.redo(&record).unwrap();
        assert_eq!(manager.prepared().len(), 1);
        let stored = prepared_dir.read(77).unwrap();
        assert_eq!(stored.gid, "recreated");
        assert_eq!(stored.subxids, BTreeSet::from([5, 6]));
        // Replaying the same record is idempotent.
        manager.redo(&record).unwrap();
        assert_eq!(manager.prepared().len(), 1);
        let err = TwoPhaseRecord::from_record(&crate::record::WalRecord::new(
            Lsn::ZERO,
            1,
            9,
            0,
            Vec::new(),
        ))
        .unwrap_err();
        assert!(matches!(err, WalError::Corrupt(_)));
    }

    fn open_writer(dir: &TempDir) -> WalWriter {
        WalWriter::create(dir.path().join("pg_wal"), WalConfig::new(1024)).unwrap()
    }

    fn read_records(dir: &TempDir) -> Vec<WalRecord> {
        let mut reader = WalReader::open(
            dir.path().join("pg_wal"),
            TimelineId::FIRST,
            1024,
            Lsn::ZERO,
        )
        .unwrap();
        reader.records().map(|record| record.unwrap()).collect()
    }

    #[test]
    fn prepare_flushes_wal_before_writing_the_directory_file() {
        let dir = TempDir::new("twophase_coord_prepare");
        let prepared = PreparedXactDir::new(dir.path().join("pg_twophase"));
        let coordinator = TwoPhaseCoordinator::new(prepared.clone());
        let mut writer = open_writer(&dir);

        let lsn = coordinator.prepare(&mut writer, 42, "gid", [1, 2]).unwrap();
        assert_eq!(writer.flushed_lsn(), writer.write_lsn());
        assert!(writer.flushed_lsn() > Lsn::ZERO);
        let stored = prepared.read(42).unwrap();
        assert_eq!(stored.gid, "gid");
        assert_eq!(stored.subxids, BTreeSet::from([1, 2]));

        let records = read_records(&dir);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].lsn, lsn);
        assert_eq!(
            TwoPhaseRecord::from_record(&records[0]).unwrap().kind,
            TwoPhaseKind::Prepare
        );
    }

    #[test]
    fn commit_prepared_writes_resolution_then_removes_the_file() {
        let dir = TempDir::new("twophase_coord_commit");
        let prepared = PreparedXactDir::new(dir.path().join("pg_twophase"));
        let coordinator = TwoPhaseCoordinator::new(prepared.clone());
        let mut writer = open_writer(&dir);
        coordinator.prepare(&mut writer, 7, "gid-7", [3]).unwrap();
        let commit_lsn = coordinator.commit_prepared(&mut writer, 7).unwrap();
        assert!(!prepared.path_for(7).exists());
        assert_eq!(writer.flushed_lsn(), writer.write_lsn());

        let records = read_records(&dir);
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].lsn, commit_lsn);
        let resolution = TwoPhaseRecord::from_record(&records[1]).unwrap();
        assert_eq!(resolution.kind, TwoPhaseKind::CommitPrepared);
        assert_eq!(resolution.gid, "gid-7");
        assert_eq!(resolution.subxids, BTreeSet::from([3]));
    }

    #[test]
    fn abort_prepared_writes_resolution_then_removes_the_file() {
        let dir = TempDir::new("twophase_coord_abort");
        let prepared = PreparedXactDir::new(dir.path().join("pg_twophase"));
        let coordinator = TwoPhaseCoordinator::new(prepared.clone());
        let mut writer = open_writer(&dir);
        coordinator
            .prepare(&mut writer, 8, "gid-8", std::iter::empty::<u32>())
            .unwrap();
        coordinator.abort_prepared(&mut writer, 8).unwrap();
        assert!(!prepared.path_for(8).exists());
        let records = read_records(&dir);
        assert_eq!(
            TwoPhaseRecord::from_record(&records[1]).unwrap().kind,
            TwoPhaseKind::AbortPrepared
        );
    }

    #[test]
    fn failed_directory_write_leaves_the_wal_record_durable() {
        let dir = TempDir::new("twophase_coord_fail");
        let not_a_dir = dir.path().join("pg_twophase");
        std::fs::write(&not_a_dir, b"file").unwrap();
        let coordinator = TwoPhaseCoordinator::new(PreparedXactDir::new(not_a_dir.clone()));
        let mut writer = open_writer(&dir);
        assert!(coordinator.prepare(&mut writer, 9, "g", [1]).is_err());
        assert_eq!(writer.flushed_lsn(), writer.write_lsn());
        assert_eq!(read_records(&dir).len(), 1);
    }

    #[test]
    fn redo_of_prepare_and_commit_is_idempotent() {
        let dir = TempDir::new("twophase_coord_idempotent");
        let prepared = PreparedXactDir::new(dir.path().join("pg_twophase"));
        let coordinator = TwoPhaseCoordinator::new(prepared.clone());
        let mut writer = open_writer(&dir);
        coordinator.prepare(&mut writer, 10, "gid-10", [4]).unwrap();
        coordinator.commit_prepared(&mut writer, 10).unwrap();
        let records = read_records(&dir);

        let mut manager = TwoPhaseManager::open(prepared.clone()).unwrap();
        for _ in 0..2 {
            for record in &records {
                manager.redo(record).unwrap();
            }
        }
        assert!(!prepared.path_for(10).exists());
        assert!(manager.prepared().is_empty());
        assert_eq!(manager.resolutions().len(), 2);
    }
}
