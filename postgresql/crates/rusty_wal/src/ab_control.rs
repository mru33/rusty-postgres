//! A/B control records.
//!
//! The control file is stored twice.  Each slot carries a generation number, a
//! [`ControlFile`] and its own CRC32C.  Writes alternate between the slots with
//! an increasing generation, so a torn or corrupt newest slot can always fall
//! back to the previous valid one.

use std::fs;
use std::path::Path;

use rusty_storage::crc32c;

use crate::control::ControlFile;
use crate::error::WalError;
use crate::fsutil::write_atomic;

/// Size of one A/B slot in bytes.
pub const AB_SLOT_SIZE: usize = 76;

/// Size of the complete A/B control record in bytes.
pub const AB_CONTROL_SIZE: usize = AB_SLOT_SIZE * 2;

const GENERATION_OFFSET: usize = 0;
const CONTROL_OFFSET: usize = 8;
const SLOT_CHECKSUM_OFFSET: usize = 72;

/// One generation of the control record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AbSlot {
    /// Monotonically increasing generation.
    pub generation: u64,
    /// The control file written at this generation.
    pub control: ControlFile,
}

/// Two control slots, either of which may be invalid.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AbControl {
    slots: [Option<AbSlot>; 2],
}

impl AbControl {
    /// Creates an empty A/B control record.
    pub fn new() -> Self {
        Self::default()
    }

    /// The valid slots.
    pub fn slots(&self) -> &[Option<AbSlot>; 2] {
        &self.slots
    }

    /// The valid slot with the highest generation.
    pub fn latest(&self) -> Option<&AbSlot> {
        self.latest_index().map(|(_, slot)| slot)
    }

    /// The index and value of the latest valid slot.
    pub fn latest_index(&self) -> Option<(usize, &AbSlot)> {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| slot.as_ref().map(|slot| (index, slot)))
            .max_by_key(|(_, slot)| slot.generation)
    }

    /// Serializes both slots.
    pub fn encode(&self) -> [u8; AB_CONTROL_SIZE] {
        let mut out = [0u8; AB_CONTROL_SIZE];
        for (index, slot) in self.slots.iter().enumerate() {
            let Some(slot) = slot else {
                continue;
            };
            let start = index * AB_SLOT_SIZE;
            let bytes = &mut out[start..start + AB_SLOT_SIZE];
            bytes[GENERATION_OFFSET..GENERATION_OFFSET + 8]
                .copy_from_slice(&slot.generation.to_le_bytes());
            bytes[CONTROL_OFFSET..SLOT_CHECKSUM_OFFSET].copy_from_slice(&slot.control.encode());
            let checksum = crc32c(&bytes[..SLOT_CHECKSUM_OFFSET]);
            bytes[SLOT_CHECKSUM_OFFSET..].copy_from_slice(&checksum.to_le_bytes());
        }
        out
    }

    /// Decodes both slots, discarding any that are invalid.
    pub fn decode(bytes: &[u8]) -> Result<Self, WalError> {
        if bytes.len() < AB_CONTROL_SIZE {
            return Err(WalError::corrupt("A/B control record is truncated"));
        }
        let mut slots = [None, None];
        for (index, slot) in slots.iter_mut().enumerate() {
            let start = index * AB_SLOT_SIZE;
            let chunk = &bytes[start..start + AB_SLOT_SIZE];
            if chunk.iter().all(|&byte| byte == 0) {
                continue;
            }
            let generation = u64::from_le_bytes(
                chunk[GENERATION_OFFSET..GENERATION_OFFSET + 8]
                    .try_into()
                    .expect("eight-byte slice"),
            );
            if generation == 0 {
                continue;
            }
            let stored = u32::from_le_bytes(
                chunk[SLOT_CHECKSUM_OFFSET..]
                    .try_into()
                    .expect("four-byte slice"),
            );
            if crc32c(&chunk[..SLOT_CHECKSUM_OFFSET]) != stored {
                continue;
            }
            if let Ok(control) = ControlFile::decode(&chunk[CONTROL_OFFSET..SLOT_CHECKSUM_OFFSET]) {
                *slot = Some(AbSlot {
                    generation,
                    control,
                });
            }
        }
        Ok(Self { slots })
    }

    /// Reads an A/B control record from disk.
    pub fn read(path: impl AsRef<Path>) -> Result<Self, WalError> {
        let bytes = fs::read(path)?;
        Self::decode(&bytes)
    }

    /// Reads the newest valid slot from disk.
    pub fn read_latest(path: impl AsRef<Path>) -> Result<AbSlot, WalError> {
        let control = Self::read(path)?;
        control
            .latest()
            .cloned()
            .ok_or_else(|| WalError::corrupt("no valid A/B control slot"))
    }

    /// Writes both slots atomically.
    pub fn write_atomic(&self, path: impl AsRef<Path>) -> Result<(), WalError> {
        write_atomic(path.as_ref(), &self.encode())
    }

    /// Writes `control` into the slot that is not the newest, bumping the
    /// generation, and returns the new slot.
    ///
    /// If the newest slot is corrupt it is simply overwritten, which is the
    /// rollback path.
    pub fn update(path: impl AsRef<Path>, control: ControlFile) -> Result<AbSlot, WalError> {
        let path = path.as_ref();
        let existing = if path.exists() {
            Self::read(path)?
        } else {
            Self::new()
        };
        let (index, generation) = match existing.latest_index() {
            Some((index, slot)) => (
                (index + 1) % 2,
                slot.generation.checked_add(1).ok_or_else(|| {
                    WalError::InvalidConfig("A/B generation overflow".to_string())
                })?,
            ),
            None => (0, 1),
        };
        let slot = AbSlot {
            generation,
            control,
        };
        let mut slots = existing.slots;
        slots[index] = Some(slot.clone());
        Self { slots }.write_atomic(path)?;
        Ok(slot)
    }
}

