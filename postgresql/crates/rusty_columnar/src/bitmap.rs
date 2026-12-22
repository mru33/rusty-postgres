//! Dense bitmaps for null maps and sparse, `xmax`-aware delete vectors.

use std::collections::BTreeMap;

use crate::error::TableError;
use crate::varint::{decode_u64, write_u64};

/// A dense bitmap of `len` bits, stored least-significant bit first.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Bitmap {
    len: usize,
    bits: Vec<u8>,
}

impl Bitmap {
    pub(crate) fn new(len: usize) -> Self {
        Self {
            len,
            bits: vec![0; len.div_ceil(8)],
        }
    }

    pub(crate) fn from_bytes(len: usize, bits: &[u8]) -> Result<Self, TableError> {
        if bits.len() != len.div_ceil(8) {
            return Err(TableError::corrupt(
                "bitmap length does not match row count",
            ));
        }
        Ok(Self {
            len,
            bits: bits.to_vec(),
        })
    }

    pub(crate) fn get(&self, index: usize) -> bool {
        if index >= self.len {
            return false;
        }
        self.bits[index / 8] & (1 << (index % 8)) != 0
    }

    #[cfg(test)]
    pub(crate) fn set(&mut self, index: usize, value: bool) {
        if index >= self.len {
            return;
        }
        if value {
            self.bits[index / 8] |= 1 << (index % 8);
        } else {
            self.bits[index / 8] &= !(1 << (index % 8));
        }
    }

    pub(crate) fn count_ones(&self) -> usize {
        self.bits
            .iter()
            .map(|byte| byte.count_ones() as usize)
            .sum()
    }
}

/// A delete vector that records, for each deleted row position, the
/// transaction id that deleted it.
///
/// Entries are sparse: only rows with a deletion are stored. The recorded
/// `xmax` lets visibility decide whether the deletion is committed, aborted or
/// still in progress instead of treating the position as blindly dead.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeleteVector {
    len: usize,
    entries: BTreeMap<u32, u32>,
}

impl DeleteVector {
    /// Creates an empty delete vector for `len` rows.
    #[must_use]
    pub fn new(len: usize) -> Self {
        Self {
            len,
            entries: BTreeMap::new(),
        }
    }

    /// Number of row positions covered by the vector.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when no row position is covered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns `true` when the row position has a delete entry.
    #[must_use]
    pub fn get(&self, index: usize) -> bool {
        self.entries.contains_key(&(index as u32))
    }

    /// Returns the deleting transaction id recorded for a row position.
    #[must_use]
    pub fn xmax(&self, index: usize) -> Option<u32> {
        self.entries.get(&(index as u32)).copied()
    }

    /// Records a deletion of `index` by `xmax`.
    ///
    /// Returns `true` when the entry was added or changed. Out-of-range
    /// positions and the invalid transaction id are ignored.
    pub fn mark(&mut self, index: usize, xmax: u32) -> bool {
        if index >= self.len || xmax == 0 {
            return false;
        }
        self.entries.insert(index as u32, xmax).is_none()
    }

    /// Removes the delete entry for `index`.
    pub fn remove(&mut self, index: usize) -> bool {
        self.entries.remove(&(index as u32)).is_some()
    }

    /// Iterates over `(row position, xmax)` entries in row order.
    pub fn entries(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.entries.iter().map(|(&row, &xmax)| (row, xmax))
    }

    /// Number of recorded deletions.
    #[must_use]
    pub fn count_ones(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no deletion is recorded.
    #[must_use]
    pub fn is_clear(&self) -> bool {
        self.entries.is_empty()
    }

    /// Serializes the entries as varint `(row, xmax)` pairs.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        write_u64(&mut out, self.entries.len() as u64);
        for (&row, &xmax) in &self.entries {
            write_u64(&mut out, u64::from(row));
            write_u64(&mut out, u64::from(xmax));
        }
        out
    }

    /// Parses entries produced by [`DeleteVector::encode`].
    pub fn decode(len: usize, input: &[u8]) -> Result<Self, TableError> {
        let mut vector = Self::new(len);
        let (count, mut position) = decode_u64(input)?;
        let count =
            usize::try_from(count).map_err(|_| TableError::corrupt("delete count too large"))?;
        if count > len {
            return Err(TableError::corrupt("delete count exceeds row count"));
        }
        let mut previous: Option<u32> = None;
        for _ in 0..count {
            let (row, used) = decode_u64(&input[position..])?;
            position += used;
            let (xmax, used) = decode_u64(&input[position..])?;
            position += used;
            let row =
                u32::try_from(row).map_err(|_| TableError::corrupt("delete row too large"))?;
            let xmax = u32::try_from(xmax).map_err(|_| TableError::corrupt("xmax too large"))?;
            if row as usize >= len {
                return Err(TableError::corrupt("delete row is out of range"));
            }
            if xmax == 0 {
                return Err(TableError::corrupt("delete entry has an invalid xmax"));
            }
            if previous.is_some_and(|previous| previous >= row) {
                return Err(TableError::corrupt("delete rows are not strictly ordered"));
            }
            previous = Some(row);
            vector.entries.insert(row, xmax);
        }
        if position != input.len() {
            return Err(TableError::corrupt("trailing bytes in delete vector"));
        }
        Ok(vector)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitmap_set_get_and_count() {
        let mut bitmap = Bitmap::new(20);
        assert!(!bitmap.get(3));
        bitmap.set(3, true);
        bitmap.set(19, true);
        assert!(bitmap.get(3));
        assert!(bitmap.get(19));
        assert!(!bitmap.get(20));
        assert_eq!(bitmap.count_ones(), 2);
        bitmap.set(3, false);
        assert_eq!(bitmap.count_ones(), 1);
    }

    #[test]
    fn bitmap_serialization_roundtrip() {
        let mut bitmap = Bitmap::new(13);
        bitmap.set(0, true);
        bitmap.set(12, true);
        let bytes = bitmap.bits.clone();
        let restored = Bitmap::from_bytes(13, &bytes).expect("restore");
        assert_eq!(restored, bitmap);
        assert!(Bitmap::from_bytes(13, &[0]).is_err());
    }

    #[test]
    fn delete_vector_tracks_xmax() {
        let mut vector = DeleteVector::new(20);
        assert!(vector.mark(3, 100));
        assert!(vector.mark(19, 200));
        assert_eq!(vector.xmax(3), Some(100));
        assert_eq!(vector.xmax(4), None);
        assert_eq!(vector.count_ones(), 2);
        assert!(!vector.mark(3, 0));
        assert!(!vector.mark(20, 5));
        assert!(vector.remove(3));
        assert!(!vector.get(3));
    }

    #[test]
    fn delete_vector_serialization_roundtrip() {
        let mut vector = DeleteVector::new(13);
        vector.mark(0, 7);
        vector.mark(12, 9);
        let bytes = vector.encode();
        let restored = DeleteVector::decode(13, &bytes).expect("restore");
        assert_eq!(restored, vector);
        assert!(DeleteVector::decode(13, &[1, 0]).is_err());
        assert!(DeleteVector::decode(13, &[]).is_err());
    }
}
