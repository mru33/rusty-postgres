//! Replication origins.
//!
//! An origin names an upstream node and tracks how far its changes have been
//! applied locally (`local_lsn`) and how far the upstream had progressed
//! (`remote_lsn`).  [`OriginCatalog`] persists origins in one CRC-checked file
//! replaced atomically; [`OriginSession`] reproduces PostgreSQL's
//! `origin_session_setup` / `origin_session_reset` and lets an apply worker
//! record progress at each commit.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use rusty_storage::crc32c;
use rusty_wal::Lsn;

use crate::error::ReplicationError;

/// File name of the persisted origin catalog.
pub const ORIGIN_FILE: &str = "pg_replication_origin";

/// Longest accepted origin name, matching PostgreSQL's `MAX_RONAME_LEN`.
pub const MAX_ORIGIN_NAME_LEN: usize = 512;

const ORIGIN_MAGIC: [u8; 8] = *b"RPORIG01";
const ORIGIN_VERSION: u32 = 1;

/// One persisted replication origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplicationOrigin {
    /// Numeric origin identifier.
    pub oid: u32,
    /// Origin name.
    pub name: String,
    /// LSN applied locally.
    pub local_lsn: Lsn,
    /// LSN reached on the origin.
    pub remote_lsn: Lsn,
}

impl ReplicationOrigin {
    /// Creates an origin at the start of the WAL.
    pub fn new(oid: u32, name: impl Into<String>) -> Self {
        Self {
            oid,
            name: name.into(),
            local_lsn: Lsn::ZERO,
            remote_lsn: Lsn::ZERO,
        }
    }
}

/// A directory holding the persisted origin catalog.
#[derive(Clone, Debug)]
pub struct OriginCatalog {
    dir: PathBuf,
}

impl OriginCatalog {
    /// Opens (but does not create) a catalog directory.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The catalog directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Path of the catalog file.
    pub fn path(&self) -> PathBuf {
        self.dir.join(ORIGIN_FILE)
    }

    /// Loads every origin; a missing file is an empty catalog.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::Corrupt`] when the CRC or layout is wrong.
    pub fn list(&self) -> Result<Vec<ReplicationOrigin>, ReplicationError> {
        let bytes = match fs::read(self.path()) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(ReplicationError::Io(err)),
        };
        if bytes.len() < 4 {
            return Err(ReplicationError::corrupt("origin catalog is truncated"));
        }
        let (body, crc_bytes) = bytes.split_at(bytes.len() - 4);
        let stored = u32::from_le_bytes(
            crc_bytes
                .try_into()
                .map_err(|_| ReplicationError::corrupt("origin checksum is truncated"))?,
        );
        let computed = crc32c(body);
        if stored != computed {
            return Err(ReplicationError::corrupt(format!(
                "origin catalog checksum mismatch: stored {stored:#010X}, computed {computed:#010X}"
            )));
        }
        let mut cursor = Cursor::new(body);
        if cursor.take(8)? != ORIGIN_MAGIC {
            return Err(ReplicationError::corrupt(
                "origin catalog magic does not match",
            ));
        }
        let version = cursor.u32()?;
        if version != ORIGIN_VERSION {
            return Err(ReplicationError::corrupt(format!(
                "unsupported origin catalog version {version}"
            )));
        }
        let count = cursor.u32()? as usize;
        let mut origins = Vec::with_capacity(count.min(1024));
        for _ in 0..count {
            let oid = cursor.u32()?;
            let name = cursor.string(MAX_ORIGIN_NAME_LEN)?;
            let local_lsn = Lsn::new(cursor.u64()?);
            let remote_lsn = Lsn::new(cursor.u64()?);
            origins.push(ReplicationOrigin {
                oid,
                name,
                local_lsn,
                remote_lsn,
            });
        }
        cursor.finish()?;
        Ok(origins)
    }

    /// Writes the whole catalog atomically.
    ///
    /// # Errors
    ///
    /// Propagates I/O errors and rejects over-long names.
    pub fn save_all(&self, origins: &[ReplicationOrigin]) -> Result<(), ReplicationError> {
        fs::create_dir_all(&self.dir)?;
        let mut body = Vec::new();
        body.extend_from_slice(&ORIGIN_MAGIC);
        body.extend_from_slice(&ORIGIN_VERSION.to_le_bytes());
        let count = u32::try_from(origins.len())
            .map_err(|_| ReplicationError::Config("too many origins".to_owned()))?;
        body.extend_from_slice(&count.to_le_bytes());
        for origin in origins {
            if origin.name.is_empty() || origin.name.len() > MAX_ORIGIN_NAME_LEN {
                return Err(ReplicationError::InvalidName(origin.name.clone()));
            }
            body.extend_from_slice(&origin.oid.to_le_bytes());
            body.extend_from_slice(&(origin.name.len() as u16).to_le_bytes());
            body.extend_from_slice(origin.name.as_bytes());
            body.extend_from_slice(&origin.local_lsn.as_u64().to_le_bytes());
            body.extend_from_slice(&origin.remote_lsn.as_u64().to_le_bytes());
        }
        let crc = crc32c(&body);
        body.extend_from_slice(&crc.to_le_bytes());
        let path = self.path();
        let tmp = path.with_extension("tmp");
        {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(&body)?;
            file.sync_all()?;
        }
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// Loads one origin.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::OriginNotFound`] when absent.
    pub fn load(&self, name: &str) -> Result<ReplicationOrigin, ReplicationError> {
        self.list()?
            .into_iter()
            .find(|origin| origin.name == name)
            .ok_or_else(|| ReplicationError::OriginNotFound(name.to_owned()))
    }

    /// Registers a new origin at the start of the WAL.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::OriginExists`] for a duplicate name or OID.
    pub fn create(&self, name: &str, oid: u32) -> Result<ReplicationOrigin, ReplicationError> {
        let mut origins = self.list()?;
        if origins
            .iter()
            .any(|origin| origin.name == name || origin.oid == oid)
        {
            return Err(ReplicationError::OriginExists(name.to_owned()));
        }
        let origin = ReplicationOrigin::new(oid, name);
        origins.push(origin.clone());
        origins.sort_by(|left, right| left.name.cmp(&right.name));
        self.save_all(&origins)?;
        Ok(origin)
    }

    /// Removes an origin.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::OriginNotFound`] when absent.
    pub fn drop_origin(&self, name: &str) -> Result<(), ReplicationError> {
        let mut origins = self.list()?;
        let before = origins.len();
        origins.retain(|origin| origin.name != name);
        if origins.len() == before {
            return Err(ReplicationError::OriginNotFound(name.to_owned()));
        }
        self.save_all(&origins)
    }

    /// Advances an origin's local and remote positions.
    ///
    /// Positions are monotonic; a smaller value is rejected.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::OriginNotFound`] for an unknown origin and
    /// [`ReplicationError::InvalidLsn`] when a position would move backwards.
    pub fn origin_advance(
        &self,
        name: &str,
        remote_lsn: Lsn,
        local_lsn: Lsn,
    ) -> Result<ReplicationOrigin, ReplicationError> {
        let mut origins = self.list()?;
        let origin = origins
            .iter_mut()
            .find(|origin| origin.name == name)
            .ok_or_else(|| ReplicationError::OriginNotFound(name.to_owned()))?;
        if remote_lsn < origin.remote_lsn || local_lsn < origin.local_lsn {
            return Err(ReplicationError::InvalidLsn(remote_lsn.min(local_lsn)));
        }
        origin.remote_lsn = remote_lsn;
        origin.local_lsn = local_lsn;
        let updated = origin.clone();
        self.save_all(&origins)?;
        Ok(updated)
    }

    /// The remote LSN an origin has reached.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::OriginNotFound`] when absent.
    pub fn origin_progress(&self, name: &str) -> Result<Lsn, ReplicationError> {
        Ok(self.load(name)?.remote_lsn)
    }

    /// The local LSN an origin has reached.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::OriginNotFound`] when absent.
    pub fn origin_progress_local(&self, name: &str) -> Result<Lsn, ReplicationError> {
        Ok(self.load(name)?.local_lsn)
    }
}

