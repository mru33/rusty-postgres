//! Multixact ids and the multixact member store.
//!
//! A multixact groups several transactions that locked or updated one tuple.
//! It uses two SLRUs, mirroring PostgreSQL's `pg_multixact` layout:
//!
//! * the **members** SLRU holds fixed-size 8-byte slots. A header slot stores
//!   the multixact id and member count, followed by one slot per member.
//! * the **offsets** SLRU is indexed by multixact id and stores the member
//!   slot offset and count for that id.
//!
//! Offsets are allocated sequentially, so a multixact's members are always
//! contiguous. Truncation updates both SLRUs for the same ids: the member
//! header becomes a tombstone and the offset entry is cleared.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::sync::Mutex;

use crate::error::MvccError;
use crate::slru::{DEFAULT_SLRU_SLOTS, SLRU_PAYLOAD_SIZE, SlruBuffer, SlruPage, SlruStats};
use crate::xid::TransactionId;

/// Bytes per member, header or offset slot.
pub const MULTIXACT_SLOT_SIZE: usize = 8;
/// Member slots per SLRU page.
pub const MULTIXACT_SLOTS_PER_PAGE: u32 = SLRU_PAYLOAD_SIZE as u32 / MULTIXACT_SLOT_SIZE as u32;
/// Offset entries per SLRU page.
pub const MULTIXACT_OFFSET_SLOTS_PER_PAGE: u32 =
    SLRU_PAYLOAD_SIZE as u32 / MULTIXACT_SLOT_SIZE as u32;
/// Header value marking a removed multixact.
const TOMBSTONE: u32 = u32::MAX - 1;

/// What one transaction did to a tuple as part of a multixact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum MultiXactStatus {
    /// `SELECT FOR KEY SHARE` lock.
    KeyShare = 0,
    /// `SELECT FOR SHARE` lock.
    Share = 1,
    /// `SELECT FOR NO KEY UPDATE` lock.
    NoKeyUpdate = 2,
    /// `SELECT FOR UPDATE` lock.
    ForUpdate = 3,
    /// The tuple was actually updated or deleted.
    Update = 4,
}

impl MultiXactStatus {
    /// Decodes the stored byte.
    #[must_use]
    pub const fn from_u8(bits: u8) -> Option<Self> {
        match bits {
            0 => Some(Self::KeyShare),
            1 => Some(Self::Share),
            2 => Some(Self::NoKeyUpdate),
            3 => Some(Self::ForUpdate),
            4 => Some(Self::Update),
            _ => None,
        }
    }

    /// Returns the stored byte.
    #[must_use]
    pub const fn bits(self) -> u8 {
        self as u8
    }

    /// Returns `true` when this member only took a lock and did not change the
    /// tuple.
    #[must_use]
    pub const fn is_lock_only(self) -> bool {
        !self.is_update()
    }

    /// Returns `true` when this member actually updated or deleted the tuple.
    #[must_use]
    pub const fn is_update(self) -> bool {
        matches!(self, Self::Update)
    }

    /// Returns `true` for the shared lock variants.
    #[must_use]
    pub const fn is_shared(self) -> bool {
        matches!(self, Self::Share | Self::KeyShare)
    }
}

impl fmt::Display for MultiXactStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::KeyShare => "key share",
            Self::Share => "share",
            Self::NoKeyUpdate => "no key update",
            Self::ForUpdate => "for update",
            Self::Update => "update",
        })
    }
}

/// One transaction's contribution to a multixact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MultiXactMember {
    /// The transaction id.
    pub xid: TransactionId,
    /// What the transaction did.
    pub status: MultiXactStatus,
}

impl MultiXactMember {
    /// Creates a member.
    #[must_use]
    pub const fn new(xid: TransactionId, status: MultiXactStatus) -> Self {
        Self { xid, status }
    }
}

/// A multixact identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct MultiXactId(u32);

