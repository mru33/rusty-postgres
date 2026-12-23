//! Reading, validating and atomically rewriting `pg_control`.
//!
//! `initdb`, `pg_checksums` and `pg_resetwal` all need the same three steps:
//! decode the control file (which verifies its CRC32C), read or change the
//! data-checksum flag stored in its extension bytes, and write it back
//! atomically. Keeping that logic in one place means every tool validates the
//! same way and never leaves a half-written control file behind.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use rusty_storage::crc32c;
use rusty_wal::ControlFile;
use rusty_wal::control::CONTROL_FILE_SIZE;

use crate::error::InitdbError;
use crate::layout::{FILE_MODE, set_mode};
use crate::metadata::{
    CONTROL_EXTENSION_MAGIC, CONTROL_EXTENSION_OFFSET, CONTROL_EXTENSION_VERSION,
    encode_control_file,
};
use crate::wal::CONTROL_FILE_NAME;

const CHECKSUM_OFFSET: usize = 60;

/// The control file of a cluster together with its checksum flag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClusterControl {
    control: ControlFile,
    data_checksums: bool,
}

impl ClusterControl {
    /// Wraps a decoded control file and its checksum flag.
    pub fn new(control: ControlFile, data_checksums: bool) -> Self {
        Self {
            control,
            data_checksums,
        }
    }

    /// Reads and validates `global/pg_control`.
    ///
    /// # Errors
    ///
    /// Returns [`InitdbError::Io`] when the file cannot be read,
    /// [`InitdbError::Wal`] when its CRC or fields are invalid, and
    /// [`InitdbError::Metadata`] when the checksum extension is missing.
    pub fn read(pgdata: &Path) -> Result<Self, InitdbError> {
        let path = path_in(pgdata);
        let bytes = fs::read(&path).map_err(|error| InitdbError::io(&path, error))?;
        Self::decode(&bytes)
    }

    /// Decodes and validates a control file image.
    pub fn decode(bytes: &[u8]) -> Result<Self, InitdbError> {
        let control = ControlFile::decode(bytes)?;
        let data_checksums = decode_extension(bytes).ok_or_else(|| {
            InitdbError::Metadata(
                "pg_control has no valid data-checksum extension; re-run initdb".to_owned(),
            )
        })?;
        Ok(Self {
            control,
            data_checksums,
        })
    }

    /// The decoded control file.
    pub fn control(&self) -> &ControlFile {
        &self.control
    }

    /// The decoded control file, for tools that rewrite its fields.
    pub fn control_mut(&mut self) -> &mut ControlFile {
        &mut self.control
    }

    /// Whether the cluster uses data page checksums.
    pub fn data_checksums(&self) -> bool {
        self.data_checksums
    }

    /// Enables or disables data page checksums in the control file.
    pub fn set_data_checksums(&mut self, enabled: bool) {
        self.data_checksums = enabled;
    }

    /// Serializes the control file with a freshly computed CRC.
    pub fn encode(&self) -> [u8; CONTROL_FILE_SIZE] {
        encode_control_file(&self.control, self.data_checksums)
    }

    /// Writes the control file atomically.
    ///
    /// The image goes to `pg_control.tmp`, is optionally fsynced, renamed over
    /// the original, and the parent directory is fsynced when `sync` is set.
    pub fn write(&self, pgdata: &Path, sync: bool) -> Result<(), InitdbError> {
        write_atomic(&path_in(pgdata), &self.encode(), sync)
    }
}

/// The control file path for a data directory.
pub fn path_in(pgdata: &Path) -> PathBuf {
    pgdata.join("global").join(CONTROL_FILE_NAME)
}

/// Reads a complete control file image from `path`.
pub fn read_bytes(path: &Path) -> Result<[u8; CONTROL_FILE_SIZE], InitdbError> {
    let mut file = File::open(path).map_err(|error| InitdbError::io(path, error))?;
    let mut bytes = [0u8; CONTROL_FILE_SIZE];
    file.read_exact(&mut bytes)
        .map_err(|error| InitdbError::io(path, error))?;
    Ok(bytes)
}