/// A per-connection origin session.
///
/// Mirrors `origin_session_setup` / `origin_session_reset`: progress is only
/// recorded while an origin is active.
#[derive(Clone, Debug)]
pub struct OriginSession {
    catalog: OriginCatalog,
    active: Option<String>,
}

impl OriginSession {
    /// Creates a session with no active origin.
    pub fn new(catalog: OriginCatalog) -> Self {
        Self {
            catalog,
            active: None,
        }
    }

    /// The catalog used by this session.
    pub fn catalog(&self) -> &OriginCatalog {
        &self.catalog
    }

    /// `origin_session_setup`: makes `name` the active origin.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::OriginNotFound`] when the origin is absent.
    pub fn origin_session_setup(&mut self, name: &str) -> Result<(), ReplicationError> {
        self.catalog.load(name)?;
        self.active = Some(name.to_owned());
        Ok(())
    }

    /// `origin_session_reset`: clears the active origin.
    pub fn origin_session_reset(&mut self) {
        self.active = None;
    }

    /// The active origin, if any.
    pub fn active_origin(&self) -> Option<&str> {
        self.active.as_deref()
    }

    /// Records progress for the active origin at a commit.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::Config`] without an active origin and
    /// propagates catalog errors.
    pub fn record(&self, remote_lsn: Lsn, local_lsn: Lsn) -> Result<Lsn, ReplicationError> {
        let name = self.active.as_deref().ok_or_else(|| {
            ReplicationError::Config("no replication origin session is active".to_owned())
        })?;
        let origin = self.catalog.origin_advance(name, remote_lsn, local_lsn)?;
        Ok(origin.remote_lsn)
    }
}

