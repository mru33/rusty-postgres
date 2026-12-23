//! Checkpoint manifests and crash-safe publication.
//!
//! A checkpoint is more than a pair of LSNs.  It belongs to one history: a
//! cluster, a timeline, a base-backup seed and a parent checkpoint.  The
//! manifest in this module records that lineage together with the redo and end
//! LSNs, in a fixed little-endian layout with a format version and a CRC32C.
//! The same state always serializes to the same bytes.
//!
//! Publication is ordered so that a crash at any barrier leaves a state that
//! recovery can classify:
//!
//! 1. flush and sync the data pages ([`PublicationStage::DataDurable`]);
//! 2. write the manifest atomically: temp, fsync, rename, directory fsync
//!    ([`PublicationStage::ManifestDurable`]);
//! 3. install the checkpoint in the control file
//!    ([`PublicationStage::ControlInstalled`]);
//! 4. only then retire WAL segments below the redo LSN
//!    ([`PublicationStage::LogTruncated`]).
//!
//! [`recover_checkpoint`] never mixes the control file and the manifest: it
//! reports which one is authoritative and fails closed when the control state
//! claims more than the WAL contains.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use rusty_storage::crc32c;

use crate::control::{ControlFile, ControlFileState};
use crate::error::WalError;
use crate::fsutil::write_atomic;
use crate::lsn::Lsn;
use crate::segment::SegmentNaming;
use crate::timeline::TimelineId;

/// Magic at the start of a checkpoint manifest.
pub const CHECKPOINT_MANIFEST_MAGIC: u32 = 0x5250_434D;

/// Format version of the checkpoint manifest written by this build.
pub const CHECKPOINT_MANIFEST_VERSION: u32 = 1;

/// Serialized manifest size in bytes.
pub const CHECKPOINT_MANIFEST_SIZE: usize = 85;

const MANIFEST_CRC_OFFSET: usize = 81;
const MANIFEST_PREFIX: &str = "checkpoint-";
const MANIFEST_SUFFIX: &str = ".manifest";

/// Identifies one checkpoint within a lineage.
///
/// Zero means "no checkpoint" in the control file; manifests require a
/// non-zero id so a missing value cannot be mistaken for a real checkpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CheckpointId(u64);

impl CheckpointId {
    /// The absent checkpoint.
    pub const ZERO: Self = Self(0);

    /// Creates an id.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// The raw value.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// The next id, saturating at the maximum.
    #[must_use]
    pub const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }

    /// Whether this is the absent checkpoint.
    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }
}

impl fmt::Display for CheckpointId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016X}", self.0)
    }
}

/// The history a checkpoint belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointLineage {
    /// This checkpoint.
    pub checkpoint: CheckpointId,
    /// The checkpoint this one continues, if any.
    pub parent: Option<CheckpointId>,
    /// Timeline of the WAL.
    pub timeline: TimelineId,
    /// Cluster identifier from the control file.
    pub system_identifier: u64,
    /// Base-backup or seed identifier.
    pub seed_identifier: u64,
}

/// A durable checkpoint descriptor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointManifest {
    /// Which history this checkpoint belongs to.
    pub lineage: CheckpointLineage,
    /// LSN from which redo must start.
    pub redo_lsn: Lsn,
    /// LSN of the checkpoint record (end of the checkpoint).
    pub end_lsn: Lsn,
    /// WAL segment size of the cluster.
    pub wal_segment_size: u64,
    /// Creation time in microseconds since the Unix epoch.
    pub created_micros: u64,
    /// Server format version that produced the checkpoint.
    pub server_version: u32,
}

impl CheckpointManifest {
    /// Builds a manifest.
    #[must_use]
    pub fn new(
        lineage: CheckpointLineage,
        redo_lsn: Lsn,
        end_lsn: Lsn,
        wal_segment_size: u64,
        created_micros: u64,
        server_version: u32,
    ) -> Self {
        Self {
            lineage,
            redo_lsn,
            end_lsn,
            wal_segment_size,
            created_micros,
            server_version,
        }
    }