/// Writes `bytes` to `path` atomically, optionally fsyncing.
///
/// The existing file's permission bits are preserved; a new file gets
/// [`FILE_MODE`].
pub fn write_atomic(path: &Path, bytes: &[u8], sync: bool) -> Result<(), InitdbError> {
    let existing_mode = fs::metadata(path).ok().map(|metadata| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            metadata.permissions().mode() & 0o7777
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            FILE_MODE
        }
    });
    let tmp = path.with_extension("tmp");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)
        .map_err(|error| InitdbError::io(&tmp, error))?;
    file.write_all(bytes)
        .map_err(|error| InitdbError::io(&tmp, error))?;
    if sync {
        file.sync_all()
            .map_err(|error| InitdbError::io(&tmp, error))?;
    }
    drop(file);
    fs::rename(&tmp, path).map_err(|error| InitdbError::io(path, error))?;
    set_mode(path, existing_mode.unwrap_or(FILE_MODE))
        .map_err(|error| InitdbError::io(path, error))?;
    if sync && let Some(parent) = path.parent() {
        File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| InitdbError::io(parent, error))?;
    }
    Ok(())
}

/// Computes the control file CRC32C over its first 60 bytes.
pub fn control_crc(bytes: &[u8]) -> u32 {
    crc32c(&bytes[..CHECKSUM_OFFSET])
}

fn decode_extension(bytes: &[u8]) -> Option<bool> {
    if bytes.len() < CONTROL_FILE_SIZE {
        return None;
    }
    let magic = CONTROL_EXTENSION_OFFSET..CONTROL_EXTENSION_OFFSET + CONTROL_EXTENSION_MAGIC.len();
    if bytes[magic] != CONTROL_EXTENSION_MAGIC {
        return None;
    }
    if bytes[CONTROL_EXTENSION_OFFSET + CONTROL_EXTENSION_MAGIC.len()] != CONTROL_EXTENSION_VERSION
    {
        return None;
    }
    match bytes[CONTROL_EXTENSION_OFFSET + CONTROL_EXTENSION_MAGIC.len() + 1] {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{ClusterControl, path_in, write_atomic};
    use crate::error::InitdbError;
    use crate::metadata::encode_control_file;
    use rusty_wal::{ControlFile, ControlFileState, DEFAULT_SEGMENT_SIZE, Lsn, TimelineId};

    fn control() -> ControlFile {
        ControlFile::new(7, DEFAULT_SEGMENT_SIZE, TimelineId::FIRST)
            .with_lsns(Lsn::new(32), Lsn::new(16))
            .with_state(ControlFileState::ShutDown)
    }

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "rusty_initdb_control_{label}_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(path.join("global")).unwrap();
        path
    }

    #[test]
    fn control_roundtrips_through_disk() {
        let dir = temp_dir("roundtrip");
        let control = ClusterControl::new(control(), true);
        control.write(&dir, true).unwrap();
        let read = ClusterControl::read(&dir).unwrap();
        assert_eq!(read, control);
        assert!(read.data_checksums());
        assert!(!path_in(&dir).with_extension("tmp").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_checksum_flag_can_be_changed() {
        let mut control = ClusterControl::new(control(), true);
        control.set_data_checksums(false);
        assert!(
            !ClusterControl::decode(&control.encode())
                .unwrap()
                .data_checksums()
        );
    }

    #[test]
    fn a_corrupt_control_file_is_rejected() {
        let mut bytes = encode_control_file(&control(), true);
        bytes[20] ^= 0xFF;
        assert!(matches!(
            ClusterControl::decode(&bytes),
            Err(InitdbError::Wal(_))
        ));
    }

    #[test]
    fn a_missing_extension_is_rejected() {
        let bytes = control().encode();
        assert!(matches!(
            ClusterControl::decode(&bytes),
            Err(InitdbError::Metadata(_))
        ));
    }

    #[test]
    fn atomic_writes_leave_no_temporary_file() {
        let dir = temp_dir("atomic");
        let path = dir.join("file");
        write_atomic(&path, b"first", true).unwrap();
        write_atomic(&path, b"second", false).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        assert!(!dir.join("file.tmp").exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
