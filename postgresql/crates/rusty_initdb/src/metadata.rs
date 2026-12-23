//! Bootstrap metadata stored next to the catalog and WAL control file.
//!
//! The durable catalog header (`catalog.meta`) and the WAL control file
//! (`global/pg_control`) are owned by their respective crates and have fixed
//! layouts. This module records the settings that neither layout carries:
//! whether heap pages use data checksums, the encoding and locale chosen at
//! bootstrap, the cluster identifier and the catalog format version.
//!
//! The record lives in `global/cluster.meta`, starts with an 8-byte magic and a
//! 32-bit version, and ends with a CRC32C covering everything before it. The
//! data-checksum flag is additionally written into the reserved bytes of
//! `pg_control`, which [`rusty_wal::ControlFile`] ignores when it decodes the
//! file, so readers of the control file are unaffected.

use std::fs;
use std::path::{Path, PathBuf};

use rusty_storage::crc32c;
use rusty_wal::ControlFile;
use rusty_wal::control::CONTROL_FILE_SIZE;

use crate::error::InitdbError;

/// File name of the bootstrap metadata inside `global/`.
pub const METADATA_FILE: &str = "cluster.meta";
/// Magic that starts every metadata record.
pub const METADATA_MAGIC: [u8; 8] = *b"RYINITM1";
/// Version of the metadata record layout.
pub const METADATA_VERSION: u32 = 1;

const CRC_LEN: usize = 4;

/// Offset of the extension inside the reserved bytes of `pg_control`.
pub const CONTROL_EXTENSION_OFFSET: usize = 45;
/// Magic marking the control-file extension.
pub const CONTROL_EXTENSION_MAGIC: [u8; 3] = *b"RID";
/// Version of the control-file extension.
pub const CONTROL_EXTENSION_VERSION: u8 = 1;

// The control file's CRC covers its first 60 bytes; the last four hold it.
const CONTROL_CHECKSUM_OFFSET: usize = 60;

/// Settings recorded for a freshly bootstrapped cluster.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClusterMetadata {
    /// Identifier shared with `pg_control` and the catalog snapshot.
    pub system_identifier: u64,
    /// Whether heap pages are protected by data checksums.
    pub data_checksums: bool,
    /// Server encoding code stored in `pg_database.encoding`.
    pub encoding: u32,
    /// Locale recorded in `postgresql.conf`.
    pub locale: String,
    /// Version of the catalog definitions in the snapshot.
    pub catalog_format_version: u32,
}

