//! Durable prepared-transaction registry.
//!
//! [`PreparedTransactions`] adds server metadata on top of
//! [`rusty_mvcc::twophase::TwoPhaseStore`], which persists the GID and the
//! participating xids. The metadata records the isolation level, the relations
//! whose locks the prepared transaction holds (so table locks can be
//! re-acquired after a restart) and the preparation time. It lives next to the
//! xid files and is rewritten atomically after every change.
//!
//! A prepared transaction's xids stay in progress in the commit log for as
//! long as the record exists, so snapshots keep treating them as running.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_mvcc::twophase::{PreparedTransaction, TwoPhaseStore};

use crate::error::TxnError;
use crate::isolation::IsolationLevel;
use crate::lock::LockMode;

/// File name of the metadata beside the two-phase xid records.
const META_FILE: &str = "rusty.meta";
/// Header of the metadata file.
const META_HEADER: &str = "RUSTY2PCMETA1";

/// One prepared transaction as the server sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedEntry {
    /// Global transaction identifier.
    pub gid: String,
    /// Top-level transaction id.
    pub xid: u32,
    /// Relations whose heavyweight locks the transaction holds, with their
    /// modes.
    pub relations: BTreeMap<u32, LockMode>,
    /// Isolation level the transaction ran at.
    pub isolation: IsolationLevel,
    /// Preparation time in seconds since the Unix epoch.
    pub prepared_at: u64,
    /// Session user that prepared the transaction.
    pub owner: String,
    /// Database the transaction ran in.
    pub database: String,
}

impl PreparedEntry {
    /// Creates an entry prepared now.
    #[must_use]
    pub fn new(gid: impl Into<String>, xid: u32, isolation: IsolationLevel) -> Self {
        Self {
            gid: gid.into(),
            xid,
            relations: BTreeMap::new(),
            isolation,
            prepared_at: now_seconds(),
            owner: String::new(),
            database: String::new(),
        }
    }

    /// Adds a locked relation.
    #[must_use]
    pub fn with_relation(mut self, relation: u32, mode: LockMode) -> Self {
        self.relations.insert(relation, mode);
        self
    }

    /// Records the session user that prepared the transaction.
    #[must_use]
    pub fn with_owner(mut self, owner: impl Into<String>) -> Self {
        self.owner = owner.into();
        self
    }

    /// Records the database the transaction ran in.
    #[must_use]
    pub fn with_database(mut self, database: impl Into<String>) -> Self {
        self.database = database.into();
        self
    }
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'%' | b'\t' | b'\n' | b'\r' => out.push_str(&format!("%{byte:02X}")),
            0x20..=0x7e => out.push(char::from(byte)),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn unescape(text: &str) -> Result<String, TxnError> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = text
                .get(index + 1..index + 3)
                .ok_or_else(|| TxnError::Corrupt("truncated metadata escape".into()))?;
            let value = u8::from_str_radix(hex, 16)
                .map_err(|_| TxnError::Corrupt("bad metadata escape".into()))?;
            out.push(value);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).map_err(|_| TxnError::Corrupt("metadata is not UTF-8".into()))
}

/// Shared registry of prepared transactions.
#[derive(Debug)]
pub struct PreparedTransactions {
    store: TwoPhaseStore,
    entries: Mutex<BTreeMap<String, PreparedEntry>>,
    meta_path: Option<PathBuf>,
    directory: Option<PathBuf>,
}

