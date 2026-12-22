//! Relation forks: the free-space map and the visibility map.
//!
//! PostgreSQL keeps auxiliary per-relation data in *forks*: `<rel>.fsm` holds
//! the free space available on each block and `<rel>.vm` holds two status bits
//! per block (all-visible and all-frozen).  Both forks are small files with a
//! fixed, checksummed header followed by a packed payload.
//!
//! The header is 24 bytes:
//!
//! | offset | size | field |
//! |--------|------|-------|
//! | 0      | 4    | magic |
//! | 4      | 2    | format version |
//! | 6      | 1    | fork kind |
//! | 7      | 1    | reserved (zero) |
//! | 8      | 4    | number of blocks |
//! | 12     | 4    | payload length |
//! | 16     | 4    | CRC32C of the header (checksum field zero) and payload |
//! | 20     | 4    | reserved (zero) |
//!
//! A damaged or truncated fork is rejected on open instead of being trusted.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::checksum::crc32c;
use crate::error::StorageError;

const HEADER_SIZE: usize = 24;
const MAGIC: u32 = 0x5250_464B;
const VERSION: u16 = 1;
const CHECKSUM_OFFSET: usize = 16;

/// Largest block number a fork accepts, bounding an accidental allocation.
pub const MAX_FORK_BLOCKS: u32 = 0x00FF_FFFF;

/// Appends `.fsm` to a relation path.
#[must_use]
pub fn fsm_path(base: &Path) -> PathBuf {
    append_suffix(base, ".fsm")
}

/// Appends `.vm` to a relation path.
#[must_use]
pub fn vm_path(base: &Path) -> PathBuf {
    append_suffix(base, ".vm")
}

fn append_suffix(base: &Path, suffix: &str) -> PathBuf {
    let mut name = base.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ForkKind {
    FreeSpace,
    Visibility,
}

impl ForkKind {
    fn as_u8(self) -> u8 {
        match self {
            Self::FreeSpace => 1,
            Self::Visibility => 2,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::FreeSpace => "free-space map",
            Self::Visibility => "visibility map",
        }
    }
}

fn encode(kind: ForkKind, nblocks: u32, payload: &[u8]) -> Result<Vec<u8>, StorageError> {
    let payload_len = u32::try_from(payload.len()).map_err(|_| StorageError::NoSpace)?;
    let mut bytes = vec![0u8; HEADER_SIZE + payload.len()];
    bytes[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    bytes[4..6].copy_from_slice(&VERSION.to_le_bytes());
    bytes[6] = kind.as_u8();
    bytes[8..12].copy_from_slice(&nblocks.to_le_bytes());
    bytes[12..16].copy_from_slice(&payload_len.to_le_bytes());
    bytes[HEADER_SIZE..].copy_from_slice(payload);
    let checksum = crc32c(&bytes);
    bytes[CHECKSUM_OFFSET..CHECKSUM_OFFSET + 4].copy_from_slice(&checksum.to_le_bytes());
    Ok(bytes)
}

fn decode(bytes: &[u8], expected: ForkKind) -> Result<(u32, &[u8]), StorageError> {
    if bytes.len() < HEADER_SIZE {
        return Err(StorageError::Corrupt(format!(
            "{} header is truncated ({} bytes)",
            expected.name(),
            bytes.len()
        )));
    }
    let magic = read_u32(bytes, 0);
    if magic != MAGIC {
        return Err(StorageError::Corrupt(format!(
            "{} magic {magic:#010X} is not {MAGIC:#010X}",
            expected.name()
        )));
    }
    let version = read_u16(bytes, 4);
    if version != VERSION {
        return Err(StorageError::Corrupt(format!(
            "{} version {version} is not {VERSION}",
            expected.name()
        )));
    }
    if bytes[6] != expected.as_u8() {
        return Err(StorageError::Corrupt(format!(
            "{} has fork kind {} instead of {}",
            expected.name(),
            bytes[6],
            expected.as_u8()
        )));
    }
    let nblocks = read_u32(bytes, 8);
    let payload_len = read_u32(bytes, 12) as usize;
    let payload = &bytes[HEADER_SIZE..];
    if payload.len() != payload_len {
        return Err(StorageError::Corrupt(format!(
            "{} payload is {} bytes, header says {payload_len}",
            expected.name(),
            payload.len()
        )));
    }
    let stored = read_u32(bytes, CHECKSUM_OFFSET);
    let mut checked = bytes.to_vec();
    checked[CHECKSUM_OFFSET..CHECKSUM_OFFSET + 4].fill(0);
    let actual = crc32c(&checked);
    if stored != actual {
        return Err(StorageError::Corrupt(format!(
            "{} checksum mismatch: stored {stored:#010X}, computed {actual:#010X}",
            expected.name()
        )));
    }
    Ok((nblocks, payload))
}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(
        bytes[offset..offset + 2]
            .try_into()
            .expect("the field is exactly two bytes"),
    )
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(
        bytes[offset..offset + 4]
            .try_into()
            .expect("the field is exactly four bytes"),
    )
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, StorageError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(StorageError::Io(err)),
    }
}

