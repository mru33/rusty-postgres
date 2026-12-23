//! Versioning for the WAL directory format.
//!
//! The record layout has always been length-prefixed with a checksummed
//! header, but the directory itself was unversioned: a log written by a newer
//! build could be scanned by an older one without any warning.  A small
//! `wal-format` marker now names the format version.
//!
//! The marker is written once when a WAL directory is created and read on
//! every open.  A directory without a marker is a legacy version-1 log and is
//! still accepted.  A marker with a version newer than this build understands
//! fails closed instead of being scanned with the wrong rules.
//!
//! Marker layout (16 bytes, little endian):
//!
//! | offset | size | field |
//! |--------|------|-------|
//! | 0      | 4    | magic `0x5250_5746` |
//! | 4      | 4    | format version |
//! | 8      | 4    | CRC32C of bytes 0..8 |
//! | 12     | 4    | reserved, zero |

use std::fs;
use std::path::Path;

use rusty_storage::crc32c;

use crate::error::WalError;
use crate::fsutil::write_atomic;

/// Magic at the start of the format marker.
pub const WAL_FORMAT_MAGIC: u32 = 0x5250_5746;

/// Format version written by this build.
pub const WAL_FORMAT_VERSION: u32 = 2;

/// Version assumed for a directory with no marker.
pub const LEGACY_WAL_FORMAT_VERSION: u32 = 1;

/// Name of the marker file inside the WAL directory.
pub const WAL_FORMAT_FILE: &str = "wal-format";

const MARKER_SIZE: usize = 16;
const CHECKSUM_OFFSET: usize = 8;

/// The format version of a WAL directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalFormat {
    version: u32,
}

impl WalFormat {
    /// The format written by this build.
    #[must_use]
    pub const fn current() -> Self {
        Self {
            version: WAL_FORMAT_VERSION,
        }
    }

    /// The format assumed when no marker exists.
    #[must_use]
    pub const fn legacy() -> Self {
        Self {
            version: LEGACY_WAL_FORMAT_VERSION,
        }
    }

    /// A format with an explicit version.
    #[must_use]
    pub const fn new(version: u32) -> Self {
        Self { version }
    }

    /// The version number.
    #[must_use]
    pub const fn version(self) -> u32 {
        self.version
    }

    /// Whether this build can read the format.
    #[must_use]
    pub const fn is_supported(self) -> bool {
        self.version >= LEGACY_WAL_FORMAT_VERSION && self.version <= WAL_FORMAT_VERSION
    }

    /// Returns an error unless the format is readable by this build.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Corrupt`] for an unknown version.
    pub fn ensure_supported(self) -> Result<(), WalError> {
        if self.is_supported() {
            return Ok(());
        }
        Err(WalError::corrupt(format!(
            "unsupported WAL format version {} (this build reads {LEGACY_WAL_FORMAT_VERSION}..={WAL_FORMAT_VERSION})",
            self.version
        )))
    }

    /// Serializes the marker and appends its CRC32C.
    #[must_use]
    pub fn encode(self) -> [u8; MARKER_SIZE] {
        let mut bytes = [0u8; MARKER_SIZE];
        bytes[0..4].copy_from_slice(&WAL_FORMAT_MAGIC.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.version.to_le_bytes());
        let checksum = crc32c(&bytes[..CHECKSUM_OFFSET]);
        bytes[CHECKSUM_OFFSET..CHECKSUM_OFFSET + 4].copy_from_slice(&checksum.to_le_bytes());
        bytes
    }