    /// Validates internal consistency.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Corrupt`] for a zero checkpoint id, a parent equal
    /// to the checkpoint, redo after end, or an invalid segment size.
    pub fn validate(&self) -> Result<(), WalError> {
        let id = self.lineage.checkpoint;
        if id.is_zero() {
            return Err(WalError::corrupt("checkpoint id must be non-zero"));
        }
        if self.lineage.parent == Some(id) {
            return Err(WalError::corrupt(
                "checkpoint cannot be its own parent".to_string(),
            ));
        }
        if self.redo_lsn > self.end_lsn {
            return Err(WalError::corrupt(format!(
                "checkpoint redo LSN {} is after end LSN {}",
                self.redo_lsn, self.end_lsn
            )));
        }
        SegmentNaming::new(self.lineage.timeline, self.wal_segment_size).map_err(|err| {
            WalError::corrupt(format!("checkpoint has an invalid segment size: {err}"))
        })?;
        Ok(())
    }

    /// Serializes the manifest deterministically.
    ///
    /// Every field has a fixed offset and little-endian order, so equal
    /// manifests produce identical bytes and no map iteration order can leak
    /// in.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Corrupt`] when [`validate`](Self::validate) fails.
    pub fn encode(&self) -> Result<[u8; CHECKPOINT_MANIFEST_SIZE], WalError> {
        self.validate()?;
        let mut bytes = [0u8; CHECKPOINT_MANIFEST_SIZE];
        bytes[0..4].copy_from_slice(&CHECKPOINT_MANIFEST_MAGIC.to_le_bytes());
        bytes[4..8].copy_from_slice(&CHECKPOINT_MANIFEST_VERSION.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.lineage.checkpoint.as_u64().to_le_bytes());
        let parent = self.lineage.parent.unwrap_or(CheckpointId::ZERO);
        bytes[16..24].copy_from_slice(&parent.as_u64().to_le_bytes());
        bytes[24] = u8::from(self.lineage.parent.is_some());
        bytes[25..29].copy_from_slice(&self.lineage.timeline.as_u32().to_le_bytes());
        bytes[29..37].copy_from_slice(&self.lineage.system_identifier.to_le_bytes());
        bytes[37..45].copy_from_slice(&self.lineage.seed_identifier.to_le_bytes());
        bytes[45..53].copy_from_slice(&self.redo_lsn.as_u64().to_le_bytes());
        bytes[53..61].copy_from_slice(&self.end_lsn.as_u64().to_le_bytes());
        bytes[61..69].copy_from_slice(&self.wal_segment_size.to_le_bytes());
        bytes[69..77].copy_from_slice(&self.created_micros.to_le_bytes());
        bytes[77..81].copy_from_slice(&self.server_version.to_le_bytes());
        let checksum = crc32c(&bytes[..MANIFEST_CRC_OFFSET]);
        bytes[MANIFEST_CRC_OFFSET..].copy_from_slice(&checksum.to_le_bytes());
        Ok(bytes)
    }

    /// Decodes and validates a manifest.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Corrupt`] for a short buffer, bad magic or version,
    /// checksum mismatch, inconsistent parent flag or invalid fields.
    pub fn decode(bytes: &[u8]) -> Result<Self, WalError> {
        if bytes.len() < CHECKPOINT_MANIFEST_SIZE {
            return Err(WalError::corrupt("checkpoint manifest is truncated"));
        }
        let magic = u32::from_le_bytes(bytes[0..4].try_into().expect("four-byte slice"));
        if magic != CHECKPOINT_MANIFEST_MAGIC {
            return Err(WalError::corrupt(format!(
                "checkpoint manifest magic {magic:#010X} is not {CHECKPOINT_MANIFEST_MAGIC:#010X}"
            )));
        }
        let version = u32::from_le_bytes(bytes[4..8].try_into().expect("four-byte slice"));
        if version != CHECKPOINT_MANIFEST_VERSION {
            return Err(WalError::corrupt(format!(
                "checkpoint manifest version {version} is not {CHECKPOINT_MANIFEST_VERSION}"
            )));
        }
        let stored = u32::from_le_bytes(
            bytes[MANIFEST_CRC_OFFSET..CHECKPOINT_MANIFEST_SIZE]
                .try_into()
                .expect("four-byte slice"),
        );
        let actual = crc32c(&bytes[..MANIFEST_CRC_OFFSET]);
        if stored != actual {
            return Err(WalError::corrupt(format!(
                "checkpoint manifest checksum mismatch: stored {stored:#010X}, computed {actual:#010X}"
            )));
        }
        let checkpoint = CheckpointId::new(u64::from_le_bytes(
            bytes[8..16].try_into().expect("eight-byte slice"),
        ));
        let parent_raw = u64::from_le_bytes(bytes[16..24].try_into().expect("eight-byte slice"));
        let parent = match bytes[24] {
            0 if parent_raw == 0 => None,
            0 => {
                return Err(WalError::corrupt(
                    "checkpoint parent id is set without the present flag",
                ));
            }
            1 if parent_raw != 0 => Some(CheckpointId::new(parent_raw)),
            1 => {
                return Err(WalError::corrupt(
                    "checkpoint parent flag is set without an id",
                ));
            }
            other => {
                return Err(WalError::corrupt(format!(
                    "checkpoint parent flag {other} is not 0 or 1"
                )));
            }
        };
        let manifest = Self {
            lineage: CheckpointLineage {
                checkpoint,
                parent,
                timeline: TimelineId::new(u32::from_le_bytes(
                    bytes[25..29].try_into().expect("four-byte slice"),
                )),
                system_identifier: u64::from_le_bytes(
                    bytes[29..37].try_into().expect("eight-byte slice"),
                ),
                seed_identifier: u64::from_le_bytes(
                    bytes[37..45].try_into().expect("eight-byte slice"),
                ),
            },
            redo_lsn: Lsn::new(u64::from_le_bytes(
                bytes[45..53].try_into().expect("eight-byte slice"),
            )),
            end_lsn: Lsn::new(u64::from_le_bytes(
                bytes[53..61].try_into().expect("eight-byte slice"),
            )),
            wal_segment_size: u64::from_le_bytes(
                bytes[61..69].try_into().expect("eight-byte slice"),
            ),
            created_micros: u64::from_le_bytes(bytes[69..77].try_into().expect("eight-byte slice")),
            server_version: u32::from_le_bytes(bytes[77..81].try_into().expect("four-byte slice")),
        };
        manifest.validate()?;
        Ok(manifest)
    }