fn write_checked(path: &Path, bytes: &[u8]) -> Result<(), StorageError> {
    let mut file = fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// The free-space map of one relation.
///
/// Each block stores the number of free bytes available on its page.  Entries
/// are 16-bit, so a page with more than 65535 free bytes is recorded as 65535.
#[derive(Debug)]
pub struct FreeSpaceMap {
    path: PathBuf,
    entries: Vec<u16>,
    dirty: bool,
}

impl FreeSpaceMap {
    /// Opens `path`, loading existing entries, or starts empty when it does not
    /// exist.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the file cannot be read and
    /// [`StorageError::Corrupt`] when its header, checksum or payload is bad.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = path.as_ref().to_path_buf();
        let Some(bytes) = read_optional(&path)? else {
            return Ok(Self {
                path,
                entries: Vec::new(),
                dirty: false,
            });
        };
        let (nblocks, payload) = decode(&bytes, ForkKind::FreeSpace)?;
        let expected = (nblocks as usize)
            .checked_mul(2)
            .ok_or_else(|| StorageError::Corrupt("free-space map size overflows".into()))?;
        if payload.len() != expected {
            return Err(StorageError::Corrupt(format!(
                "free-space map has {} payload bytes for {nblocks} blocks, expected {expected}",
                payload.len()
            )));
        }
        let entries = payload
            .chunks_exact(2)
            .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
            .collect();
        Ok(Self {
            path,
            entries,
            dirty: false,
        })
    }

    /// Returns the fork path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the number of tracked blocks.
    #[must_use]
    pub fn nblocks(&self) -> u32 {
        u32::try_from(self.entries.len()).unwrap_or(u32::MAX)
    }

    /// Returns the recorded free space for `block`.
    #[must_use]
    pub fn free_space(&self, block: u32) -> Option<u16> {
        self.entries.get(block as usize).copied()
    }

    /// Records `free_space` bytes free on `block`, extending the map if needed.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::NoSpace`] when `block` exceeds
    /// [`MAX_FORK_BLOCKS`].
    pub fn set_free_space(&mut self, block: u32, free_space: usize) -> Result<(), StorageError> {
        if block > MAX_FORK_BLOCKS {
            return Err(StorageError::NoSpace);
        }
        let index = block as usize;
        if self.entries.len() <= index {
            self.entries.resize(index + 1, 0);
        }
        let value = u16::try_from(free_space).unwrap_or(u16::MAX);
        if self.entries[index] != value {
            self.entries[index] = value;
            self.dirty = true;
        }
        Ok(())
    }

    /// Returns the first block with at least `min_free_space` free bytes.
    #[must_use]
    pub fn find_page(&self, min_free_space: usize) -> Option<u32> {
        self.entries
            .iter()
            .position(|&free| usize::from(free) >= min_free_space)
            .and_then(|index| u32::try_from(index).ok())
    }

    /// Returns `true` when entries have changed since the last flush.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Writes the map to its fork file and syncs it to stable storage.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the file cannot be written.
    pub fn flush(&mut self) -> Result<(), StorageError> {
        let mut payload = Vec::with_capacity(self.entries.len() * 2);
        for entry in &self.entries {
            payload.extend_from_slice(&entry.to_le_bytes());
        }
        let bytes = encode(ForkKind::FreeSpace, self.nblocks(), &payload)?;
        write_checked(&self.path, &bytes)?;
        self.dirty = false;
        Ok(())
    }
}

/// The visibility map of one relation.
///
/// Two bits are stored per block: bit `2n` marks the block all-visible and bit
/// `2n + 1` marks it all-frozen.
#[derive(Debug)]
pub struct VisibilityMap {
    path: PathBuf,
    nblocks: u32,
    bits: Vec<u8>,
    dirty: bool,
}