impl PreparedTransactions {
    /// Creates an in-memory registry for tests and servers without a data
    /// directory.
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            store: TwoPhaseStore::in_memory(),
            entries: Mutex::new(BTreeMap::new()),
            meta_path: None,
            directory: None,
        }
    }

    /// Opens a registry backed by `directory` (normally `PGDATA/pg_twophase`).
    ///
    /// Records left by a previous run are loaded.
    ///
    /// # Errors
    ///
    /// Returns [`TxnError`] when the directory or a record cannot be read.
    pub fn open(directory: impl AsRef<Path>) -> Result<Self, TxnError> {
        let directory = directory.as_ref().to_path_buf();
        fs::create_dir_all(&directory)?;
        let store = TwoPhaseStore::open(&directory)?;
        let meta_path = directory.join(META_FILE);
        let mut entries: BTreeMap<String, PreparedEntry> = if meta_path.exists() {
            let text = fs::read_to_string(&meta_path)?;
            parse_metadata(&text)?
        } else {
            BTreeMap::new()
        };
        // The xid records are authoritative: drop stale metadata and give
        // records without metadata a minimal entry.
        let gids = store.gids();
        entries.retain(|gid, _| gids.iter().any(|known| known == gid));
        for gid in gids {
            entries.entry(gid.clone()).or_insert_with(|| {
                let xid = store
                    .get(&gid)
                    .map(|record| record.xid().as_u32())
                    .unwrap_or(0);
                PreparedEntry::new(gid, xid, IsolationLevel::ReadCommitted)
            });
        }
        Ok(Self {
            store,
            entries: Mutex::new(entries),
            meta_path: Some(meta_path),
            directory: Some(directory),
        })
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, PreparedEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Persists the metadata map, if this registry is file-backed.
    fn persist(&self, entries: &BTreeMap<String, PreparedEntry>) -> Result<(), TxnError> {
        let Some(path) = &self.meta_path else {
            return Ok(());
        };
        let mut text = String::from(META_HEADER);
        text.push('\n');
        for entry in entries.values() {
            let relations = entry
                .relations
                .iter()
                .map(|(relation, mode)| format!("{relation}:{}", mode.code()))
                .collect::<Vec<_>>()
                .join(",");
            text.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                escape(&entry.gid),
                entry.xid,
                entry.isolation.name(),
                entry.prepared_at,
                relations,
                escape(&entry.owner),
                escape(&entry.database)
            ));
        }
        let temporary = path.with_extension("meta.tmp");
        {
            let mut file = fs::File::create(&temporary)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
        }
        fs::rename(&temporary, path)?;
        if let Some(directory) = &self.directory {
            fs::File::open(directory)?.sync_all()?;
        }
        Ok(())
    }

    /// Records and persists a prepared transaction.
    ///
    /// # Errors
    ///
    /// Returns [`TxnError::DuplicateGid`] when the GID is in use and
    /// [`TxnError`] when the state cannot be written.
    pub fn prepare(&self, entry: PreparedEntry) -> Result<(), TxnError> {
        let mut entries = self.entries();
        if entries.contains_key(&entry.gid) {
            return Err(TxnError::DuplicateGid(entry.gid));
        }
        let record = PreparedTransaction::new(
            entry.gid.clone(),
            vec![rusty_mvcc::xid::TransactionId::from_u32(entry.xid)],
        )?;
        self.store.prepare(record)?;
        entries.insert(entry.gid.clone(), entry);
        self.persist(&entries)
    }

    /// Resolves a prepared transaction, returning its entry.
    fn finish(&self, gid: &str, commit: bool) -> Result<PreparedEntry, TxnError> {
        let mut entries = self.entries();
        if !entries.contains_key(gid) {
            return Err(TxnError::UnknownGid(gid.to_owned()));
        }
        let removed = if commit {
            self.store.commit(gid)?
        } else {
            self.store.rollback(gid)?
        };
        if removed.is_none() {
            return Err(TxnError::UnknownGid(gid.to_owned()));
        }
        let entry = entries
            .remove(gid)
            .ok_or_else(|| TxnError::UnknownGid(gid.to_owned()))?;
        self.persist(&entries)?;
        Ok(entry)
    }

    /// Removes a prepared transaction because it committed.
    ///
    /// # Errors
    ///
    /// Returns [`TxnError::UnknownGid`] when the GID does not exist.
    pub fn commit(&self, gid: &str) -> Result<PreparedEntry, TxnError> {
        self.finish(gid, true)
    }

    /// Removes a prepared transaction because it rolled back.
    ///
    /// # Errors
    ///
    /// Returns [`TxnError::UnknownGid`] when the GID does not exist.
    pub fn rollback(&self, gid: &str) -> Result<PreparedEntry, TxnError> {
        self.finish(gid, false)
    }

    /// Looks up a prepared transaction.
    #[must_use]
    pub fn get(&self, gid: &str) -> Option<PreparedEntry> {
        self.entries().get(gid).cloned()
    }

    /// Returns every prepared transaction, ordered by GID.
    #[must_use]
    pub fn list(&self) -> Vec<PreparedEntry> {
        self.entries().values().cloned().collect()
    }

    /// Returns the prepared transactions found at startup, for recovery.
    #[must_use]
    pub fn recover(&self) -> Vec<PreparedEntry> {
        self.list()
    }

    /// Returns the entry prepared with `xid`, if any.
    #[must_use]
    pub fn find_by_xid(&self, xid: u32) -> Option<PreparedEntry> {
        self.entries()
            .values()
            .find(|entry| entry.xid == xid)
            .cloned()
    }

    /// Number of prepared transactions.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries().len()
    }

    /// Whether no transaction is prepared.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries().is_empty()
    }

    /// The backing directory, if file-backed.
    #[must_use]
    pub fn directory(&self) -> Option<&Path> {
        self.directory.as_deref()
    }
}