impl MultiXactId {
    /// The invalid multixact id (0).
    pub const INVALID: Self = Self(0);

    /// Builds an id from its raw representation.
    #[must_use]
    pub const fn from_u32(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the raw 32-bit representation.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0
    }

    /// Returns `true` unless this is [`MultiXactId::INVALID`].
    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.0 != 0
    }

    /// Returns `true` when this id precedes `other` in multixact order.
    ///
    /// Valid ids are compared as their signed 32-bit difference, which stays
    /// correct across the wrap point as long as they are less than 2^31 apart.
    /// The invalid id keeps its numeric meaning so a fresh `relminmxid` (0)
    /// compares below every real multixact.
    #[must_use]
    pub fn is_older_than(self, other: Self) -> bool {
        if self.is_valid() && other.is_valid() {
            (self.0.wrapping_sub(other.0) as i32) < 0
        } else {
            self.0 < other.0
        }
    }
}

impl fmt::Display for MultiXactId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

struct MultiXactInner {
    members: SlruBuffer<SlruPage>,
    offsets: SlruBuffer<SlruPage>,
    next_offset: u32,
    next_mxid: u32,
}

impl MultiXactInner {
    fn read_member_header(&mut self, slot: u32) -> Option<(u32, u32)> {
        let page = slot / MULTIXACT_SLOTS_PER_PAGE;
        let index = (slot % MULTIXACT_SLOTS_PER_PAGE) as usize;
        let pin = self.members.pin_existing(page).ok().flatten()?;
        let start = index * MULTIXACT_SLOT_SIZE;
        let bytes = pin.as_slice();
        let mxid = u32::from_le_bytes([
            bytes[start],
            bytes[start + 1],
            bytes[start + 2],
            bytes[start + 3],
        ]);
        let count = u32::from_le_bytes([
            bytes[start + 4],
            bytes[start + 5],
            bytes[start + 6],
            bytes[start + 7],
        ]);
        Some((mxid, count))
    }

    fn read_member(&mut self, slot: u32) -> Result<MultiXactMember, MvccError> {
        let page = slot / MULTIXACT_SLOTS_PER_PAGE;
        let index = (slot % MULTIXACT_SLOTS_PER_PAGE) as usize;
        let pin = self.members.pin_existing(page)?.ok_or_else(|| {
            MvccError::Corrupt(format!("multixact member slot {slot} is missing"))
        })?;
        let start = index * MULTIXACT_SLOT_SIZE;
        let bytes = pin.as_slice();
        let xid = u32::from_le_bytes([
            bytes[start],
            bytes[start + 1],
            bytes[start + 2],
            bytes[start + 3],
        ]);
        let status = MultiXactStatus::from_u8(bytes[start + 4]).ok_or_else(|| {
            MvccError::Corrupt(format!(
                "invalid multixact member status {} at slot {slot}",
                bytes[start + 4]
            ))
        })?;
        Ok(MultiXactMember::new(TransactionId::from_u32(xid), status))
    }

    fn write_member_header(&mut self, slot: u32, mxid: u32, count: u32) -> Result<(), MvccError> {
        let page = slot / MULTIXACT_SLOTS_PER_PAGE;
        let index = (slot % MULTIXACT_SLOTS_PER_PAGE) as usize;
        let mut pin = self.members.pin(page)?;
        let start = index * MULTIXACT_SLOT_SIZE;
        pin.as_mut_slice()[start..start + 4].copy_from_slice(&mxid.to_le_bytes());
        pin.as_mut_slice()[start + 4..start + 8].copy_from_slice(&count.to_le_bytes());
        Ok(())
    }

    fn write_member(&mut self, slot: u32, member: MultiXactMember) -> Result<(), MvccError> {
        let page = slot / MULTIXACT_SLOTS_PER_PAGE;
        let index = (slot % MULTIXACT_SLOTS_PER_PAGE) as usize;
        let mut pin = self.members.pin(page)?;
        let start = index * MULTIXACT_SLOT_SIZE;
        pin.as_mut_slice()[start..start + 4].copy_from_slice(&member.xid.as_u32().to_le_bytes());
        pin.as_mut_slice()[start + 4] = member.status.bits();
        pin.as_mut_slice()[start + 5..start + 8].fill(0);
        Ok(())
    }