struct Cursor<'a> {
    data: &'a [u8],
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], ReplicationError> {
        if self.data.len() < len {
            return Err(ReplicationError::corrupt("origin catalog is truncated"));
        }
        let (head, tail) = self.data.split_at(len);
        self.data = tail;
        Ok(head)
    }

    fn u32(&mut self) -> Result<u32, ReplicationError> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| ReplicationError::corrupt("truncated u32"))?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn u64(&mut self) -> Result<u64, ReplicationError> {
        let bytes: [u8; 8] = self
            .take(8)?
            .try_into()
            .map_err(|_| ReplicationError::corrupt("truncated u64"))?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn string(&mut self, max: usize) -> Result<String, ReplicationError> {
        let len = self.u16_le()? as usize;
        if len > max {
            return Err(ReplicationError::corrupt("origin name is too long"));
        }
        let bytes = self.take(len)?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| ReplicationError::corrupt("origin name is not UTF-8"))
    }

    fn u16_le(&mut self) -> Result<u16, ReplicationError> {
        let bytes: [u8; 2] = self
            .take(2)?
            .try_into()
            .map_err(|_| ReplicationError::corrupt("truncated u16"))?;
        Ok(u16::from_le_bytes(bytes))
    }

    fn finish(&self) -> Result<(), ReplicationError> {
        if self.data.is_empty() {
            Ok(())
        } else {
            Err(ReplicationError::corrupt(
                "trailing bytes in origin catalog",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use rusty_wal::Lsn;

    use super::{OriginCatalog, OriginSession};
    use crate::error::ReplicationError;
    use crate::test_support::TempDir;

    fn catalog(dir: &TempDir) -> OriginCatalog {
        OriginCatalog::new(dir.path().join("pg_replorigin"))
    }

    #[test]
    fn create_list_and_load_origins() {
        let dir = TempDir::new("origin_create");
        let catalog = catalog(&dir);
        assert!(catalog.list().unwrap().is_empty());
        let origin = catalog.create("node-a", 1).unwrap();
        assert_eq!(origin.oid, 1);
        assert_eq!(origin.local_lsn, Lsn::ZERO);
        catalog.create("node-b", 2).unwrap();
        assert_eq!(catalog.list().unwrap().len(), 2);
        assert_eq!(catalog.load("node-a").unwrap(), origin);
        assert!(matches!(
            catalog.load("missing"),
            Err(ReplicationError::OriginNotFound(_))
        ));
    }

    #[test]
    fn duplicate_origins_are_rejected() {
        let dir = TempDir::new("origin_duplicate");
        let catalog = catalog(&dir);
        catalog.create("node-a", 1).unwrap();
        assert!(matches!(
            catalog.create("node-a", 2),
            Err(ReplicationError::OriginExists(_))
        ));
        assert!(matches!(
            catalog.create("node-b", 1),
            Err(ReplicationError::OriginExists(_))
        ));
    }

    #[test]
    fn advance_and_progress_persist() {
        let dir = TempDir::new("origin_advance");
        let catalog = catalog(&dir);
        catalog.create("node-a", 1).unwrap();
        catalog
            .origin_advance("node-a", Lsn::new(100), Lsn::new(80))
            .unwrap();
        assert_eq!(catalog.origin_progress("node-a").unwrap(), Lsn::new(100));
        assert_eq!(
            catalog.origin_progress_local("node-a").unwrap(),
            Lsn::new(80)
        );
        // Reload from disk.
        let reloaded = OriginCatalog::new(catalog.dir());
        assert_eq!(reloaded.origin_progress("node-a").unwrap(), Lsn::new(100));
        assert!(matches!(
            catalog.origin_advance("node-a", Lsn::new(50), Lsn::new(80)),
            Err(ReplicationError::InvalidLsn(_))
        ));
    }

    #[test]
    fn session_setup_records_and_resets() {
        let dir = TempDir::new("origin_session");
        let catalog = catalog(&dir);
        catalog.create("node-a", 1).unwrap();
        let mut session = OriginSession::new(catalog.clone());
        assert!(session.record(Lsn::new(1), Lsn::new(1)).is_err());
        session.origin_session_setup("node-a").unwrap();
        assert_eq!(session.active_origin(), Some("node-a"));
        assert_eq!(
            session.record(Lsn::new(10), Lsn::new(9)).unwrap(),
            Lsn::new(10)
        );
        assert_eq!(catalog.origin_progress("node-a").unwrap(), Lsn::new(10));
        session.origin_session_reset();
        assert_eq!(session.active_origin(), None);
        assert!(session.record(Lsn::new(20), Lsn::new(20)).is_err());
    }

    #[test]
    fn corrupted_catalog_is_rejected() {
        let dir = TempDir::new("origin_corrupt");
        let catalog = catalog(&dir);
        catalog.create("node-a", 1).unwrap();
        let path = catalog.path();
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        std::fs::write(&path, bytes).unwrap();
        assert!(catalog.list().unwrap_err().is_corrupt());
    }

    #[test]
    fn drop_removes_the_origin() {
        let dir = TempDir::new("origin_drop");
        let catalog = catalog(&dir);
        catalog.create("node-a", 1).unwrap();
        catalog.drop_origin("node-a").unwrap();
        assert!(catalog.list().unwrap().is_empty());
        assert!(matches!(
            catalog.drop_origin("node-a"),
            Err(ReplicationError::OriginNotFound(_))
        ));
    }
}
