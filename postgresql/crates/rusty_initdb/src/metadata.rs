//! Bootstrap metadata stored next to the catalog and WAL control file.
//!
//! The durable catalog header (`catalog.meta`) and the WAL control file
//! (`global/pg_control`) are owned by their respective crates and have fixed
//! layouts. This module records the settings that neither layout carries:
//! the cluster layout version, when the cluster was created, the catalog
//! generation it started from, the feature flags it relies on, whether heap
//! pages use data checksums, the WAL segment size, the encoding and locale
//! chosen at bootstrap, the cluster identifier and the catalog format version.
//!
//! The record lives in `global/cluster.meta`, starts with an 8-byte magic and a
//! 32-bit version, and ends with a CRC32C covering everything before it. The
//! data-checksum flag is additionally written into the reserved bytes of
//! `pg_control`, which [`rusty_wal::ControlFile`] ignores when it decodes the
//! file, so readers of the control file are unaffected.
//!
//! Layout versions use a `major.minor` scheme. A reader accepts a record whose
//! major layout matches the one it was built for and rejects anything else
//! with `data directory was initialized by an unsupported version`, so an old
//! binary never misinterprets a newer directory and a new binary never guesses
//! at an old one.

use std::fmt;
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
pub const METADATA_VERSION: u32 = 2;

const CRC_LEN: usize = 4;

/// Offset of the extension inside the reserved bytes of `pg_control`.
pub const CONTROL_EXTENSION_OFFSET: usize = 45;
/// Magic marking the control-file extension.
pub const CONTROL_EXTENSION_MAGIC: [u8; 3] = *b"RID";
/// Version of the control-file extension.
pub const CONTROL_EXTENSION_VERSION: u8 = 1;

// The control file's CRC covers its first 60 bytes; the last four hold it.
const CONTROL_CHECKSUM_OFFSET: usize = 60;

/// The layout version this build understands.
pub const CLUSTER_LAYOUT_VERSION: LayoutVersion = LayoutVersion::new(1, 0);

/// Feature flags a cluster can record in [`ClusterMetadata`].
pub const KNOWN_FEATURE_FLAGS: &[&str] = &["data_checksums", "group_access", "wal_segment_size"];

/// A `major.minor` on-disk layout version.
///
/// Two versions are compatible when their major components are equal: a
/// newer minor version only adds fields a reader can skip, while a different
/// major version may have moved or reinterpreted existing fields.
///
/// The wire representation is `major * 1000 + minor`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LayoutVersion {
    major: u32,
    minor: u32,
}

impl LayoutVersion {
    /// Creates a layout version.
    pub const fn new(major: u32, minor: u32) -> Self {
        Self { major, minor }
    }

    /// Decodes the wire representation produced by [`LayoutVersion::as_u32`].
    pub const fn from_u32(value: u32) -> Self {
        Self {
            major: value / 1000,
            minor: value % 1000,
        }
    }

    /// Encodes the version as `major * 1000 + minor`.
    pub const fn as_u32(self) -> u32 {
        self.major * 1000 + self.minor
    }

    /// The major component.
    pub const fn major(self) -> u32 {
        self.major
    }

    /// The minor component.
    pub const fn minor(self) -> u32 {
        self.minor
    }

    /// Returns `true` when both versions share a major component.
    pub const fn is_compatible_with(self, other: Self) -> bool {
        self.major == other.major
    }
}

impl fmt::Display for LayoutVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// Settings recorded for a freshly bootstrapped cluster.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClusterMetadata {
    /// On-disk layout version, see [`LayoutVersion`].
    pub layout: LayoutVersion,
    /// Creation time as seconds since the Unix epoch.
    pub created_at: u64,
    /// Catalog generation at bootstrap.
    pub catalog_generation: u64,
    /// Identifier shared with `pg_control` and the catalog snapshot.
    pub system_identifier: u64,
    /// Whether heap pages are protected by data checksums.
    pub data_checksums: bool,
    /// WAL segment size in bytes.
    pub wal_segment_size: u64,
    /// Server encoding code stored in `pg_database.encoding`.
    pub encoding: u32,
    /// Locale recorded in `postgresql.conf`.
    pub locale: String,
    /// Version of the catalog definitions in the snapshot.
    pub catalog_format_version: u32,
    /// Feature flags this cluster depends on.
    pub feature_flags: Vec<String>,
}

impl ClusterMetadata {
    /// Checks that this record's layout can be read by this build.
    ///
    /// # Errors
    ///
    /// Returns [`InitdbError::Metadata`] whose message begins with
    /// `data directory was initialized by an unsupported version` when the
    /// major layout differs from [`CLUSTER_LAYOUT_VERSION`].
    pub fn ensure_supported_layout(&self) -> Result<(), InitdbError> {
        if self.layout.is_compatible_with(CLUSTER_LAYOUT_VERSION) {
            Ok(())
        } else {
            Err(metadata_error(format!(
                "data directory was initialized by an unsupported version: \
                 layout {} but this build supports {}",
                self.layout, CLUSTER_LAYOUT_VERSION
            )))
        }
    }