    fn read_offset_entry(&mut self, id: MultiXactId) -> Option<(u32, u32)> {
        let raw = id.as_u32();
        let page = raw / MULTIXACT_OFFSET_SLOTS_PER_PAGE;
        let index = (raw % MULTIXACT_OFFSET_SLOTS_PER_PAGE) as usize;
        let pin = self.offsets.pin_existing(page).ok().flatten()?;
        let start = index * MULTIXACT_SLOT_SIZE;
        let bytes = pin.as_slice();
        let offset = u32::from_le_bytes([
            bytes[start],
            bytes[start + 1],
            bytes[start + 2],
            bytes[start + 3],
        ]);
        let count = u32::from_le_bytes([
            bytes[start + 4],
            bytes[start + 5],
            bytes[start + 6],
            bytes[start + 7],
        ]);
        if count == 0 {
            None
        } else {
            Some((offset, count))
        }
    }

    fn write_offset_entry(
        &mut self,
        id: MultiXactId,
        offset: u32,
        count: u32,
    ) -> Result<(), MvccError> {
        let raw = id.as_u32();
        let page = raw / MULTIXACT_OFFSET_SLOTS_PER_PAGE;
        let index = (raw % MULTIXACT_OFFSET_SLOTS_PER_PAGE) as usize;
        let mut pin = self.offsets.pin(page)?;
        let start = index * MULTIXACT_SLOT_SIZE;
        pin.as_mut_slice()[start..start + 4].copy_from_slice(&offset.to_le_bytes());
        pin.as_mut_slice()[start + 4..start + 8].copy_from_slice(&count.to_le_bytes());
        Ok(())
    }

    fn rebuild(&mut self) -> Result<(), MvccError> {
        let mut member_index: BTreeMap<u32, (u32, u32)> = BTreeMap::new();
        let mut slot = self
            .members
            .floor()
            .saturating_mul(MULTIXACT_SLOTS_PER_PAGE);
        while let Some((mxid, count)) = self.read_member_header(slot) {
            if mxid == 0 {
                break;
            }
            let span = count.checked_add(1).ok_or(MvccError::Wrap)?;
            if mxid == TOMBSTONE {
                slot = slot.checked_add(span).ok_or(MvccError::Wrap)?;
                continue;
            }
            if mxid == u32::MAX {
                return Err(MvccError::Corrupt(format!(
                    "reserved multixact id {mxid} at slot {slot}"
                )));
            }
            if member_index.insert(mxid, (slot, count)).is_some() {
                return Err(MvccError::Corrupt(format!("duplicate multixact {mxid}")));
            }
            slot = slot.checked_add(span).ok_or(MvccError::Wrap)?;
        }
        self.next_offset = slot;

        let mut offset_index: BTreeMap<u32, (u32, u32)> = BTreeMap::new();
        for page in self.offsets.stored_pages()? {
            let Ok(Some(pin)) = self.offsets.pin_existing(page) else {
                continue;
            };
            for index in 0..MULTIXACT_OFFSET_SLOTS_PER_PAGE as usize {
                let start = index * MULTIXACT_SLOT_SIZE;
                let bytes = pin.as_slice();
                let offset = u32::from_le_bytes([
                    bytes[start],
                    bytes[start + 1],
                    bytes[start + 2],
                    bytes[start + 3],
                ]);
                let count = u32::from_le_bytes([
                    bytes[start + 4],
                    bytes[start + 5],
                    bytes[start + 6],
                    bytes[start + 7],
                ]);
                if count == 0 {
                    continue;
                }
                let mxid = page
                    .saturating_mul(MULTIXACT_OFFSET_SLOTS_PER_PAGE)
                    .saturating_add(u32::try_from(index).unwrap_or(u32::MAX));
                offset_index.insert(mxid, (offset, count));
            }
        }

        for (mxid, offset_entry) in &offset_index {
            match member_index.get(mxid) {
                Some(member_entry) if member_entry == offset_entry => {}
                Some(member_entry) => {
                    return Err(MvccError::Corrupt(format!(
                        "multixact {mxid} offset {offset_entry:?} disagrees with members {member_entry:?}"
                    )));
                }
                None => {
                    return Err(MvccError::Corrupt(format!(
                        "multixact {mxid} has an offset entry but no member record"
                    )));
                }
            }
        }
        for mxid in member_index.keys() {
            if !offset_index.contains_key(mxid) {
                return Err(MvccError::Corrupt(format!(
                    "multixact {mxid} has a member record but no offset entry"
                )));
            }
        }

        self.next_mxid = offset_index
            .keys()
            .next_back()
            .map_or(1, |mxid| mxid.saturating_add(1));
        Ok(())
    }
}

