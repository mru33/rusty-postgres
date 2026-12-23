//! The CRC-checked catalog header.
//!
//! `catalog.meta` records the catalog generation, the next OID the allocator
//! will hand out and the next transaction id. It is written atomically
//! (temporary file, fsync, rename) and protected by a CRC32C so a torn or
//! damaged header is rejected instead of being trusted.

use std::fs;
use std::io::Write;
use std::path::Path;

use rusty_storage::crc32c;

use crate::error::CatalogError;
use crate::oid::Oid;

/// File name of the catalog header inside the data directory.
pub const CATALOG_META_FILE: &str = "catalog.meta";

const MAGIC: [u8; 8] = *b"RYCATLG1";
const VERSION: u16 = 2;
const HEADER_SIZE: usize = 40;
const CRC_OFFSET: usize = 36;

/// Durable catalog-wide counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CatalogMeta {
    /// Catalog generation, bumped by every committed DDL change.
    pub generation: u64,
    /// Next OID the allocator will hand out.
    pub next_oid: Oid,
    /// Next transaction id.
    pub next_xid: u32,
    /// LSN of the last catalog WAL record reflected in this header.
    ///
    /// A value of zero means no catalog WAL record has been applied.
    pub applied_lsn: u64,
}

impl CatalogMeta {
    /// Creates the header of an empty catalog at generation zero.
    pub fn new(next_oid: Oid, next_xid: u32) -> Self {
        Self {
            generation: 0,
            next_oid,
            next_xid,
            applied_lsn: 0,
        }
    }

    /// Serializes the header, appending its CRC32C.
    pub fn encode(&self) -> [u8; HEADER_SIZE] {
        let mut bytes = [0u8; HEADER_SIZE];
        bytes[0..8].copy_from_slice(&MAGIC);
        bytes[8..10].copy_from_slice(&VERSION.to_le_bytes());
        bytes[12..20].copy_from_slice(&self.generation.to_le_bytes());
        bytes[20..24].copy_from_slice(&self.next_oid.value().to_le_bytes());
        bytes[24..28].copy_from_slice(&self.next_xid.to_le_bytes());
        bytes[28..36].copy_from_slice(&self.applied_lsn.to_le_bytes());
        let crc = crc32c(&bytes[..CRC_OFFSET]);
        bytes[CRC_OFFSET..HEADER_SIZE].copy_from_slice(&crc.to_le_bytes());
        bytes
    }

    /// Parses and validates a header.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Corrupt`] for a short buffer, wrong magic or
    /// version, a bad checksum or an invalid next OID.
    pub fn decode(bytes: &[u8]) -> Result<Self, CatalogError> {
        if bytes.len() != HEADER_SIZE {
            return Err(CatalogError::Corrupt(format!(
                "catalog header is {} bytes, expected {HEADER_SIZE}",
                bytes.len()
            )));
        }
        if bytes[0..8] != MAGIC {
            return Err(CatalogError::Corrupt("bad catalog header magic".into()));
        }
        let version = u16::from_le_bytes([bytes[8], bytes[9]]);
        if version != VERSION {
            return Err(CatalogError::Corrupt(format!(
                "unsupported catalog header version {version}"
            )));
        }
        let stored_crc = u32::from_le_bytes([bytes[36], bytes[37], bytes[38], bytes[39]]);
        let computed = crc32c(&bytes[..CRC_OFFSET]);
        if stored_crc != computed {
            return Err(CatalogError::Corrupt(format!(
                "catalog header checksum mismatch: stored {stored_crc:#010x}, computed {computed:#010x}"
            )));
        }
        let generation = u64::from_le_bytes(
            bytes[12..20]
                .try_into()
                .map_err(|_| CatalogError::Corrupt("short generation field".into()))?,
        );
        let next_oid =
            Oid::new(u32::from_le_bytes(bytes[20..24].try_into().map_err(
                |_| CatalogError::Corrupt("short next-oid field".into()),
            )?));
        if !next_oid.is_valid() {
            return Err(CatalogError::Corrupt(
                "catalog header records the invalid OID".into(),
            ));
        }
        let next_xid = u32::from_le_bytes(
            bytes[24..28]
                .try_into()
                .map_err(|_| CatalogError::Corrupt("short next-xid field".into()))?,
        );
        let applied_lsn = u64::from_le_bytes(
            bytes[28..36]
                .try_into()
                .map_err(|_| CatalogError::Corrupt("short applied-lsn field".into()))?,
        );
        Ok(Self {
            generation,
            next_oid,
            next_xid,
            applied_lsn,
        })
    }
}

/// Reads and validates `catalog.meta` under `root`.
///
/// # Errors
///
/// Returns [`CatalogError::Storage`] when the file cannot be read and
/// [`CatalogError::Corrupt`] when it fails validation.
pub fn read_meta(root: &Path) -> Result<CatalogMeta, CatalogError> {
    let path = root.join(CATALOG_META_FILE);
    let bytes = fs::read(&path)
        .map_err(|err| CatalogError::Storage(format!("reading {}: {err}", path.display())))?;
    CatalogMeta::decode(&bytes)
}

/// Writes `meta` to `catalog.meta` under `root` atomically.
///
/// The bytes are written to a temporary file, synced, and renamed over the
/// old header, then the directory entry is synced.
///
/// # Errors
///
/// Returns [`CatalogError::Storage`] on any I/O failure.
pub fn write_meta(root: &Path, meta: &CatalogMeta) -> Result<(), CatalogError> {
    let path = root.join(CATALOG_META_FILE);
    let tmp = root.join(format!("{CATALOG_META_FILE}.tmp"));
    {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(&meta.encode())?;
        file.sync_all()?;
    }
    fs::rename(&tmp, &path)?;
    if let Ok(dir) = fs::File::open(root) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::CatalogMeta;
    use crate::oid::Oid;

    #[test]
    fn header_roundtrips() {
        let meta = CatalogMeta {
            generation: 42,
            next_oid: Oid::new(16_500),
            next_xid: 7,
            applied_lsn: 987_654,
        };
        assert_eq!(CatalogMeta::decode(&meta.encode()).unwrap(), meta);
    }

    #[test]
    fn header_rejects_a_flipped_bit() {
        let meta = CatalogMeta::new(Oid::new(16_384), 3);
        let mut bytes = meta.encode();
        bytes[16] ^= 0x01;
        assert!(CatalogMeta::decode(&bytes).is_err());
    }

    #[test]
    fn header_rejects_bad_magic() {
        let meta = CatalogMeta::new(Oid::new(16_384), 3);
        let mut bytes = meta.encode();
        bytes[0] = b'X';
        assert!(CatalogMeta::decode(&bytes).is_err());
    }
}