    /// Serializes the record, appending its CRC32C.
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&METADATA_MAGIC);
        put_u32(&mut bytes, METADATA_VERSION);
        put_u32(&mut bytes, self.layout.as_u32());
        put_u64(&mut bytes, self.created_at);
        put_u64(&mut bytes, self.catalog_generation);
        put_u64(&mut bytes, self.system_identifier);
        bytes.push(u8::from(self.data_checksums));
        put_u64(&mut bytes, self.wal_segment_size);
        put_u32(&mut bytes, self.encoding);
        put_str(&mut bytes, &self.locale);
        put_u32(&mut bytes, self.catalog_format_version);
        put_u32(&mut bytes, self.feature_flags.len() as u32);
        for flag in &self.feature_flags {
            put_str(&mut bytes, flag);
        }
        let checksum = crc32c(&bytes);
        put_u32(&mut bytes, checksum);
        bytes
    }

    /// Parses and validates a metadata record.
    ///
    /// The layout version is not checked here; [`Self::ensure_supported_layout`]
    /// does that, so upgrade tooling can inspect a record it cannot otherwise
    /// use.
    ///
    /// # Errors
    ///
    /// Returns [`InitdbError::Metadata`] when the input is truncated, has a
    /// wrong magic or format version, carries trailing bytes, or fails its
    /// checksum.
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
                "data directory was initialized by an unsupported version: \
                 cluster.meta format {version} but this build supports {METADATA_VERSION}"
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
        let layout = LayoutVersion::from_u32(reader.u32()?);
        let created_at = reader.u64()?;
        let catalog_generation = reader.u64()?;
        let system_identifier = reader.u64()?;
        let data_checksums = match reader.u8()? {
            0 => false,
            1 => true,
            other => return Err(metadata_error(format!("invalid boolean {other}"))),
        };
        let wal_segment_size = reader.u64()?;
        let encoding = reader.u32()?;
        let locale = reader.string()?;
        let catalog_format_version = reader.u32()?;
        let flag_count = reader.u32()?;
        let mut feature_flags = Vec::with_capacity(flag_count as usize);
        for _ in 0..flag_count {
            feature_flags.push(reader.string()?);
        }
        if reader.position != reader.bytes.len() {
            return Err(metadata_error("record has trailing bytes"));
        }
        Ok(Self {
            layout,
            created_at,
            catalog_generation,
            system_identifier,
            data_checksums,
            wal_segment_size,
            encoding,
            locale,
            catalog_format_version,
            feature_flags,
        })
    }
}

/// The metadata path for a data directory.
pub fn path_in(pgdata: &Path) -> PathBuf {
    pgdata.join("global").join(METADATA_FILE)
}

/// Writes a metadata record, creating its parent directory.
pub fn write_metadata(path: &Path, metadata: &ClusterMetadata) -> Result<(), InitdbError> {
    write_metadata_with_sync(path, metadata, true)
}

/// Writes a metadata record, optionally fsyncing it.
pub fn write_metadata_with_sync(
    path: &Path,
    metadata: &ClusterMetadata,
    sync: bool,
) -> Result<(), InitdbError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| InitdbError::io(parent, error))?;
    }
    crate::layout::write_file_with_sync(path, &metadata.encode(), sync)
}

/// Reads and validates a metadata record, including its layout version.
pub fn read_metadata(path: &Path) -> Result<ClusterMetadata, InitdbError> {
    let bytes = fs::read(path).map_err(|error| InitdbError::io(path, error))?;
    let metadata = ClusterMetadata::decode(&bytes)?;
    metadata.ensure_supported_layout()?;
    Ok(metadata)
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

fn put_str(buffer: &mut Vec<u8>, value: &str) {
    put_u32(buffer, value.len() as u32);
    buffer.extend_from_slice(value.as_bytes());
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

    fn string(&mut self) -> Result<String, InitdbError> {
        let len = self.u32()? as usize;
        let raw = self.take(len)?;
        String::from_utf8(raw.to_vec()).map_err(|_| metadata_error("string is not valid UTF-8"))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CLUSTER_LAYOUT_VERSION, CONTROL_EXTENSION_OFFSET, ClusterMetadata, KNOWN_FEATURE_FLAGS,
        LayoutVersion, METADATA_VERSION, decode_control_extension, encode_control_file,
    };
    use rusty_wal::{ControlFile, ControlFileState, DEFAULT_SEGMENT_SIZE, Lsn, TimelineId};

    fn sample() -> ClusterMetadata {
        ClusterMetadata {
            layout: CLUSTER_LAYOUT_VERSION,
            created_at: 1_700_000_000,
            catalog_generation: 7,
            system_identifier: 0x0123_4567_89AB_CDEF,
            data_checksums: true,
            wal_segment_size: DEFAULT_SEGMENT_SIZE,
            encoding: rusty_catalog::ENCODING_UTF8,
            locale: "C".to_owned(),
            catalog_format_version: 1,
            feature_flags: KNOWN_FEATURE_FLAGS
                .iter()
                .map(|flag| flag.to_string())
                .collect(),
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
    fn layout_versions_roundtrip_and_compare_by_major() {
        let version = LayoutVersion::new(3, 4);
        assert_eq!(LayoutVersion::from_u32(version.as_u32()), version);
        assert_eq!(version.to_string(), "3.4");
        assert!(version.is_compatible_with(LayoutVersion::new(3, 9)));
        assert!(!version.is_compatible_with(LayoutVersion::new(4, 0)));
        assert!(LayoutVersion::new(1, 1) < LayoutVersion::new(2, 0));
    }

    #[test]
    fn an_unsupported_layout_is_reported_precisely() {
        let mut metadata = sample();
        metadata.layout = LayoutVersion::new(CLUSTER_LAYOUT_VERSION.major() + 1, 0);
        let err = metadata.ensure_supported_layout().unwrap_err();
        assert!(
            err.to_string()
                .contains("data directory was initialized by an unsupported version")
        );
        metadata.layout = LayoutVersion::new(CLUSTER_LAYOUT_VERSION.major(), 1);
        assert!(metadata.ensure_supported_layout().is_ok());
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