/// Multixact members and offsets with SLRU-backed persistence.
pub struct MultiXactStore {
    inner: Mutex<MultiXactInner>,
}

impl fmt::Debug for MultiXactStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MultiXactStore").finish_non_exhaustive()
    }
}

impl MultiXactStore {
    /// Creates an empty in-memory store.
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            inner: Mutex::new(MultiXactInner {
                members: SlruBuffer::in_memory(DEFAULT_SLRU_SLOTS),
                offsets: SlruBuffer::in_memory(DEFAULT_SLRU_SLOTS),
                next_offset: 0,
                next_mxid: 1,
            }),
        }
    }

    /// Opens (or creates) a file-backed store in `dir`.
    ///
    /// Member slots live in `dir/members` and offset entries in `dir/offsets`.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError`] when a directory cannot be read or the two SLRUs
    /// disagree.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, MvccError> {
        let dir = dir.as_ref();
        let members = SlruBuffer::open(dir.join("members"), DEFAULT_SLRU_SLOTS)?;
        let offsets = SlruBuffer::open(dir.join("offsets"), DEFAULT_SLRU_SLOTS)?;
        let store = Self {
            inner: Mutex::new(MultiXactInner {
                members,
                offsets,
                next_offset: 0,
                next_mxid: 1,
            }),
        };
        crate::lock(&store.inner).rebuild()?;
        Ok(store)
    }

    /// Allocates a multixact for `members` and returns its id.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Wrap`] when the id or offset space is exhausted,
    /// [`MvccError::Corrupt`] for an empty member list, and any SLRU error.
    pub fn create(&self, members: &[MultiXactMember]) -> Result<MultiXactId, MvccError> {
        if members.is_empty() {
            return Err(MvccError::Corrupt(
                "multixact requires at least one member".into(),
            ));
        }
        let mut inner = crate::lock(&self.inner);
        if inner.next_mxid == u32::MAX {
            return Err(MvccError::Wrap);
        }
        let count = u32::try_from(members.len()).map_err(|_| MvccError::Wrap)?;
        let span = count.checked_add(1).ok_or(MvccError::Wrap)?;
        let end = inner.next_offset.checked_add(span).ok_or(MvccError::Wrap)?;

        let id = MultiXactId(inner.next_mxid);
        let offset = inner.next_offset;
        inner.write_member_header(offset, id.as_u32(), count)?;
        for (index, member) in members.iter().enumerate() {
            let index = u32::try_from(index).map_err(|_| MvccError::Wrap)?;
            inner.write_member(offset + 1 + index, *member)?;
        }
        inner.write_offset_entry(id, offset, count)?;

        inner.next_mxid += 1;
        inner.next_offset = end;
        Ok(id)
    }

    /// Returns the members of `id`, if it is still tracked.
    #[must_use]
    pub fn members(&self, id: MultiXactId) -> Option<Vec<MultiXactMember>> {
        let mut inner = crate::lock(&self.inner);
        let (offset, count) = inner.read_offset_entry(id)?;
        let mut members = Vec::with_capacity(count as usize);
        for index in 0..count {
            members.push(inner.read_member(offset + 1 + index).ok()?);
        }
        Some(members)
    }

    /// Returns `true` when `id` is tracked.
    #[must_use]
    pub fn contains(&self, id: MultiXactId) -> bool {
        crate::lock(&self.inner).read_offset_entry(id).is_some()
    }

    /// Returns the member-slot offset of `id`.
    #[must_use]
    pub fn offset(&self, id: MultiXactId) -> Option<u32> {
        crate::lock(&self.inner)
            .read_offset_entry(id)
            .map(|(offset, _)| offset)
    }

    /// Returns the next member-slot offset that will be allocated.
    #[must_use]
    pub fn next_offset(&self) -> u32 {
        crate::lock(&self.inner).next_offset
    }

    /// Returns the first multixact id that is still tracked, or the next id to
    /// be assigned when the store is empty.
    #[must_use]
    pub fn oldest_multixact(&self) -> MultiXactId {
        let mut inner = crate::lock(&self.inner);
        let Ok(pages) = inner.offsets.stored_pages() else {
            return MultiXactId(inner.next_mxid);
        };
        let mut oldest = inner.next_mxid;
        for page in pages {
            let Ok(Some(pin)) = inner.offsets.pin_existing(page) else {
                continue;
            };
            for index in 0..MULTIXACT_OFFSET_SLOTS_PER_PAGE as usize {
                let start = index * MULTIXACT_SLOT_SIZE;
                let bytes = pin.as_slice();
                let count = u32::from_le_bytes([
                    bytes[start + 4],
                    bytes[start + 5],
                    bytes[start + 6],
                    bytes[start + 7],
                ]);
                if count != 0 {
                    let mxid = page
                        .saturating_mul(MULTIXACT_OFFSET_SLOTS_PER_PAGE)
                        .saturating_add(u32::try_from(index).unwrap_or(u32::MAX));
                    oldest = oldest.min(mxid);
                }
            }
        }
        MultiXactId(oldest)
    }

    /// Returns the number of tracked multixacts.
    #[must_use]
    pub fn len(&self) -> usize {
        let mut inner = crate::lock(&self.inner);
        let Ok(pages) = inner.offsets.stored_pages() else {
            return 0;
        };
        let mut count = 0usize;
        for page in pages {
            let Ok(Some(pin)) = inner.offsets.pin_existing(page) else {
                continue;
            };
            for index in 0..MULTIXACT_OFFSET_SLOTS_PER_PAGE as usize {
                let start = index * MULTIXACT_SLOT_SIZE;
                let bytes = pin.as_slice();
                if u32::from_le_bytes([
                    bytes[start + 4],
                    bytes[start + 5],
                    bytes[start + 6],
                    bytes[start + 7],
                ]) != 0
                {
                    count += 1;
                }
            }
        }
        count
    }

    /// Returns `true` when no multixact is tracked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns combined buffer pool statistics for both SLRUs.
    #[must_use]
    pub fn stats(&self) -> SlruStats {
        let inner = crate::lock(&self.inner);
        let mut stats = inner.members.stats();
        let offsets = inner.offsets.stats();
        stats.hits += offsets.hits;
        stats.misses += offsets.misses;
        stats.evictions += offsets.evictions;
        stats.writes += offsets.writes;
        stats.syncs += offsets.syncs;
        stats.resident += offsets.resident;
        stats
    }

    /// Persists dirty pages in both SLRUs.
    ///
    /// # Errors
    ///
    /// Returns any I/O error from the underlying SLRUs.
    pub fn checkpoint(&self) -> Result<(), MvccError> {
        let mut inner = crate::lock(&self.inner);
        inner.members.checkpoint()?;
        inner.offsets.checkpoint()
    }

    /// Removes every multixact older than `before`, returning how many were
    /// removed.
    ///
    /// Both SLRUs are updated for the same ids: the member header becomes a
    /// tombstone (keeping the stream scannable) and the offset entry is
    /// cleared. Offset pages wholly below the floor are removed.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError`] when an SLRU write fails.
    pub fn truncate(&self, before: MultiXactId) -> Result<u64, MvccError> {
        let mut inner = crate::lock(&self.inner);
        let mut doomed = Vec::new();
        for page in inner.offsets.stored_pages()? {
            let Ok(Some(pin)) = inner.offsets.pin_existing(page) else {
                continue;
            };
            for index in 0..MULTIXACT_OFFSET_SLOTS_PER_PAGE as usize {
                let start = index * MULTIXACT_SLOT_SIZE;
                let bytes = pin.as_slice();
                let offset = u32::from_le_bytes([
                    bytes[start],
                    bytes[start + 1],
                    bytes[start + 2],
                    bytes[start + 3],
                ]);
                let count = u32::from_le_bytes([
                    bytes[start + 4],
                    bytes[start + 5],
                    bytes[start + 6],
                    bytes[start + 7],
                ]);
                let mxid = page
                    .saturating_mul(MULTIXACT_OFFSET_SLOTS_PER_PAGE)
                    .saturating_add(u32::try_from(index).unwrap_or(u32::MAX));
                if count != 0 && mxid < before.as_u32() {
                    doomed.push((mxid, offset, count));
                }
            }
        }
        let removed = u64::try_from(doomed.len()).unwrap_or(u64::MAX);
        for (mxid, offset, count) in doomed {
            inner.write_member_header(offset, TOMBSTONE, count)?;
            inner.write_offset_entry(MultiXactId(mxid), 0, 0)?;
        }
        inner
            .offsets
            .truncate(before.as_u32() / MULTIXACT_OFFSET_SLOTS_PER_PAGE)?;
        Ok(removed)
    }

    /// Returns the number of pages written by both SLRUs.
    #[must_use]
    pub fn writes(&self) -> u64 {
        let inner = crate::lock(&self.inner);
        inner.members.stats().writes + inner.offsets.stats().writes
    }
}