impl VisibilityMap {
    /// Opens `path`, loading existing bits, or starts empty when it does not
    /// exist.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the file cannot be read and
    /// [`StorageError::Corrupt`] when its header, checksum or payload is bad.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = path.as_ref().to_path_buf();
        let Some(bytes) = read_optional(&path)? else {
            return Ok(Self {
                path,
                nblocks: 0,
                bits: Vec::new(),
                dirty: false,
            });
        };
        let (nblocks, payload) = decode(&bytes, ForkKind::Visibility)?;
        let expected = visibility_bytes(nblocks)?;
        if payload.len() != expected {
            return Err(StorageError::Corrupt(format!(
                "visibility map has {} payload bytes for {nblocks} blocks, expected {expected}",
                payload.len()
            )));
        }
        Ok(Self {
            path,
            nblocks,
            bits: payload.to_vec(),
            dirty: false,
        })
    }

    /// Returns the fork path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the number of tracked blocks.
    #[must_use]
    pub fn nblocks(&self) -> u32 {
        self.nblocks
    }

    /// Returns `true` when `block` is marked all-visible.
    #[must_use]
    pub fn is_all_visible(&self, block: u32) -> bool {
        self.get_bit(bit_index(block, false))
    }

    /// Sets the all-visible bit of `block`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::NoSpace`] when `block` exceeds
    /// [`MAX_FORK_BLOCKS`].
    pub fn set_all_visible(&mut self, block: u32, visible: bool) -> Result<(), StorageError> {
        self.set_bit(bit_index(block, false), visible)
    }

    /// Returns `true` when `block` is marked all-frozen.
    #[must_use]
    pub fn is_all_frozen(&self, block: u32) -> bool {
        self.get_bit(bit_index(block, true))
    }

    /// Sets the all-frozen bit of `block`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::NoSpace`] when `block` exceeds
    /// [`MAX_FORK_BLOCKS`].
    pub fn set_all_frozen(&mut self, block: u32, frozen: bool) -> Result<(), StorageError> {
        self.set_bit(bit_index(block, true), frozen)
    }

    /// Clears both bits of `block`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::NoSpace`] when `block` exceeds
    /// [`MAX_FORK_BLOCKS`].
    pub fn clear(&mut self, block: u32) -> Result<(), StorageError> {
        self.set_all_visible(block, false)?;
        self.set_all_frozen(block, false)
    }

    /// Returns `true` when bits have changed since the last flush.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Writes the map to its fork file and syncs it to stable storage.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the file cannot be written.
    pub fn flush(&mut self) -> Result<(), StorageError> {
        let bytes = encode(ForkKind::Visibility, self.nblocks, &self.bits)?;
        write_checked(&self.path, &bytes)?;
        self.dirty = false;
        Ok(())
    }

    fn ensure_block(&mut self, block: u32) -> Result<(), StorageError> {
        if block > MAX_FORK_BLOCKS {
            return Err(StorageError::NoSpace);
        }
        let needed = block.checked_add(1).ok_or(StorageError::NoSpace)?;
        if needed > self.nblocks {
            self.nblocks = needed;
            let len = visibility_bytes(self.nblocks)?;
            self.bits.resize(len, 0);
        }
        Ok(())
    }

    fn get_bit(&self, index: usize) -> bool {
        self.bits
            .get(index / 8)
            .is_some_and(|byte| byte & (1 << (index % 8)) != 0)
    }

    fn set_bit(&mut self, index: usize, value: bool) -> Result<(), StorageError> {
        let block = u32::try_from(index / 2).map_err(|_| StorageError::NoSpace)?;
        self.ensure_block(block)?;
        let byte = &mut self.bits[index / 8];
        let mask = 1 << (index % 8);
        let before = *byte & mask != 0;
        if value {
            *byte |= mask;
        } else {
            *byte &= !mask;
        }
        if before != value {
            self.dirty = true;
        }
        Ok(())
    }
}

fn bit_index(block: u32, frozen: bool) -> usize {
    block as usize * 2 + usize::from(frozen)
}

fn visibility_bytes(nblocks: u32) -> Result<usize, StorageError> {
    (nblocks as usize)
        .checked_mul(2)
        .and_then(|bits| bits.checked_add(7))
        .map(|bits| bits / 8)
        .ok_or_else(|| StorageError::Corrupt("visibility map size overflows".into()))
}

#[cfg(test)]
mod tests {
    use super::{FreeSpaceMap, VisibilityMap, fsm_path, vm_path};
    use crate::error::StorageError;
    use crate::test_support::TempDir;

    #[test]
    fn fork_paths_append_the_expected_suffix() {
        let base = std::path::Path::new("base/16384/12345");
        assert_eq!(
            fsm_path(base),
            std::path::PathBuf::from("base/16384/12345.fsm")
        );
        assert_eq!(
            vm_path(base),
            std::path::PathBuf::from("base/16384/12345.vm")
        );
    }