    /// File name of this manifest.
    #[must_use]
    pub fn file_name(&self) -> String {
        format!(
            "{MANIFEST_PREFIX}{:016X}{MANIFEST_SUFFIX}",
            self.lineage.checkpoint.as_u64()
        )
    }

    /// Path of this manifest inside `dir`.
    #[must_use]
    pub fn path(&self, dir: impl AsRef<Path>) -> PathBuf {
        dir.as_ref().join(self.file_name())
    }

    /// Writes the manifest atomically and returns its path.
    ///
    /// The write goes through temp, fsync, rename and directory fsync, so a
    /// returned path names a complete manifest.
    ///
    /// # Errors
    ///
    /// Returns the I/O error or a validation error.
    pub fn save(&self, dir: impl AsRef<Path>) -> Result<PathBuf, WalError> {
        let path = self.path(dir);
        write_atomic(&path, &self.encode()?)?;
        Ok(path)
    }

    /// Reads and validates one manifest file.
    ///
    /// # Errors
    ///
    /// Returns the I/O error or a decode error.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, WalError> {
        let bytes = fs::read(path)?;
        Self::decode(&bytes)
    }

    /// Loads the manifest with the highest checkpoint id in `dir`.
    ///
    /// A missing directory or no manifest returns `None`.  A file whose name
    /// and embedded id disagree, or that fails to decode, is an error: it is
    /// safer to stop than to silently fall back to an older checkpoint.
    ///
    /// # Errors
    ///
    /// Returns the I/O error or a decode/consistency error.
    pub fn load_latest(dir: impl AsRef<Path>) -> Result<Option<Self>, WalError> {
        let dir = dir.as_ref();
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(WalError::Io(err)),
        };
        let mut latest: Option<Self> = None;
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if !entry.file_type()?.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(raw) = name
                .strip_prefix(MANIFEST_PREFIX)
                .and_then(|rest| rest.strip_suffix(MANIFEST_SUFFIX))
            else {
                continue;
            };
            if raw.len() != 16 || !raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                continue;
            }
            let named = CheckpointId::new(
                u64::from_str_radix(raw, 16)
                    .map_err(|err| WalError::corrupt(format!("bad checkpoint name: {err}")))?,
            );
            let manifest = Self::load(&path)?;
            if manifest.lineage.checkpoint != named {
                return Err(WalError::corrupt(format!(
                    "checkpoint manifest {name} contains id {}",
                    manifest.lineage.checkpoint
                )));
            }
            if latest
                .as_ref()
                .is_none_or(|current| manifest.lineage.checkpoint > current.lineage.checkpoint)
            {
                latest = Some(manifest);
            }
        }
        Ok(latest)
    }

    /// Checks that this manifest belongs to the history named by `control`.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Corrupt`] on a cluster, timeline or segment-size
    /// mismatch.
    pub fn lineage_matches_control(&self, control: &ControlFile) -> Result<(), WalError> {
        if self.lineage.system_identifier != control.system_identifier {
            return Err(WalError::corrupt(format!(
                "checkpoint belongs to cluster {:016X}, control file is {:016X}",
                self.lineage.system_identifier, control.system_identifier
            )));
        }
        if self.lineage.timeline != control.timeline {
            return Err(WalError::corrupt(format!(
                "checkpoint belongs to timeline {}, control file is {}",
                self.lineage.timeline, control.timeline
            )));
        }
        if self.wal_segment_size != control.wal_segment_size {
            return Err(WalError::corrupt(format!(
                "checkpoint uses segment size {}, control file uses {}",
                self.wal_segment_size, control.wal_segment_size
            )));
        }
        Ok(())
    }

    /// Checks that the checkpoint lies inside the durable WAL prefix.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Corrupt`] when the redo or end LSN is past
    /// `wal_end`.
    pub fn validate_recoverable(&self, wal_end: Lsn) -> Result<(), WalError> {
        if self.redo_lsn > wal_end {
            return Err(WalError::corrupt(format!(
                "checkpoint redo LSN {} is past the durable WAL end {wal_end}",
                self.redo_lsn
            )));
        }
        if self.end_lsn > wal_end {
            return Err(WalError::corrupt(format!(
                "checkpoint end LSN {} is past the durable WAL end {wal_end}",
                self.end_lsn
            )));
        }
        Ok(())
    }
}