#[cfg(test)]
mod tests {
    use super::{MultiXactId, MultiXactMember, MultiXactStatus, MultiXactStore};
    use crate::error::MvccError;
    use crate::xid::TransactionId;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn xid(raw: u32) -> TransactionId {
        TransactionId::from_u32(raw)
    }

    fn member(raw: u32, status: MultiXactStatus) -> MultiXactMember {
        MultiXactMember::new(xid(raw), status)
    }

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
    fn statuses_roundtrip_through_bytes() {
        for status in [
            MultiXactStatus::KeyShare,
            MultiXactStatus::Share,
            MultiXactStatus::NoKeyUpdate,
            MultiXactStatus::ForUpdate,
            MultiXactStatus::Update,
        ] {
            assert_eq!(MultiXactStatus::from_u8(status.bits()), Some(status));
        }
        assert_eq!(MultiXactStatus::from_u8(9), None);
        assert!(MultiXactStatus::Update.is_update());
        assert!(!MultiXactStatus::Share.is_update());
        assert!(MultiXactStatus::KeyShare.is_shared());
        assert!(MultiXactStatus::Share.is_lock_only());
        assert_eq!(MultiXactStatus::Share.to_string(), "share");
    }

    #[test]
    fn creates_and_looks_up_members() {
        let store = MultiXactStore::in_memory();
        assert!(store.is_empty());
        let members = [
            member(10, MultiXactStatus::Share),
            member(11, MultiXactStatus::Update),
        ];
        let id = store.create(&members).unwrap();
        assert!(id.is_valid());
        assert_eq!(store.members(id), Some(members.to_vec()));
        assert!(store.contains(id));
        assert_eq!(store.offset(id), Some(0));
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn empty_multixact_is_rejected() {
        let store = MultiXactStore::in_memory();
        assert!(matches!(store.create(&[]), Err(MvccError::Corrupt(_))));
    }

    #[test]
    fn offsets_are_allocated_sequentially() {
        let store = MultiXactStore::in_memory();
        let first = store.create(&[member(10, MultiXactStatus::Share)]).unwrap();
        let second = store
            .create(&[
                member(11, MultiXactStatus::Share),
                member(12, MultiXactStatus::KeyShare),
                member(13, MultiXactStatus::Update),
            ])
            .unwrap();
        assert_eq!(store.offset(first), Some(0));
        assert_eq!(store.offset(second), Some(2));
        assert_eq!(store.next_offset(), 6);
        assert!(first < second);
    }

    #[test]
    fn members_span_page_boundaries() {
        let store = MultiXactStore::in_memory();
        let count = super::MULTIXACT_SLOTS_PER_PAGE as usize + 5;
        let members: Vec<MultiXactMember> = (0..count)
            .map(|index| member(100 + index as u32, MultiXactStatus::Share))
            .collect();
        let id = store.create(&members).unwrap();
        assert_eq!(store.members(id).unwrap().len(), count);
        assert_eq!(store.members(id).unwrap()[count - 1], members[count - 1]);
    }

    #[test]
    fn persistence_across_reopen() {
        let dir = TempDir::new("multixact_reopen");
        let first;
        {
            let store = MultiXactStore::open(dir.path()).unwrap();
            first = store
                .create(&[
                    member(10, MultiXactStatus::Share),
                    member(11, MultiXactStatus::Update),
                ])
                .unwrap();
            store
                .create(&[member(12, MultiXactStatus::KeyShare)])
                .unwrap();
            store.checkpoint().unwrap();
        }
        let store = MultiXactStore::open(dir.path()).unwrap();
        assert_eq!(
            store.members(first),
            Some(
                [
                    member(10, MultiXactStatus::Share),
                    member(11, MultiXactStatus::Update)
                ]
                .to_vec()
            )
        );
        assert_eq!(store.offset(first), Some(0));
        assert_eq!(store.next_offset(), 5);
        let third = store.create(&[member(13, MultiXactStatus::Share)]).unwrap();
        assert_eq!(store.offset(third), Some(5));
    }

    #[test]
    fn truncate_advances_the_horizon_and_survives_reopen() {
        let dir = TempDir::new("multixact_truncate");
        let first;
        let second;
        {
            let store = MultiXactStore::open(dir.path()).unwrap();
            first = store.create(&[member(10, MultiXactStatus::Share)]).unwrap();
            second = store
                .create(&[member(11, MultiXactStatus::Update)])
                .unwrap();
            assert_eq!(store.oldest_multixact(), first);
            assert_eq!(store.truncate(second).unwrap(), 1);
            assert_eq!(store.oldest_multixact(), second);
            store.checkpoint().unwrap();
        }
        let store = MultiXactStore::open(dir.path()).unwrap();
        assert_eq!(store.members(first), None);
        assert_eq!(store.offset(first), None);
        assert_eq!(
            store.members(second),
            Some(vec![member(11, MultiXactStatus::Update)])
        );
        assert_eq!(store.offset(second), Some(2));
        assert_eq!(store.oldest_multixact(), second);
    }

    #[test]
    fn offset_entry_is_persisted_independently() {
        let dir = TempDir::new("multixact_offsets");
        let id;
        {
            let store = MultiXactStore::open(dir.path()).unwrap();
            id = store.create(&[member(10, MultiXactStatus::Share)]).unwrap();
            store.checkpoint().unwrap();
        }
        let offset_file = dir.path().join("offsets").join("0000");
        assert!(offset_file.exists());
        let bytes = std::fs::read(&offset_file).unwrap();
        let index =
            crate::slru::SLRU_CHECKSUM_SIZE + id.as_u32() as usize * super::MULTIXACT_SLOT_SIZE;
        assert_eq!(
            u32::from_le_bytes([
                bytes[index],
                bytes[index + 1],
                bytes[index + 2],
                bytes[index + 3]
            ]),
            0
        );
        assert_eq!(
            u32::from_le_bytes([
                bytes[index + 4],
                bytes[index + 5],
                bytes[index + 6],
                bytes[index + 7]
            ]),
            1
        );
    }

    #[test]
    fn concurrent_member_lookups() {
        let store = Arc::new(MultiXactStore::in_memory());
        let ids: Vec<_> = (0..100u32)
            .map(|index| {
                store
                    .create(&[
                        member(index, MultiXactStatus::Share),
                        member(index + 1000, MultiXactStatus::Update),
                    ])
                    .unwrap()
            })
            .collect();
        let mut joins = Vec::new();
        for _ in 0..8 {
            let store = Arc::clone(&store);
            let ids = ids.clone();
            joins.push(std::thread::spawn(move || {
                for id in ids {
                    assert_eq!(store.members(id).unwrap().len(), 2);
                    assert!(store.offset(id).is_some());
                    assert!(store.contains(id));
                }
            }));
        }
        for join in joins {
            join.join().unwrap();
        }
    }

    #[test]
    fn multixact_order_is_wraparound_safe() {
        let before_wrap = MultiXactId::from_u32(u32::MAX - 2);
        let after_wrap = MultiXactId::from_u32(5);
        assert!(before_wrap.is_older_than(after_wrap));
        assert!(!after_wrap.is_older_than(before_wrap));
        assert!(!after_wrap.is_older_than(after_wrap));
        // The invalid id stays numerically below every real multixact.
        assert!(MultiXactId::INVALID.is_older_than(after_wrap));
        assert!(MultiXactId::INVALID.is_older_than(before_wrap));
        assert!(!after_wrap.is_older_than(MultiXactId::INVALID));
    }

    #[test]
    fn empty_store_reports_next_id_as_horizon() {
        let store = MultiXactStore::in_memory();
        assert_eq!(store.oldest_multixact(), MultiXactId::from_u32(1));
        assert!(store.is_empty());
        assert_eq!(MultiXactId::INVALID.as_u32(), 0);
        assert_eq!(MultiXactId::from_u32(7).to_string(), "7");
    }

    #[test]
    fn corrupt_header_is_reported_on_reopen() {
        let dir = TempDir::new("multixact_corrupt");
        {
            let store = MultiXactStore::open(dir.path()).unwrap();
            store.create(&[member(10, MultiXactStatus::Share)]).unwrap();
            store.checkpoint().unwrap();
        }
        let path = dir.path().join("members").join("0000");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        std::fs::write(&path, bytes).unwrap();
        let err = MultiXactStore::open(dir.path()).unwrap_err();
        assert!(matches!(err, MvccError::Wrap | MvccError::Corrupt(_)));
    }

    #[test]
    fn inconsistent_offset_and_member_slrus_are_reported() {
        let dir = TempDir::new("multixact_inconsistent");
        {
            let store = MultiXactStore::open(dir.path()).unwrap();
            store.create(&[member(10, MultiXactStatus::Share)]).unwrap();
            store.checkpoint().unwrap();
        }
        let path = dir.path().join("offsets").join("0000");
        let mut bytes = std::fs::read(&path).unwrap();
        // Offset entry for mxid 1 lives at slot 1; change its count.
        let start = crate::slru::SLRU_CHECKSUM_SIZE + super::MULTIXACT_SLOT_SIZE;
        bytes[start + 4..start + 8].copy_from_slice(&9u32.to_le_bytes());
        std::fs::write(&path, bytes).unwrap();
        assert!(matches!(
            MultiXactStore::open(dir.path()),
            Err(MvccError::Corrupt(_))
        ));
    }
}
