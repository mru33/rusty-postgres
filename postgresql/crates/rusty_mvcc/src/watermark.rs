//! A single `u32` watermark stored in a small CRC-protected file.
//!
//! Both the commit-log truncation floor and the xid generator's reserved
//! high-water mark need to survive a restart. The file layout is a magic
//! header, the value and a CRC32C of everything before it.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use rusty_storage::crc32c;

use crate::error::MvccError;

const MAGIC: &[u8; 8] = b"RPGWM001";

/// A persisted `u32` value.
#[derive(Debug)]
pub(crate) struct WatermarkFile {
    path: Option<PathBuf>,
    value: u32,
}

impl WatermarkFile {
    /// Creates a watermark that is never written to disk.
    pub(crate) fn in_memory(value: u32) -> Self {
        Self { path: None, value }
    }

    /// Reads the watermark at `path`, or uses `default` when the file is
    /// missing.
    pub(crate) fn open(path: impl AsRef<Path>, default: u32) -> Result<Self, MvccError> {
        let path = path.as_ref().to_path_buf();
        let value = match std::fs::read(&path) {
            Ok(bytes) => decode(&bytes)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => default,
            Err(err) => return Err(MvccError::Io(err)),
        };
        Ok(Self {
            path: Some(path),
            value,
        })
    }

    /// Returns the stored value.
    pub(crate) fn value(&self) -> u32 {
        self.value
    }

    /// Stores `value`, fsyncing the file and its directory before returning.
    pub(crate) fn store(&mut self, value: u32) -> Result<(), MvccError> {
        if let Some(path) = &self.path {
            let bytes = encode(value);
            let temp = path.with_extension("tmp");
            {
                let mut file = File::create(&temp)?;
                file.write_all(&bytes)?;
                file.sync_all()?;
            }
            std::fs::rename(&temp, path)?;
            if let Some(parent) = path.parent() {
                File::open(parent)?.sync_all()?;
            }
        }
        self.value = value;
        Ok(())
    }
}

fn encode(value: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&value.to_le_bytes());
    let crc = crc32c(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

fn decode(bytes: &[u8]) -> Result<u32, MvccError> {
    if bytes.len() != 16 {
        return Err(MvccError::Corrupt(format!(
            "watermark file has {} bytes, expected 16",
            bytes.len()
        )));
    }
    if &bytes[..8] != MAGIC {
        return Err(MvccError::Corrupt("bad watermark magic".into()));
    }
    let stored = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    if crc32c(&bytes[..12]) != stored {
        return Err(MvccError::Corrupt("watermark CRC mismatch".into()));
    }
    Ok(u32::from_le_bytes([
        bytes[8], bytes[9], bytes[10], bytes[11],
    ]))
}

#[cfg(test)]
mod tests {
    use super::{WatermarkFile, decode, encode};
    use crate::error::MvccError;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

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
    fn encoding_roundtrips_and_detects_corruption() {
        let bytes = encode(42);
        assert_eq!(decode(&bytes).unwrap(), 42);
        let mut bad = bytes;
        bad[8] ^= 0xFF;
        assert!(matches!(decode(&bad), Err(MvccError::Corrupt(_))));
        assert!(matches!(decode(&[0; 3]), Err(MvccError::Corrupt(_))));
    }

    #[test]
    fn persists_across_reopen() {
        let dir = TempDir::new("watermark");
        let path = dir.path().join("mark");
        {
            let mut mark = WatermarkFile::open(&path, 7).unwrap();
            assert_eq!(mark.value(), 7);
            mark.store(99).unwrap();
        }
        let mark = WatermarkFile::open(&path, 0).unwrap();
        assert_eq!(mark.value(), 99);
    }
}