fn parse_metadata(text: &str) -> Result<BTreeMap<String, PreparedEntry>, TxnError> {
    let mut lines = text.lines();
    match lines.next() {
        Some(header) if header == META_HEADER => {}
        _ => return Err(TxnError::Corrupt("bad prepared metadata header".into())),
    }
    let mut entries = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() != 5 && fields.len() != 7 {
            return Err(TxnError::Corrupt(format!(
                "prepared metadata line has {} fields",
                fields.len()
            )));
        }
        let gid = unescape(fields[0])?;
        let xid = fields[1]
            .parse::<u32>()
            .map_err(|_| TxnError::Corrupt("bad prepared xid".into()))?;
        let isolation = IsolationLevel::parse(fields[2])
            .ok_or_else(|| TxnError::Corrupt("bad prepared isolation level".into()))?;
        let prepared_at = fields[3]
            .parse::<u64>()
            .map_err(|_| TxnError::Corrupt("bad prepared timestamp".into()))?;
        let relations: BTreeMap<u32, LockMode> = if fields[4].is_empty() {
            BTreeMap::new()
        } else {
            fields[4]
                .split(',')
                .map(|raw| {
                    let (relation, mode) = raw
                        .split_once(':')
                        .ok_or_else(|| TxnError::Corrupt("bad prepared relation entry".into()))?;
                    let relation = relation
                        .parse::<u32>()
                        .map_err(|_| TxnError::Corrupt("bad prepared relation id".into()))?;
                    let mode = mode
                        .parse::<u8>()
                        .ok()
                        .and_then(LockMode::from_code)
                        .ok_or_else(|| TxnError::Corrupt("bad prepared lock mode".into()))?;
                    Ok((relation, mode))
                })
                .collect::<Result<_, TxnError>>()?
        };
        let owner = fields
            .get(5)
            .map(|value| unescape(value))
            .transpose()?
            .unwrap_or_default();
        let database = fields
            .get(6)
            .map(|value| unescape(value))
            .transpose()?
            .unwrap_or_default();
        entries.insert(
            gid.clone(),
            PreparedEntry {
                gid,
                xid,
                relations,
                isolation,
                prepared_at,
                owner,
                database,
            },
        );
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::{PreparedEntry, PreparedTransactions};
    use crate::error::TxnError;
    use crate::isolation::IsolationLevel;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir() -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rusty_txn_2pc_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn prepare_survives_reopen() {
        let dir = temp_dir();
        {
            let registry = PreparedTransactions::open(&dir).unwrap();
            registry
                .prepare(
                    PreparedEntry::new("gid-1", 42, IsolationLevel::Serializable)
                        .with_relation(16384, crate::lock::LockMode::AccessExclusive),
                )
                .unwrap();
            assert_eq!(registry.len(), 1);
        }
        let registry = PreparedTransactions::open(&dir).unwrap();
        let recovered = registry.recover();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].gid, "gid-1");
        assert_eq!(recovered[0].xid, 42);
        assert_eq!(recovered[0].isolation, IsolationLevel::Serializable);
        assert_eq!(
            recovered[0].relations.get(&16384),
            Some(&crate::lock::LockMode::AccessExclusive)
        );
        assert!(registry.find_by_xid(42).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_and_rollback_remove_the_record() {
        let dir = temp_dir();
        let registry = PreparedTransactions::open(&dir).unwrap();
        registry
            .prepare(PreparedEntry::new("a", 10, IsolationLevel::ReadCommitted))
            .unwrap();
        registry
            .prepare(PreparedEntry::new("b", 11, IsolationLevel::ReadCommitted))
            .unwrap();
        assert_eq!(registry.commit("a").unwrap().xid, 10);
        assert_eq!(registry.rollback("b").unwrap().xid, 11);
        assert!(registry.is_empty());
        drop(registry);
        let registry = PreparedTransactions::open(&dir).unwrap();
        assert!(registry.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_and_unknown_gids_are_errors() {
        let registry = PreparedTransactions::in_memory();
        registry
            .prepare(PreparedEntry::new("g", 10, IsolationLevel::ReadCommitted))
            .unwrap();
        assert!(matches!(
            registry.prepare(PreparedEntry::new("g", 11, IsolationLevel::ReadCommitted)),
            Err(TxnError::DuplicateGid(_))
        ));
        assert!(matches!(
            registry.commit("missing"),
            Err(TxnError::UnknownGid(_))
        ));
        assert!(matches!(
            registry.rollback("missing"),
            Err(TxnError::UnknownGid(_))
        ));
    }

    #[test]
    fn gids_with_separators_round_trip() {
        let dir = temp_dir();
        let gid = "weird\tgid%\nwith spaces";
        {
            let registry = PreparedTransactions::open(&dir).unwrap();
            registry
                .prepare(PreparedEntry::new(gid, 7, IsolationLevel::RepeatableRead))
                .unwrap();
        }
        let registry = PreparedTransactions::open(&dir).unwrap();
        assert_eq!(registry.get(gid).expect("gid survives").xid, 7);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
