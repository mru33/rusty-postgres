//! Two-phase commit state stored in a `pg_twophase`-style directory.
//!
//! A prepared transaction is written as one file per transaction id. Each file
//! holds a magic header, the participating xids and the global transaction
//! identifier (GID), followed by a CRC32C of everything before it. Files are
//! written to a temporary name, fsynced and renamed, so a reader sees either
//! the complete record or nothing.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusty_storage::crc32c;

use crate::error::MvccError;
use crate::xid::TransactionId;

/// Magic header of a two-phase state file.
const MAGIC: &[u8; 8] = b"RPG2PC01";
/// Suffix of a two-phase state file.
const SUFFIX: &str = ".twophase";
/// Longest allowed GID in bytes.
pub const MAX_GID_LEN: usize = 200;

/// The state saved for one prepared transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedTransaction {
    gid: String,
    xids: Vec<TransactionId>,
}

impl PreparedTransaction {
    /// Creates a record from a GID and the participating xids.
    ///
    /// The first xid is the top-level transaction id.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::InvalidXid`] when no xid is supplied,
    /// [`MvccError::Corrupt`] when the GID is empty or too long, and
    /// [`MvccError::Wrap`] when a count cannot be represented.
    pub fn new(gid: impl Into<String>, mut xids: Vec<TransactionId>) -> Result<Self, MvccError> {
        let gid = gid.into();
        if gid.is_empty() || gid.len() > MAX_GID_LEN {
            return Err(MvccError::Corrupt(format!(
                "prepared transaction GID must be 1..={MAX_GID_LEN} bytes"
            )));
        }
        if xids.is_empty() {
            return Err(MvccError::InvalidXid(TransactionId::INVALID));
        }
        xids.sort_unstable_by_key(|xid| xid.as_u32());
        xids.dedup();
        let top = xids
            .iter()
            .copied()
            .find(|xid| xid.is_normal())
            .ok_or(MvccError::InvalidXid(TransactionId::INVALID))?;
        let position = xids
            .iter()
            .position(|xid| *xid == top)
            .ok_or(MvccError::InvalidXid(top))?;
        xids.swap(0, position);
        u32::try_from(xids.len()).map_err(|_| MvccError::Wrap)?;
        Ok(Self { gid, xids })
    }

    /// Returns the global transaction identifier.
    #[must_use]
    pub fn gid(&self) -> &str {
        &self.gid
    }

    /// Returns the top-level transaction id.
    #[must_use]
    pub fn xid(&self) -> TransactionId {
        self.xids.first().copied().unwrap_or(TransactionId::INVALID)
    }

    /// Returns every participating xid, top-level first.
    #[must_use]
    pub fn xids(&self) -> &[TransactionId] {
        &self.xids
    }

    fn file_name(&self) -> String {
        format!("{:08X}{SUFFIX}", self.xid().as_u32())
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&(self.xids.len() as u32).to_le_bytes());
        for xid in &self.xids {
            out.extend_from_slice(&xid.as_u32().to_le_bytes());
        }
        out.extend_from_slice(&(self.gid.len() as u32).to_le_bytes());
        out.extend_from_slice(self.gid.as_bytes());
        let crc = crc32c(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    fn decode(bytes: &[u8]) -> Result<Self, MvccError> {
        if bytes.len() < MAGIC.len() + 4 + 4 + 4 {
            return Err(MvccError::Corrupt("two-phase record is too short".into()));
        }
        if &bytes[..MAGIC.len()] != MAGIC {
            return Err(MvccError::Corrupt("bad two-phase record magic".into()));
        }
        let body = &bytes[..bytes.len() - 4];
        let stored_crc = u32::from_le_bytes([
            bytes[bytes.len() - 4],
            bytes[bytes.len() - 3],
            bytes[bytes.len() - 2],
            bytes[bytes.len() - 1],
        ]);
        if crc32c(body) != stored_crc {
            return Err(MvccError::Corrupt("two-phase record CRC mismatch".into()));
        }

        let mut cursor = MAGIC.len();
        let count = read_u32(body, &mut cursor)? as usize;
        if count == 0 || count > body.len() / 4 {
            return Err(MvccError::Corrupt("invalid two-phase xid count".into()));
        }
        let mut xids = Vec::with_capacity(count);
        for _ in 0..count {
            xids.push(TransactionId::from_u32(read_u32(body, &mut cursor)?));
        }
        let gid_len = read_u32(body, &mut cursor)? as usize;
        if cursor + gid_len != body.len() {
            return Err(MvccError::Corrupt(
                "two-phase record has trailing or missing bytes".into(),
            ));
        }
        let gid = std::str::from_utf8(&body[cursor..])
            .map_err(|_| MvccError::Corrupt("two-phase GID is not UTF-8".into()))?;
        Self::new(gid.to_string(), xids)
    }
}

fn read_u32(bytes: &[u8], cursor: &mut usize) -> Result<u32, MvccError> {
    let end = cursor
        .checked_add(4)
        .ok_or_else(|| MvccError::Corrupt("two-phase record length overflow".into()))?;
    let slice = bytes
        .get(*cursor..end)
        .ok_or_else(|| MvccError::Corrupt("two-phase record is truncated".into()))?;
    *cursor = end;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Prepared transaction records, optionally backed by a directory.
#[derive(Debug)]
pub struct TwoPhaseStore {
    dir: Option<PathBuf>,
    entries: Mutex<BTreeMap<String, PreparedTransaction>>,
}

impl TwoPhaseStore {
    /// Creates an empty in-memory store.
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            dir: None,
            entries: Mutex::new(BTreeMap::new()),
        }
    }