/// Steps of checkpoint publication, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PublicationStage {
    /// Data pages have been written and synced.
    DataDurable,
    /// The manifest is durably in the checkpoint directory.
    ManifestDurable,
    /// The control file names the new checkpoint.
    ControlInstalled,
    /// WAL segments below the redo LSN have been retired.
    LogTruncated,
}

/// The result of a completed publication.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishedCheckpoint {
    /// The manifest that was written.
    pub manifest: CheckpointManifest,
    /// Path of the durable manifest.
    pub manifest_path: PathBuf,
    /// The control file that was installed.
    pub control: ControlFile,
}

/// Publishes a checkpoint in the crash-safe order.
///
/// `flush_data` must make the checkpoint's data durable.  `truncate_log` is
/// called with the redo LSN only after the manifest and control file are
/// durable.  `hook` runs after each stage and may return an error to simulate a
/// crash at that barrier; earlier stages stay on disk.
///
/// # Errors
///
/// Returns an error from any stage, or [`WalError::Corrupt`] when the manifest
/// does not belong to the existing control file or would move the checkpoint
/// backwards.
pub fn publish_checkpoint<F, T, H>(
    dir: impl AsRef<Path>,
    control_path: impl AsRef<Path>,
    manifest: &CheckpointManifest,
    control_state: ControlFileState,
    flush_data: F,
    truncate_log: T,
    hook: &mut H,
) -> Result<PublishedCheckpoint, WalError>
where
    F: FnOnce() -> Result<(), WalError>,
    T: FnOnce(Lsn) -> Result<(), WalError>,
    H: FnMut(PublicationStage) -> Result<(), WalError>,
{
    let dir = dir.as_ref();
    let control_path = control_path.as_ref();
    manifest.validate()?;

    let previous = match ControlFile::read(control_path) {
        Ok(control) => Some(control),
        Err(WalError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    if let Some(control) = &previous {
        manifest.lineage_matches_control(control)?;
        if control.checkpoint_lsn > manifest.end_lsn {
            return Err(WalError::corrupt(format!(
                "checkpoint {} at {} would move the control file backwards from {}",
                manifest.lineage.checkpoint, manifest.end_lsn, control.checkpoint_lsn
            )));
        }
    }

    flush_data()?;
    hook(PublicationStage::DataDurable)?;

    let manifest_path = manifest.save(dir)?;
    hook(PublicationStage::ManifestDurable)?;

    let control = ControlFile::new(
        manifest.lineage.system_identifier,
        manifest.wal_segment_size,
        manifest.lineage.timeline,
    )
    .with_lsns(manifest.end_lsn, manifest.redo_lsn)
    .with_state(control_state);
    control.write_atomic(control_path)?;
    hook(PublicationStage::ControlInstalled)?;

    truncate_log(manifest.redo_lsn)?;
    hook(PublicationStage::LogTruncated)?;

    Ok(PublishedCheckpoint {
        manifest: manifest.clone(),
        manifest_path,
        control,
    })
}

/// Which checkpoint recovery should trust.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckpointRecovery {
    /// Neither a manifest nor a control checkpoint exists.
    None,
    /// The manifest and control file agree.
    Installed(CheckpointManifest),
    /// The manifest is durable but the control file still names an older
    /// checkpoint; the caller should install the manifest.
    ManifestAhead(CheckpointManifest),
    /// The control file is newer than any manifest; the manifest directory is
    /// stale or absent.
    ControlAhead(ControlFile),
}

/// Chooses the authoritative checkpoint after a crash.
///
/// The control file and the newest manifest must agree on lineage.  A manifest
/// ahead of the control file is safe because WAL truncation only happens after
/// the control file is installed.  A control checkpoint whose redo LSN is past
/// `wal_end` is a hard error: it claims history that the WAL no longer has.
///
/// # Errors
///
/// Returns [`WalError::Corrupt`] for a lineage mismatch, a mixed LSN/id pair, a
/// checkpoint beyond the durable WAL, or an unreadable manifest.
pub fn recover_checkpoint(
    dir: impl AsRef<Path>,
    control: &ControlFile,
    wal_end: Lsn,
) -> Result<CheckpointRecovery, WalError> {
    if control.redo_lsn > wal_end {
        return Err(WalError::corrupt(format!(
            "control file redo LSN {} is past the durable WAL end {wal_end}",
            control.redo_lsn
        )));
    }
    if control.checkpoint_lsn > wal_end {
        return Err(WalError::corrupt(format!(
            "control file checkpoint LSN {} is past the durable WAL end {wal_end}",
            control.checkpoint_lsn
        )));
    }
    let Some(manifest) = CheckpointManifest::load_latest(dir)? else {
        return Ok(
            if control.checkpoint_lsn.is_zero() && control.redo_lsn.is_zero() {
                CheckpointRecovery::None
            } else {
                CheckpointRecovery::ControlAhead(control.clone())
            },
        );
    };
    manifest.lineage_matches_control(control)?;

    match control.checkpoint_lsn.cmp(&manifest.end_lsn) {
        std::cmp::Ordering::Equal => {
            if control.redo_lsn != manifest.redo_lsn {
                return Err(WalError::corrupt(format!(
                    "control file and checkpoint {} agree on the end LSN but not the redo LSN: control {}, manifest {}",
                    manifest.lineage.checkpoint, control.redo_lsn, manifest.redo_lsn
                )));
            }
            manifest.validate_recoverable(wal_end)?;
            Ok(CheckpointRecovery::Installed(manifest))
        }
        std::cmp::Ordering::Less => {
            manifest.validate_recoverable(wal_end)?;
            Ok(CheckpointRecovery::ManifestAhead(manifest))
        }
        std::cmp::Ordering::Greater => Ok(CheckpointRecovery::ControlAhead(control.clone())),
    }
}

/// Removes active and sealed WAL segments that end before `boundary`.
///
/// The segment containing `boundary` is kept, as are `.ready` and `.done`
/// files, which belong to archival.  The directory is fsynced when anything
/// was removed.
///
/// # Errors
///
/// Returns the I/O error.
pub fn retire_segments_before(
    dir: impl AsRef<Path>,
    naming: &SegmentNaming,
    boundary: Lsn,
) -> Result<Vec<u64>, WalError> {
    let dir = dir.as_ref();
    let keep = naming.segment_number(boundary);
    let mut removed = Vec::new();
    for segment in 0..keep {
        for path in [naming.path(dir, segment), naming.sealed_path(dir, segment)] {
            match fs::remove_file(&path) {
                Ok(()) => removed.push(segment),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(WalError::Io(err)),
            }
        }
    }
    removed.sort_unstable();
    removed.dedup();
    if !removed.is_empty() {
        crate::fsutil::fsync_dir(dir)?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs;

    use super::{
        CHECKPOINT_MANIFEST_MAGIC, CHECKPOINT_MANIFEST_SIZE, CHECKPOINT_MANIFEST_VERSION,
        CheckpointId, CheckpointLineage, CheckpointManifest, CheckpointRecovery, PublicationStage,
        publish_checkpoint, recover_checkpoint, retire_segments_before,
    };
    use crate::control::{ControlFile, ControlFileState};
    use crate::error::WalError;
    use crate::lsn::Lsn;
    use crate::segment::SegmentNaming;
    use crate::test_support::TempDir;
    use crate::timeline::TimelineId;

    const SEGMENT_SIZE: u64 = 16;

    fn lineage(id: u64) -> CheckpointLineage {
        CheckpointLineage {
            checkpoint: CheckpointId::new(id),
            parent: if id > 1 {
                Some(CheckpointId::new(id - 1))
            } else {
                None
            },
            timeline: TimelineId::FIRST,
            system_identifier: 0x1234_5678,
            seed_identifier: 0xABCD,
        }
    }

    fn manifest(id: u64) -> CheckpointManifest {
        CheckpointManifest::new(
            lineage(id),
            Lsn::new(20),
            Lsn::new(40),
            SEGMENT_SIZE,
            1_700_000_000_000_000,
            1,
        )
    }

    fn old_control(checkpoint: u64, redo: u64) -> ControlFile {
        ControlFile::new(0x1234_5678, SEGMENT_SIZE, TimelineId::FIRST)
            .with_lsns(Lsn::new(checkpoint), Lsn::new(redo))
            .with_state(ControlFileState::Running)
    }

    #[test]
    fn manifest_roundtrips_and_is_deterministic() {
        let manifest = manifest(2);
        let first = manifest.encode().unwrap();
        let second = manifest.encode().unwrap();
        assert_eq!(first, second);
        assert_eq!(first.len(), CHECKPOINT_MANIFEST_SIZE);
        assert_eq!(
            u32::from_le_bytes(first[0..4].try_into().unwrap()),
            CHECKPOINT_MANIFEST_MAGIC
        );
        assert_eq!(
            u32::from_le_bytes(first[4..8].try_into().unwrap()),
            CHECKPOINT_MANIFEST_VERSION
        );
        assert_eq!(CheckpointManifest::decode(&first).unwrap(), manifest);
    }

    #[test]
    fn manifest_field_changes_are_visible_in_the_bytes() {
        let base = manifest(2).encode().unwrap();
        let mut changed = manifest(3);
        assert_ne!(changed.encode().unwrap(), base);
        changed.redo_lsn = Lsn::new(21);
        let encoded = changed.encode().unwrap();
        assert_ne!(encoded, base);
        assert_eq!(CheckpointManifest::decode(&encoded).unwrap(), changed);
    }

    #[test]
    fn manifest_rejects_corruption_and_bad_fields() {
        let encoded = manifest(2).encode().unwrap();

        let mut corrupt = encoded;
        corrupt[50] ^= 0xFF;
        assert!(
            CheckpointManifest::decode(&corrupt)
                .unwrap_err()
                .is_corrupt()
        );

        let mut wrong_magic = encoded;
        wrong_magic[0] ^= 0xFF;
        assert!(
            CheckpointManifest::decode(&wrong_magic)
                .unwrap_err()
                .is_corrupt()
        );

        assert!(
            CheckpointManifest::decode(&encoded[..CHECKPOINT_MANIFEST_SIZE - 1])
                .unwrap_err()
                .is_corrupt()
        );

        let mut bad_parent = encoded;
        bad_parent[24] = 0;
        let checksum = rusty_storage::crc32c(&bad_parent[..81]);
        bad_parent[81..85].copy_from_slice(&checksum.to_le_bytes());
        assert!(
            CheckpointManifest::decode(&bad_parent)
                .unwrap_err()
                .is_corrupt()
        );
    }

    #[test]
    fn manifest_rejects_invalid_lineage_and_lsns() {
        let mut zero = manifest(2);
        zero.lineage.checkpoint = CheckpointId::ZERO;
        assert!(zero.validate().is_err());

        let mut self_parent = manifest(2);
        self_parent.lineage.parent = Some(CheckpointId::new(2));
        assert!(self_parent.validate().is_err());

        let mut backwards = manifest(2);
        backwards.redo_lsn = Lsn::new(41);
        assert!(backwards.validate().is_err());
    }

    #[test]
    fn latest_manifest_wins_and_names_must_match_contents() {
        let dir = TempDir::new("checkpoint_latest");
        assert!(
            CheckpointManifest::load_latest(dir.path())
                .unwrap()
                .is_none()
        );
        manifest(1).save(dir.path()).unwrap();
        manifest(3).save(dir.path()).unwrap();
        manifest(2).save(dir.path()).unwrap();
        let latest = CheckpointManifest::load_latest(dir.path())
            .unwrap()
            .unwrap();
        assert_eq!(latest.lineage.checkpoint, CheckpointId::new(3));

        let path = dir.path().join("checkpoint-0000000000000009.manifest");
        fs::write(&path, manifest(1).encode().unwrap()).unwrap();
        assert!(CheckpointManifest::load_latest(dir.path()).is_err());
    }

    #[test]
    fn lineage_mismatch_is_rejected() {
        let manifest = manifest(2);
        manifest
            .lineage_matches_control(&old_control(10, 5))
            .unwrap();
        let mut control = old_control(10, 5);
        control.system_identifier += 1;
        assert!(manifest.lineage_matches_control(&control).is_err());
        let mut control = old_control(10, 5);
        control.timeline = TimelineId::new(2);
        assert!(manifest.lineage_matches_control(&control).is_err());
        let mut control = old_control(10, 5);
        control.wal_segment_size = 32;
        assert!(manifest.lineage_matches_control(&control).is_err());
    }

    #[test]
    fn recoverable_checkpoint_must_lie_in_the_durable_wal() {
        let manifest = manifest(2);
        manifest.validate_recoverable(Lsn::new(40)).unwrap();
        assert!(
            manifest
                .validate_recoverable(Lsn::new(39))
                .unwrap_err()
                .is_corrupt()
        );
        let mut early = manifest;
        early.redo_lsn = Lsn::new(41);
        early.end_lsn = Lsn::new(50);
        assert!(early.validate_recoverable(Lsn::new(45)).is_err());
    }

    #[test]
    fn publication_runs_stages_in_order() {
        let dir = TempDir::new("checkpoint_order");
        let control_path = dir.path().join("pg_control");
        old_control(10, 5).write_atomic(&control_path).unwrap();
        let manifest = manifest(2);
        let seen = RefCell::new(Vec::new());
        let published = publish_checkpoint(
            dir.path(),
            &control_path,
            &manifest,
            ControlFileState::Running,
            || {
                seen.borrow_mut().push("data");
                Ok(())
            },
            |boundary| {
                seen.borrow_mut().push("truncate");
                assert_eq!(boundary, manifest.redo_lsn);
                Ok(())
            },
            &mut |stage| {
                seen.borrow_mut().push(match stage {
                    PublicationStage::DataDurable => "data-hook",
                    PublicationStage::ManifestDurable => "manifest-hook",
                    PublicationStage::ControlInstalled => "control-hook",
                    PublicationStage::LogTruncated => "truncate-hook",
                });
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            seen.into_inner(),
            [
                "data",
                "data-hook",
                "manifest-hook",
                "control-hook",
                "truncate",
                "truncate-hook"
            ]
        );
        assert_eq!(published.manifest, manifest);
        assert!(published.manifest_path.exists());
        assert_eq!(ControlFile::read(&control_path).unwrap(), published.control);
    }

    #[test]
    fn crash_at_every_barrier_keeps_a_consistent_state() {
        for target in [
            PublicationStage::DataDurable,
            PublicationStage::ManifestDurable,
            PublicationStage::ControlInstalled,
            PublicationStage::LogTruncated,
        ] {
            let dir = TempDir::new("checkpoint_crash");
            let control_path = dir.path().join("pg_control");
            old_control(10, 5).write_atomic(&control_path).unwrap();
            let manifest = manifest(2);
            let truncated = RefCell::new(false);
            let mut reached = Vec::new();
            let result = publish_checkpoint(
                dir.path(),
                &control_path,
                &manifest,
                ControlFileState::Running,
                || Ok(()),
                |_boundary| {
                    *truncated.borrow_mut() = true;
                    Ok(())
                },
                &mut |stage| {
                    reached.push(stage);
                    if stage == target {
                        Err(WalError::corrupt(format!("injected crash at {stage:?}")))
                    } else {
                        Ok(())
                    }
                },
            );
            assert!(result.is_err(), "crash at {target:?}");
            assert_eq!(reached.last(), Some(&target));

            let manifest_on_disk = CheckpointManifest::load_latest(dir.path())
                .unwrap()
                .is_some();
            let control = ControlFile::read(&control_path).unwrap();
            let control_installed =
                control.checkpoint_lsn == manifest.end_lsn && control.redo_lsn == manifest.redo_lsn;

            assert_eq!(
                manifest_on_disk,
                target >= PublicationStage::ManifestDurable,
                "manifest at {target:?}"
            );
            assert_eq!(
                control_installed,
                target >= PublicationStage::ControlInstalled,
                "control at {target:?}"
            );
            assert_eq!(
                *truncated.borrow(),
                target >= PublicationStage::LogTruncated,
                "truncation at {target:?}"
            );
            if *truncated.borrow() {
                assert!(manifest_on_disk && control_installed);
            }

            let recovery = recover_checkpoint(dir.path(), &control, Lsn::new(64)).unwrap();
            match target {
                PublicationStage::DataDurable => {
                    assert!(matches!(recovery, CheckpointRecovery::ControlAhead(_)));
                }
                PublicationStage::ManifestDurable => {
                    assert_eq!(
                        recovery,
                        CheckpointRecovery::ManifestAhead(manifest.clone())
                    );
                }
                PublicationStage::ControlInstalled | PublicationStage::LogTruncated => {
                    assert_eq!(recovery, CheckpointRecovery::Installed(manifest.clone()));
                }
            }
        }
    }

    #[test]
    fn publication_refuses_to_move_backwards_or_across_lineages() {
        let dir = TempDir::new("checkpoint_refuse");
        let control_path = dir.path().join("pg_control");
        old_control(100, 5).write_atomic(&control_path).unwrap();
        let mut noop_hook = |_stage: PublicationStage| Ok(());
        let err = publish_checkpoint(
            dir.path(),
            &control_path,
            &manifest(2),
            ControlFileState::Running,
            || Ok(()),
            |_| Ok(()),
            &mut noop_hook,
        )
        .unwrap_err();
        assert!(err.is_corrupt(), "{err}");

        let mut control = old_control(10, 5);
        control.system_identifier = 7;
        control.write_atomic(&control_path).unwrap();
        let err = publish_checkpoint(
            dir.path(),
            &control_path,
            &manifest(2),
            ControlFileState::Running,
            || Ok(()),
            |_| Ok(()),
            &mut noop_hook,
        )
        .unwrap_err();
        assert!(err.is_corrupt(), "{err}");
    }

    #[test]
    fn recovery_rejects_control_state_past_the_wal_end() {
        let dir = TempDir::new("checkpoint_d10");
        let control = old_control(100, 90);
        let err = recover_checkpoint(dir.path(), &control, Lsn::new(80)).unwrap_err();
        assert!(err.is_corrupt(), "{err}");
        assert!(err.to_string().contains("past the durable WAL end"));
    }

    #[test]
    fn recovery_rejects_mixed_lsns() {
        let dir = TempDir::new("checkpoint_mixed");
        let manifest = manifest(2);
        manifest.save(dir.path()).unwrap();
        let control = old_control(40, 21);
        let err = recover_checkpoint(dir.path(), &control, Lsn::new(64)).unwrap_err();
        assert!(err.is_corrupt(), "{err}");
    }

    #[test]
    fn recovery_reports_none_without_any_checkpoint() {
        let dir = TempDir::new("checkpoint_none");
        let control = ControlFile::new(1, SEGMENT_SIZE, TimelineId::FIRST);
        assert_eq!(
            recover_checkpoint(dir.path(), &control, Lsn::ZERO).unwrap(),
            CheckpointRecovery::None
        );
    }

    #[test]
    fn retirement_keeps_the_boundary_segment_and_archival_files() {
        let dir = TempDir::new("checkpoint_retire");
        let naming = SegmentNaming::new(TimelineId::FIRST, SEGMENT_SIZE).unwrap();
        for segment in 0..4 {
            fs::write(naming.path(dir.path(), segment), [0u8; 16]).unwrap();
        }
        fs::write(naming.sealed_path(dir.path(), 0), [0u8; 16]).unwrap();
        fs::write(naming.ready_path(dir.path(), 0), [0u8; 16]).unwrap();
        let removed = retire_segments_before(dir.path(), &naming, Lsn::new(20)).unwrap();
        assert_eq!(removed, vec![0]);
        assert!(!naming.path(dir.path(), 0).exists());
        assert!(!naming.sealed_path(dir.path(), 0).exists());
        assert!(naming.ready_path(dir.path(), 0).exists());
        for segment in 1..4 {
            assert!(naming.path(dir.path(), segment).exists());
        }
    }
}
