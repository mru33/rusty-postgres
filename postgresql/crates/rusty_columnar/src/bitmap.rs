//! A fixed-length bitmap used for delete vectors.

use crate::error::TableError;

/// A dense bitmap of `len` bits, stored least-significant bit first.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeleteVector {
    len: usize,
    bits: Vec<u8>,
}

impl DeleteVector {
    /// Creates an empty delete vector of `len` bits.
    #[must_use]
    pub fn new(len: usize) -> Self {
        Self {
            len,
            bits: vec![0; len.div_ceil(8)],
        }
    }

    /// Rebuilds a delete vector from serialized bytes.
    pub fn from_bytes(len: usize, bits: &[u8]) -> Result<Self, TableError> {
        if bits.len() != len.div_ceil(8) {
            return Err(TableError::Corrupt(
                "delete vector length does not match row count".to_owned(),
            ));
        }
        Ok(Self {
            len,
            bits: bits.to_vec(),
        })
    }

    /// Number of bits in the vector.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when the vector has no bits.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns the raw bitmap bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bits
    }

    /// Returns whether bit `index` is set.
    #[must_use]
    pub fn get(&self, index: usize) -> bool {
        if index >= self.len {
            return false;
        }
        self.bits[index / 8] & (1 << (index % 8)) != 0
    }

    /// Sets or clears bit `index`; out-of-range indices are ignored.
    pub fn set(&mut self, index: usize, value: bool) {
        if index >= self.len {
            return;
        }
        if value {
            self.bits[index / 8] |= 1 << (index % 8);
        } else {
            self.bits[index / 8] &= !(1 << (index % 8));
        }
    }

    /// Number of set bits.
    #[must_use]
    pub fn count_ones(&self) -> usize {
        self.bits
            .iter()
            .map(|byte| byte.count_ones() as usize)
            .sum()
    }

    /// Returns `true` when no bit is set.
    #[must_use]
    pub fn is_clear(&self) -> bool {
        self.bits.iter().all(|&byte| byte == 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_get_and_count() {
        let mut vector = DeleteVector::new(20);
        assert!(!vector.get(3));
        vector.set(3, true);
        vector.set(19, true);
        assert!(vector.get(3));
        assert!(vector.get(19));
        assert!(!vector.get(20));
        assert_eq!(vector.count_ones(), 2);
        vector.set(3, false);
        assert_eq!(vector.count_ones(), 1);
    }

    #[test]
    fn serialization_roundtrip() {
        let mut vector = DeleteVector::new(13);
        vector.set(0, true);
        vector.set(12, true);
        let restored = DeleteVector::from_bytes(13, vector.as_bytes()).expect("restore");
        assert_eq!(restored, vector);
        assert!(DeleteVector::from_bytes(13, &[0]).is_err());
    }
}
