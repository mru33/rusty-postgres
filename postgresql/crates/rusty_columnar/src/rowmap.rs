//! Stable row identifiers and the persisted physical-location map.

use std::collections::BTreeMap;

use rusty_storage::crc32c;

use crate::error::TableError;
use crate::table::RowId;
use crate::varint::{decode_u64, write_u64};

const MAP_MAGIC: [u8; 8] = *b"RCMAP001";

/// A durable row identifier that survives part rewrites and compaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct StableRowId(u64);

impl StableRowId {
    /// Wraps a raw identifier.
    #[must_use]
    pub const fn from_u64(raw: u64) -> Self {
        Self(raw)
    }

    /// Returns the raw identifier.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

/// Maps stable row identifiers to their current physical row positions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowIdMap {
    next: u64,
    entries: BTreeMap<u64, RowId>,
    reverse: BTreeMap<RowId, u64>,
}

impl Default for RowIdMap {
    fn default() -> Self {
        Self::new()
    }
}

impl RowIdMap {
    /// Creates an empty map.
    #[must_use]
    pub fn new() -> Self {
        Self {
            next: 1,
            entries: BTreeMap::new(),
            reverse: BTreeMap::new(),
        }
    }

    /// Clears every mapping and sets the next identifier to hand out.
    pub(crate) fn reset(&mut self, next: u64) {
        self.entries.clear();
        self.reverse.clear();
        self.next = next.max(1);
    }

    /// Number of mapped rows.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when nothing is mapped.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The next stable identifier that will be handed out.
    #[must_use]
    pub fn next(&self) -> u64 {
        self.next
    }

    /// Reserves a fresh stable identifier without a physical location yet.
    pub fn reserve(&mut self) -> StableRowId {
        let id = StableRowId(self.next);
        self.next = self.next.wrapping_add(1).max(1);
        id
    }

    /// Allocates a stable identifier for `row`.
    pub fn allocate(&mut self, row: RowId) -> StableRowId {
        let id = self.reserve();
        self.entries.insert(id.0, row);
        self.reverse.insert(row, id.0);
        id
    }

    /// Points `stable` at `row`.
    pub fn set(&mut self, stable: StableRowId, row: RowId) {
        if let Some(previous) = self.entries.insert(stable.0, row) {
            self.reverse.remove(&previous);
        }
        self.reverse.insert(row, stable.0);
    }

    /// Returns the stable id currently mapped to a physical row.
    #[must_use]
    pub fn stable_for(&self, row: RowId) -> Option<StableRowId> {
        self.reverse.get(&row).copied().map(StableRowId)
    }

    /// Resolves a stable identifier.
    #[must_use]
    pub fn get(&self, stable: StableRowId) -> Option<RowId> {
        self.entries.get(&stable.0).copied()
    }

    /// Removes a mapping.
    pub fn remove(&mut self, stable: StableRowId) -> Option<RowId> {
        let row = self.entries.remove(&stable.0)?;
        self.reverse.remove(&row);
        Some(row)
    }

    /// Drops every mapping whose stable id fails `keep`.
    pub fn retain(&mut self, mut keep: impl FnMut(StableRowId) -> bool) {
        self.entries.retain(|&id, _| keep(StableRowId(id)));
        self.reverse = self
            .entries
            .iter()
            .map(|(&stable, &row)| (row, stable))
            .collect();
    }