impl ClusterMetadata {
    /// Serializes the record, appending its CRC32C.
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&METADATA_MAGIC);
        put_u32(&mut bytes, METADATA_VERSION);
        put_u64(&mut bytes, self.system_identifier);
        bytes.push(u8::from(self.data_checksums));
        put_u32(&mut bytes, self.encoding);
        put_u32(&mut bytes, self.locale.len() as u32);
        bytes.extend_from_slice(self.locale.as_bytes());
        put_u32(&mut bytes, self.catalog_format_version);
        let checksum = crc32c(&bytes);
        put_u32(&mut bytes, checksum);
        bytes
    }

    /// Parses and validates a metadata record.
    ///
    /// # Errors
    ///
    /// Returns [`InitdbError::Metadata`] when the input is truncated, has a
    /// wrong magic or version, carries trailing bytes, or fails its checksum.
    pub fn decode(bytes: &[u8]) -> Result<Self, InitdbError> {
        if bytes.len() < METADATA_MAGIC.len() + 4 + CRC_LEN {
            return Err(metadata_error("record is truncated"));
        }
        if bytes[..METADATA_MAGIC.len()] != METADATA_MAGIC {
            return Err(metadata_error("magic does not match"));
        }
        let version = u32::from_le_bytes(
            bytes[METADATA_MAGIC.len()..METADATA_MAGIC.len() + 4]
                .try_into()
                .expect("four-byte slice"),
        );
        if version != METADATA_VERSION {
            return Err(metadata_error(format!(
                "version {version} is not {METADATA_VERSION}"
            )));
        }
        let stored = u32::from_le_bytes(
            bytes[bytes.len() - CRC_LEN..]
                .try_into()
                .expect("four-byte slice"),
        );
        let actual = crc32c(&bytes[..bytes.len() - CRC_LEN]);
        if stored != actual {
            return Err(metadata_error(format!(
                "checksum mismatch: stored {stored:#010X}, computed {actual:#010X}"
            )));
        }
        let mut reader = Reader {
            bytes: &bytes[METADATA_MAGIC.len() + 4..bytes.len() - CRC_LEN],
            position: 0,
        };
        let system_identifier = reader.u64()?;
        let data_checksums = match reader.u8()? {
            0 => false,
            1 => true,
            other => return Err(metadata_error(format!("invalid boolean {other}"))),
        };
        let encoding = reader.u32()?;
        let locale_len = reader.u32()? as usize;
        let locale = String::from_utf8(reader.take(locale_len)?.to_vec())
            .map_err(|_| metadata_error("locale is not valid UTF-8"))?;
        let catalog_format_version = reader.u32()?;
        if reader.position != reader.bytes.len() {
            return Err(metadata_error("record has trailing bytes"));
        }
        Ok(Self {
            system_identifier,
            data_checksums,
            encoding,
            locale,
            catalog_format_version,
        })
    }
}

/// The metadata path for a data directory.
pub fn path_in(pgdata: &Path) -> PathBuf {
    pgdata.join("global").join(METADATA_FILE)
}

/// Writes a metadata record, creating its parent directory.
pub fn write_metadata(path: &Path, metadata: &ClusterMetadata) -> Result<(), InitdbError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| InitdbError::io(parent, error))?;
    }
    crate::layout::write_file(path, &metadata.encode())
}

/// Reads and validates a metadata record.
pub fn read_metadata(path: &Path) -> Result<ClusterMetadata, InitdbError> {
    let bytes = fs::read(path).map_err(|error| InitdbError::io(path, error))?;
    ClusterMetadata::decode(&bytes)
}

/// Encodes a control file with the checksum flag in its reserved bytes.
///
/// The control file's own checksum is recomputed afterwards, so
/// [`rusty_wal::ControlFile::decode`] accepts the result and reports the same
/// checkpoint, timeline and identifier.
pub fn encode_control_file(control: &ControlFile, data_checksums: bool) -> [u8; CONTROL_FILE_SIZE] {
    let mut bytes = control.encode();
    bytes[CONTROL_EXTENSION_OFFSET..CONTROL_EXTENSION_OFFSET + CONTROL_EXTENSION_MAGIC.len()]
        .copy_from_slice(&CONTROL_EXTENSION_MAGIC);
    bytes[CONTROL_EXTENSION_OFFSET + CONTROL_EXTENSION_MAGIC.len()] = CONTROL_EXTENSION_VERSION;
    bytes[CONTROL_EXTENSION_OFFSET + CONTROL_EXTENSION_MAGIC.len() + 1] = u8::from(data_checksums);
    let checksum = crc32c(&bytes[..CONTROL_CHECKSUM_OFFSET]);
    bytes[CONTROL_CHECKSUM_OFFSET..].copy_from_slice(&checksum.to_le_bytes());
    bytes
}

/// Writes a control file carrying the data-checksum flag.
pub fn write_control_file(
    path: &Path,
    control: &ControlFile,
    data_checksums: bool,
) -> Result<(), InitdbError> {
    crate::layout::write_file(path, &encode_control_file(control, data_checksums))
}