#[cfg(test)]
mod tests {
    use super::{AB_CONTROL_SIZE, AB_SLOT_SIZE, AbControl, AbSlot};
    use crate::control::{ControlFile, ControlFileState};
    use crate::lsn::Lsn;
    use crate::test_support::TempDir;
    use crate::timeline::TimelineId;

    fn control(value: u64) -> ControlFile {
        ControlFile::new(7, 1024, TimelineId::FIRST)
            .with_lsns(Lsn::new(value), Lsn::new(value / 2))
            .with_state(ControlFileState::Running)
    }

    #[test]
    fn ab_control_roundtrip_keeps_both_slots() {
        let ab = AbControl {
            slots: [
                Some(AbSlot {
                    generation: 4,
                    control: control(100),
                }),
                Some(AbSlot {
                    generation: 5,
                    control: control(200),
                }),
            ],
        };
        let encoded = ab.encode();
        assert_eq!(encoded.len(), AB_CONTROL_SIZE);
        let decoded = AbControl::decode(&encoded).unwrap();
        assert_eq!(decoded, ab);
        assert_eq!(decoded.latest().unwrap().generation, 5);
        assert_eq!(
            decoded.latest().unwrap().control.checkpoint_lsn,
            Lsn::new(200)
        );
    }

    #[test]
    fn update_alternates_slots_and_bumps_generation() {
        let dir = TempDir::new("ab_update");
        let path = dir.path().join("pg_control_ab");
        let first = AbControl::update(&path, control(10)).unwrap();
        assert_eq!(first.generation, 1);
        let second = AbControl::update(&path, control(20)).unwrap();
        assert_eq!(second.generation, 2);
        let third = AbControl::update(&path, control(30)).unwrap();
        assert_eq!(third.generation, 3);
        let ab = AbControl::read(&path).unwrap();
        assert_eq!(ab.latest().unwrap().generation, 3);
        let valid = ab.slots().iter().flatten().count();
        assert_eq!(valid, 2);
        assert_eq!(AbControl::read_latest(&path).unwrap().generation, 3);
    }

    #[test]
    fn corrupt_newest_slot_rolls_back_to_previous() {
        let dir = TempDir::new("ab_rollback");
        let path = dir.path().join("pg_control_ab");
        AbControl::update(&path, control(10)).unwrap();
        AbControl::update(&path, control(20)).unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        // The newest generation lives in the second slot; damage it.
        bytes[AB_SLOT_SIZE + 20] ^= 0xFF;
        std::fs::write(&path, &bytes).unwrap();
        let latest = AbControl::read_latest(&path).unwrap();
        assert_eq!(latest.generation, 1);
        assert_eq!(latest.control.checkpoint_lsn, Lsn::new(10));
    }

    #[test]
    fn both_slots_invalid_is_reported() {
        let dir = TempDir::new("ab_invalid");
        let path = dir.path().join("pg_control_ab");
        AbControl::update(&path, control(10)).unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[20] ^= 0xFF;
        std::fs::write(&path, &bytes).unwrap();
        let ab = AbControl::read(&path).unwrap();
        assert_eq!(ab.latest(), None);
        assert!(AbControl::read_latest(&path).is_err());
        assert!(AbControl::decode(&[0u8; 10]).unwrap_err().is_corrupt());
    }

    #[test]
    fn ab_write_is_atomic_and_leaves_no_temp_file() {
        let dir = TempDir::new("ab_atomic");
        let path = dir.path().join("pg_control_ab");
        AbControl::update(&path, control(10)).unwrap();
        AbControl::update(&path, control(20)).unwrap();
        assert!(!dir.path().join("pg_control_ab.tmp").exists());
        assert_eq!(AbControl::read_latest(&path).unwrap().generation, 2);
    }
}