    /// Iterates over `(stable id, physical row)` pairs in stable-id order.
    pub fn entries(&self) -> impl Iterator<Item = (StableRowId, RowId)> + '_ {
        self.entries
            .iter()
            .map(|(&stable, &row)| (StableRowId(stable), row))
    }

    /// A copy with row-store entries removed, for persistence.
    #[must_use]
    pub fn without_row_store(&self) -> Self {
        let entries: BTreeMap<u64, RowId> = self
            .entries
            .iter()
            .filter(|(_, row)| row.part != RowId::ROW_STORE)
            .map(|(&stable, &row)| (stable, row))
            .collect();
        let reverse = entries
            .iter()
            .map(|(&stable, &row)| (row, stable))
            .collect();
        Self {
            next: self.next,
            entries,
            reverse,
        }
    }

    /// Serializes the map with a checksum.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&MAP_MAGIC);
        out.extend_from_slice(&self.next.to_le_bytes());
        write_u64(&mut out, self.entries.len() as u64);
        for (&stable, row) in &self.entries {
            write_u64(&mut out, stable);
            write_u64(&mut out, row.part);
            write_u64(&mut out, u64::from(row.row));
        }
        let checksum = crc32c(&out);
        out.extend_from_slice(&checksum.to_le_bytes());
        out
    }

    /// Parses a map produced by [`RowIdMap::encode`].
    pub fn decode(input: &[u8]) -> Result<Self, TableError> {
        if input.len() < 8 + 8 + 4 {
            return Err(TableError::corrupt("row id map is truncated"));
        }
        if input[..8] != MAP_MAGIC {
            return Err(TableError::corrupt("bad row id map magic"));
        }
        let checksum_offset = input.len() - 4;
        let stored = u32::from_le_bytes([
            input[checksum_offset],
            input[checksum_offset + 1],
            input[checksum_offset + 2],
            input[checksum_offset + 3],
        ]);
        if crc32c(&input[..checksum_offset]) != stored {
            return Err(TableError::corrupt("row id map checksum mismatch"));
        }
        let mut position = 8;
        let mut next = [0u8; 8];
        next.copy_from_slice(&input[position..position + 8]);
        let mut next = u64::from_le_bytes(next);
        position += 8;
        let (count, used) = decode_u64(&input[position..checksum_offset])?;
        position += used;
        let count =
            usize::try_from(count).map_err(|_| TableError::corrupt("map count too large"))?;
        if count > input.len() {
            return Err(TableError::corrupt("map count exceeds input"));
        }
        let mut entries = BTreeMap::new();
        for _ in 0..count {
            let (stable, used) = decode_u64(&input[position..checksum_offset])?;
            position += used;
            let (part, used) = decode_u64(&input[position..checksum_offset])?;
            position += used;
            let (row, used) = decode_u64(&input[position..checksum_offset])?;
            position += used;
            let row = u32::try_from(row).map_err(|_| TableError::corrupt("row id too large"))?;
            if entries.insert(stable, RowId { part, row }).is_some() {
                return Err(TableError::corrupt("duplicate stable row id"));
            }
            next = next.max(stable.wrapping_add(1));
        }
        if position != checksum_offset {
            return Err(TableError::corrupt("trailing bytes in row id map"));
        }
        let reverse = entries
            .iter()
            .map(|(&stable, &row)| (row, stable))
            .collect();
        Ok(Self {
            next,
            entries,
            reverse,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(part: u64, row: u32) -> RowId {
        RowId { part, row }
    }

    #[test]
    fn allocation_is_monotonic() {
        let mut map = RowIdMap::new();
        let first = map.allocate(row(1, 0));
        let second = map.allocate(row(1, 1));
        assert!(first < second);
        assert_eq!(map.get(first), Some(row(1, 0)));
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn serialization_roundtrip() {
        let mut map = RowIdMap::new();
        map.allocate(row(2, 3));
        map.allocate(row(4, 5));
        let bytes = map.encode();
        let restored = RowIdMap::decode(&bytes).expect("decode");
        assert_eq!(restored, map);
    }

    #[test]
    fn row_store_entries_can_be_excluded() {
        let mut map = RowIdMap::new();
        map.allocate(row(RowId::ROW_STORE, 0));
        map.allocate(row(3, 1));
        let persisted = map.without_row_store();
        assert_eq!(persisted.len(), 1);
        assert!(persisted.get(StableRowId::from_u64(1)).is_none());
    }

    #[test]
    fn corruption_is_rejected() {
        let mut map = RowIdMap::new();
        map.allocate(row(1, 0));
        let mut bytes = map.encode();
        let last = bytes.len() - 5;
        bytes[last] ^= 0xff;
        assert!(RowIdMap::decode(&bytes).is_err());
        assert!(RowIdMap::decode(&[]).is_err());
    }
}