    #[test]
    fn free_space_map_persists_entries() {
        let dir = TempDir::new("fsm_persist");
        let path = fsm_path(&dir.join("rel"));
        {
            let mut map = FreeSpaceMap::open(&path).unwrap();
            assert_eq!(map.nblocks(), 0);
            map.set_free_space(0, 100).unwrap();
            map.set_free_space(2, 900).unwrap();
            assert!(map.is_dirty());
            map.flush().unwrap();
            assert!(!map.is_dirty());
        }
        let map = FreeSpaceMap::open(&path).unwrap();
        assert_eq!(map.nblocks(), 3);
        assert_eq!(map.free_space(0), Some(100));
        assert_eq!(map.free_space(1), Some(0));
        assert_eq!(map.free_space(2), Some(900));
        assert_eq!(map.free_space(3), None);
    }

    #[test]
    fn free_space_map_finds_the_first_fit() {
        let dir = TempDir::new("fsm_find");
        let mut map = FreeSpaceMap::open(dir.join("rel.fsm")).unwrap();
        map.set_free_space(0, 10).unwrap();
        map.set_free_space(1, 200).unwrap();
        map.set_free_space(2, 150).unwrap();
        assert_eq!(map.find_page(0), Some(0));
        assert_eq!(map.find_page(11), Some(1));
        assert_eq!(map.find_page(150), Some(1));
        assert_eq!(map.find_page(201), None);
        assert_eq!(map.find_page(usize::from(u16::MAX) + 1), None);
    }

    #[test]
    fn free_space_map_detects_checksum_corruption() {
        let dir = TempDir::new("fsm_corrupt");
        let path = fsm_path(&dir.join("rel"));
        let mut map = FreeSpaceMap::open(&path).unwrap();
        map.set_free_space(0, 42).unwrap();
        map.flush().unwrap();

        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        std::fs::write(&path, &bytes).unwrap();

        assert!(matches!(
            FreeSpaceMap::open(&path),
            Err(StorageError::Corrupt(_))
        ));
    }

    #[test]
    fn free_space_map_rejects_a_truncated_header() {
        let dir = TempDir::new("fsm_truncated");
        let path = fsm_path(&dir.join("rel"));
        std::fs::write(&path, [0u8; 4]).unwrap();
        assert!(matches!(
            FreeSpaceMap::open(&path),
            Err(StorageError::Corrupt(_))
        ));
    }

    #[test]
    fn visibility_map_persists_bits() {
        let dir = TempDir::new("vm_persist");
        let path = vm_path(&dir.join("rel"));
        {
            let mut map = VisibilityMap::open(&path).unwrap();
            map.set_all_visible(1, true).unwrap();
            map.set_all_frozen(1, true).unwrap();
            map.set_all_visible(5, true).unwrap();
            assert!(map.is_dirty());
            map.flush().unwrap();
            assert!(!map.is_dirty());
        }
        let map = VisibilityMap::open(&path).unwrap();
        assert_eq!(map.nblocks(), 6);
        assert!(map.is_all_visible(1));
        assert!(map.is_all_frozen(1));
        assert!(map.is_all_visible(5));
        assert!(!map.is_all_frozen(5));
        assert!(!map.is_all_visible(0));
    }

    #[test]
    fn visibility_map_clear_and_bit_access() {
        let dir = TempDir::new("vm_bits");
        let mut map = VisibilityMap::open(vm_path(&dir.join("rel"))).unwrap();
        map.set_all_visible(0, true).unwrap();
        map.set_all_frozen(0, true).unwrap();
        assert!(map.is_all_visible(0));
        assert!(map.is_all_frozen(0));
        map.clear(0).unwrap();
        assert!(!map.is_all_visible(0));
        assert!(!map.is_all_frozen(0));
    }

    #[test]
    fn visibility_map_detects_payload_corruption() {
        let dir = TempDir::new("vm_corrupt");
        let path = vm_path(&dir.join("rel"));
        let mut map = VisibilityMap::open(&path).unwrap();
        map.set_all_visible(3, true).unwrap();
        map.flush().unwrap();

        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        std::fs::write(&path, &bytes).unwrap();

        assert!(matches!(
            VisibilityMap::open(&path),
            Err(StorageError::Corrupt(_))
        ));
    }

    #[test]
    fn visibility_map_rejects_the_wrong_fork_kind() {
        let dir = TempDir::new("vm_kind");
        let fsm = fsm_path(&dir.join("rel"));
        let vm = vm_path(&dir.join("rel"));
        let mut map = FreeSpaceMap::open(&fsm).unwrap();
        map.set_free_space(0, 1).unwrap();
        map.flush().unwrap();
        std::fs::copy(&fsm, &vm).unwrap();
        assert!(matches!(
            VisibilityMap::open(&vm),
            Err(StorageError::Corrupt(_))
        ));
    }
}