/// Reads the data-checksum flag from a control file.
///
/// Returns `Ok(None)` when the file is a plain control file without the
/// extension. The control file itself is not validated here; use
/// [`rusty_wal::ControlFile::read`] for that.
pub fn control_file_data_checksums(path: &Path) -> Result<Option<bool>, InitdbError> {
    let bytes = fs::read(path).map_err(|error| InitdbError::io(path, error))?;
    Ok(decode_control_extension(&bytes))
}

fn decode_control_extension(bytes: &[u8]) -> Option<bool> {
    if bytes.len() < CONTROL_FILE_SIZE {
        return None;
    }
    let magic = CONTROL_EXTENSION_OFFSET..CONTROL_EXTENSION_OFFSET + CONTROL_EXTENSION_MAGIC.len();
    if bytes[magic] != CONTROL_EXTENSION_MAGIC {
        return None;
    }
    let version = bytes[CONTROL_EXTENSION_OFFSET + CONTROL_EXTENSION_MAGIC.len()];
    if version != CONTROL_EXTENSION_VERSION {
        return None;
    }
    match bytes[CONTROL_EXTENSION_OFFSET + CONTROL_EXTENSION_MAGIC.len() + 1] {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

fn metadata_error(reason: impl Into<String>) -> InitdbError {
    InitdbError::Metadata(reason.into())
}

fn put_u32(buffer: &mut Vec<u8>, value: u32) {
    buffer.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(buffer: &mut Vec<u8>, value: u64) {
    buffer.extend_from_slice(&value.to_le_bytes());
}

struct Reader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl Reader<'_> {
    fn take(&mut self, len: usize) -> Result<&[u8], InitdbError> {
        let end = self
            .position
            .checked_add(len)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| metadata_error("record is truncated"))?;
        let slice = &self.bytes[self.position..end];
        self.position = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, InitdbError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, InitdbError> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().expect("four-byte slice"),
        ))
    }

    fn u64(&mut self) -> Result<u64, InitdbError> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().expect("eight-byte slice"),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CONTROL_EXTENSION_OFFSET, ClusterMetadata, METADATA_VERSION, decode_control_extension,
        encode_control_file,
    };
    use rusty_wal::{ControlFile, ControlFileState, DEFAULT_SEGMENT_SIZE, Lsn, TimelineId};

    fn sample() -> ClusterMetadata {
        ClusterMetadata {
            system_identifier: 0x0123_4567_89AB_CDEF,
            data_checksums: true,
            encoding: rusty_catalog::ENCODING_UTF8,
            locale: "C".to_owned(),
            catalog_format_version: 1,
        }
    }

    #[test]
    fn metadata_roundtrips() {
        let metadata = sample();
        assert_eq!(
            ClusterMetadata::decode(&metadata.encode()).unwrap(),
            metadata
        );
    }

    #[test]
    fn metadata_rejects_corruption_and_truncation() {
        let mut bytes = sample().encode();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0xFF;
        assert!(ClusterMetadata::decode(&bytes).is_err());
        let bytes = sample().encode();
        assert!(ClusterMetadata::decode(&bytes[..bytes.len() - 1]).is_err());
    }

    #[test]
    fn metadata_records_its_version() {
        let bytes = sample().encode();
        let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        assert_eq!(version, METADATA_VERSION);
    }

    #[test]
    fn control_extension_roundtrips_without_changing_the_control_file() {
        let control = ControlFile::new(42, DEFAULT_SEGMENT_SIZE, TimelineId::FIRST)
            .with_lsns(Lsn::new(16), Lsn::new(16))
            .with_state(ControlFileState::ShutDown);
        let bytes = encode_control_file(&control, true);
        assert_eq!(ControlFile::decode(&bytes).unwrap(), control);
        assert_eq!(decode_control_extension(&bytes), Some(true));
        assert_eq!(
            &bytes[CONTROL_EXTENSION_OFFSET..CONTROL_EXTENSION_OFFSET + 3],
            b"RID"
        );
        let bytes = encode_control_file(&control, false);
        assert_eq!(decode_control_extension(&bytes), Some(false));
    }
}