    /// Opens (or creates) a directory and loads every valid prepared record.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::DuplicateGid`] when two records share a GID,
    /// [`MvccError::Corrupt`] for a damaged record, and [`MvccError::Io`] for
    /// directory errors.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, MvccError> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;
        let mut entries = BTreeMap::new();
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_file()
                && path
                    .file_name()
                    .map(|name| name.to_string_lossy().ends_with(SUFFIX))
                    .unwrap_or(false)
            {
                paths.push(path);
            }
        }
        paths.sort();
        for path in paths {
            let mut bytes = Vec::new();
            File::open(&path)?.read_to_end(&mut bytes)?;
            let record = PreparedTransaction::decode(&bytes)?;
            if entries.contains_key(record.gid()) {
                return Err(MvccError::DuplicateGid(record.gid().to_string()));
            }
            entries.insert(record.gid().to_string(), record);
        }
        Ok(Self {
            dir: Some(dir),
            entries: Mutex::new(entries),
        })
    }

    /// Returns the directory backing this store, if any.
    #[must_use]
    pub fn directory(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// Persists `record` and makes it visible.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::DuplicateGid`] when the GID is already prepared and
    /// [`MvccError::Io`] when the file cannot be written.
    pub fn prepare(&self, record: PreparedTransaction) -> Result<(), MvccError> {
        let mut entries = crate::lock(&self.entries);
        if entries.contains_key(record.gid()) {
            return Err(MvccError::DuplicateGid(record.gid().to_string()));
        }
        if let Some(dir) = &self.dir {
            persist(dir, &record)?;
        }
        entries.insert(record.gid().to_string(), record);
        Ok(())
    }

    /// Removes a prepared record after a successful commit.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Io`] when the state file cannot be removed.
    pub fn commit(&self, gid: &str) -> Result<Option<PreparedTransaction>, MvccError> {
        self.remove(gid)
    }

    /// Removes a prepared record after a rollback.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Io`] when the state file cannot be removed.
    pub fn rollback(&self, gid: &str) -> Result<Option<PreparedTransaction>, MvccError> {
        self.remove(gid)
    }

    fn remove(&self, gid: &str) -> Result<Option<PreparedTransaction>, MvccError> {
        let mut entries = crate::lock(&self.entries);
        let record = entries.remove(gid);
        if let Some(record) = &record
            && let Some(dir) = &self.dir
        {
            let path = dir.join(record.file_name());
            match std::fs::remove_file(&path) {
                Ok(()) => sync_directory(dir)?,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(MvccError::Io(err)),
            }
        }
        Ok(record)
    }

    /// Looks up a prepared record by GID.
    #[must_use]
    pub fn get(&self, gid: &str) -> Option<PreparedTransaction> {
        crate::lock(&self.entries).get(gid).cloned()
    }

    /// Returns every prepared record, ordered by GID.
    #[must_use]
    pub fn recover(&self) -> Vec<PreparedTransaction> {
        crate::lock(&self.entries).values().cloned().collect()
    }

    /// Returns the prepared GIDs.
    #[must_use]
    pub fn gids(&self) -> Vec<String> {
        crate::lock(&self.entries).keys().cloned().collect()
    }

    /// Returns the number of prepared transactions.
    #[must_use]
    pub fn len(&self) -> usize {
        crate::lock(&self.entries).len()
    }

    /// Returns `true` when nothing is prepared.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn persist(dir: &Path, record: &PreparedTransaction) -> Result<(), MvccError> {
    let final_path = dir.join(record.file_name());
    let temp_path = dir.join(format!(".{}.tmp", record.file_name()));
    let bytes = record.encode();
    {
        let mut file = File::create(&temp_path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    std::fs::rename(&temp_path, &final_path)?;
    sync_directory(dir)
}

fn sync_directory(dir: &Path) -> Result<(), MvccError> {
    File::open(dir)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{MAX_GID_LEN, PreparedTransaction, TwoPhaseStore};
    use crate::error::MvccError;
    use crate::xid::TransactionId;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn xid(raw: u32) -> TransactionId {
        TransactionId::from_u32(raw)
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "rusty_mvcc_{prefix}_{}_{sequence}_{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn record_encoding_roundtrips() {
        let record = PreparedTransaction::new("gid-1", vec![xid(11), xid(10)]).unwrap();
        assert_eq!(record.xid(), xid(10));
        assert_eq!(record.xids(), &[xid(10), xid(11)]);
        let encoded = record.encode();
        assert_eq!(PreparedTransaction::decode(&encoded).unwrap(), record);
    }

    #[test]
    fn record_rejects_bad_input() {
        assert!(matches!(
            PreparedTransaction::new("", vec![xid(10)]),
            Err(MvccError::Corrupt(_))
        ));
        assert!(matches!(
            PreparedTransaction::new("x".repeat(MAX_GID_LEN + 1), vec![xid(10)]),
            Err(MvccError::Corrupt(_))
        ));
        assert!(matches!(
            PreparedTransaction::new("gid", vec![]),
            Err(MvccError::InvalidXid(_))
        ));
    }

    #[test]
    fn persistence_across_reopen() {
        let dir = TempDir::new("twophase_reopen");
        {
            let store = TwoPhaseStore::open(dir.path()).unwrap();
            store
                .prepare(PreparedTransaction::new("alpha", vec![xid(10), xid(11)]).unwrap())
                .unwrap();
            store
                .prepare(PreparedTransaction::new("beta", vec![xid(20)]).unwrap())
                .unwrap();
            assert_eq!(store.len(), 2);
        }
        let store = TwoPhaseStore::open(dir.path()).unwrap();
        assert_eq!(store.gids(), vec!["alpha".to_string(), "beta".to_string()]);
        assert_eq!(store.get("alpha").unwrap().xids(), &[xid(10), xid(11)]);
        assert_eq!(store.recover().len(), 2);
    }

    #[test]
    fn duplicate_gid_is_rejected() {
        let store = TwoPhaseStore::in_memory();
        store
            .prepare(PreparedTransaction::new("same", vec![xid(10)]).unwrap())
            .unwrap();
        let err = store
            .prepare(PreparedTransaction::new("same", vec![xid(11)]).unwrap())
            .unwrap_err();
        assert!(matches!(err, MvccError::DuplicateGid(ref gid) if gid == "same"));
        assert!(err.to_string().contains("42710"));
    }

    #[test]
    fn commit_removes_the_state_file() {
        let dir = TempDir::new("twophase_commit");
        let store = TwoPhaseStore::open(dir.path()).unwrap();
        store
            .prepare(PreparedTransaction::new("gid", vec![xid(10)]).unwrap())
            .unwrap();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        let removed = store.commit("gid").unwrap();
        assert_eq!(removed.unwrap().gid(), "gid");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        assert!(store.commit("gid").unwrap().is_none());
    }

    #[test]
    fn rollback_removes_the_state_file() {
        let dir = TempDir::new("twophase_rollback");
        let store = TwoPhaseStore::open(dir.path()).unwrap();
        store
            .prepare(PreparedTransaction::new("gid", vec![xid(10)]).unwrap())
            .unwrap();
        assert!(store.rollback("gid").unwrap().is_some());
        assert!(TwoPhaseStore::open(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn corrupt_crc_is_reported_on_reopen() {
        let dir = TempDir::new("twophase_crc");
        {
            let store = TwoPhaseStore::open(dir.path()).unwrap();
            store
                .prepare(PreparedTransaction::new("gid", vec![xid(10)]).unwrap())
                .unwrap();
        }
        let path = std::fs::read_dir(dir.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        std::fs::write(&path, bytes).unwrap();
        assert!(matches!(
            TwoPhaseStore::open(dir.path()),
            Err(MvccError::Corrupt(_))
        ));
    }

    #[test]
    fn concurrent_prepare_and_commit() {
        let dir = TempDir::new("twophase_concurrent");
        let store = Arc::new(TwoPhaseStore::open(dir.path()).unwrap());
        let mut joins = Vec::new();
        for thread in 0..8u32 {
            let store = Arc::clone(&store);
            joins.push(std::thread::spawn(move || {
                for index in 0..20u32 {
                    let xid = xid(thread * 1000 + index + 10);
                    let gid = format!("gid-{thread}-{index}");
                    store
                        .prepare(PreparedTransaction::new(gid.clone(), vec![xid]).unwrap())
                        .unwrap();
                    assert!(store.get(&gid).is_some());
                    store.commit(&gid).unwrap();
                }
            }));
        }
        for join in joins {
            join.join().unwrap();
        }
        assert!(store.is_empty());
    }

    #[test]
    fn duplicate_gid_on_disk_is_reported() {
        let dir = TempDir::new("twophase_dup_disk");
        {
            let store = TwoPhaseStore::open(dir.path()).unwrap();
            store
                .prepare(PreparedTransaction::new("same", vec![xid(10)]).unwrap())
                .unwrap();
            store
                .prepare(PreparedTransaction::new("same", vec![xid(11)]).unwrap())
                .unwrap_err();
        }
        // Forge a second file with the same GID but a different xid.
        let record = PreparedTransaction::new("same", vec![xid(12)]).unwrap();
        let path = dir.path().join(record.file_name());
        std::fs::write(path, record.encode()).unwrap();
        assert!(matches!(
            TwoPhaseStore::open(dir.path()),
            Err(MvccError::DuplicateGid(_))
        ));
    }
}