    /// Decodes and validates a marker.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Corrupt`] for a short marker, bad magic, bad
    /// checksum or non-zero reserved bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, WalError> {
        if bytes.len() < MARKER_SIZE {
            return Err(WalError::corrupt("WAL format marker is truncated"));
        }
        let magic = u32::from_le_bytes(bytes[0..4].try_into().expect("four-byte slice"));
        if magic != WAL_FORMAT_MAGIC {
            return Err(WalError::corrupt(format!(
                "WAL format magic {magic:#010X} is not {WAL_FORMAT_MAGIC:#010X}"
            )));
        }
        let stored = u32::from_le_bytes(
            bytes[CHECKSUM_OFFSET..CHECKSUM_OFFSET + 4]
                .try_into()
                .expect("four-byte slice"),
        );
        let actual = crc32c(&bytes[..CHECKSUM_OFFSET]);
        if stored != actual {
            return Err(WalError::corrupt(format!(
                "WAL format checksum mismatch: stored {stored:#010X}, computed {actual:#010X}"
            )));
        }
        if bytes[12..16] != [0; 4] {
            return Err(WalError::corrupt("WAL format reserved bytes are not zero"));
        }
        Ok(Self {
            version: u32::from_le_bytes(bytes[4..8].try_into().expect("four-byte slice")),
        })
    }

    /// Reads the marker from `dir`, defaulting to the legacy format when it
    /// does not exist.
    ///
    /// # Errors
    ///
    /// Returns the I/O error or [`WalError::Corrupt`] for a damaged marker.
    pub fn read(dir: &Path) -> Result<Self, WalError> {
        match fs::read(dir.join(WAL_FORMAT_FILE)) {
            Ok(bytes) => Self::decode(&bytes),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::legacy()),
            Err(err) => Err(WalError::Io(err)),
        }
    }

    /// Writes the marker atomically, fsyncing the file and its directory.
    ///
    /// # Errors
    ///
    /// Returns the I/O error.
    pub fn write(self, dir: &Path) -> Result<(), WalError> {
        write_atomic(&dir.join(WAL_FORMAT_FILE), &self.encode())
    }

    /// Reads the marker and rejects unsupported versions.
    ///
    /// # Errors
    ///
    /// Returns the I/O error, [`WalError::Corrupt`] for a damaged marker, or
    /// [`WalError::Corrupt`] when the version is unsupported.
    pub fn check(dir: &Path) -> Result<Self, WalError> {
        let format = Self::read(dir)?;
        format.ensure_supported()?;
        Ok(format)
    }
}

impl Default for WalFormat {
    fn default() -> Self {
        Self::current()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        LEGACY_WAL_FORMAT_VERSION, WAL_FORMAT_FILE, WAL_FORMAT_MAGIC, WAL_FORMAT_VERSION, WalFormat,
    };
    use crate::error::WalError;
    use crate::test_support::TempDir;

    #[test]
    fn current_format_roundtrips() {
        let format = WalFormat::current();
        assert_eq!(format.version(), WAL_FORMAT_VERSION);
        assert!(format.is_supported());
        let encoded = format.encode();
        assert_eq!(WalFormat::decode(&encoded).unwrap(), format);
    }

    #[test]
    fn missing_marker_is_the_legacy_format() {
        let dir = TempDir::new("format_missing");
        let format = WalFormat::read(dir.path()).unwrap();
        assert_eq!(format, WalFormat::legacy());
        assert_eq!(format.version(), LEGACY_WAL_FORMAT_VERSION);
        assert!(format.is_supported());
    }

    #[test]
    fn marker_is_written_and_read_back() {
        let dir = TempDir::new("format_write");
        WalFormat::current().write(dir.path()).unwrap();
        assert!(dir.path().join(WAL_FORMAT_FILE).exists());
        assert_eq!(WalFormat::check(dir.path()).unwrap(), WalFormat::current());
    }

    #[test]
    fn future_version_fails_closed() {
        let dir = TempDir::new("format_future");
        WalFormat::new(WAL_FORMAT_VERSION + 1)
            .write(dir.path())
            .unwrap();
        let err = WalFormat::check(dir.path()).unwrap_err();
        assert!(matches!(err, WalError::Corrupt(_)), "{err}");
        assert!(err.to_string().contains("unsupported"));
    }

    #[test]
    fn corrupt_marker_is_rejected() {
        let dir = TempDir::new("format_corrupt");
        WalFormat::current().write(dir.path()).unwrap();
        let path = dir.path().join(WAL_FORMAT_FILE);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[4] ^= 0xFF;
        std::fs::write(&path, bytes).unwrap();
        assert!(WalFormat::check(dir.path()).unwrap_err().is_corrupt());
    }

    #[test]
    fn bad_magic_truncation_and_reserved_bytes_are_rejected() {
        let mut encoded = WalFormat::current().encode();
        encoded[0] ^= 0xFF;
        assert!(WalFormat::decode(&encoded).unwrap_err().is_corrupt());

        assert!(
            WalFormat::decode(&WalFormat::current().encode()[..8])
                .unwrap_err()
                .is_corrupt()
        );

        let mut encoded = WalFormat::current().encode();
        encoded[12] = 1;
        assert!(WalFormat::decode(&encoded).unwrap_err().is_corrupt());
    }

    #[test]
    fn magic_is_stable() {
        assert_eq!(WAL_FORMAT_MAGIC, 0x5250_5746);
    }
}
