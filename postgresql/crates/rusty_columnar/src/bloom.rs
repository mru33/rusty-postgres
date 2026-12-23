//! Bloom filters for equality-predicate pruning.

use crate::error::TableError;

/// Default false-positive rate for chunk Bloom filters.
pub const DEFAULT_FALSE_POSITIVE_RATE: f64 = 0.01;

fn splitmix64(mut value: u64) -> u64 {
    value = value.wrapping_add(0x9e37_79b9_7f4a_7c15);
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

fn hash_bytes(tag: u8, bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64 ^ u64::from(tag);
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    splitmix64(hash)
}

/// A Bloom filter over tagged byte strings.
///
/// The tag separates value domains (for example integer codes from text) so a
/// predicate for one column kind cannot accidentally match another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BloomFilter {
    bit_len: u64,
    hashes: u8,
    bits: Vec<u8>,
}

impl BloomFilter {
    /// Creates a filter for `expected_rows` entries at the requested
    /// false-positive rate.
    ///
    /// The rate is clamped to `[1e-6, 0.5]`; non-finite values use the default.
    #[must_use]
    pub fn new(expected_rows: usize, false_positive_rate: f64) -> Self {
        let rate = if false_positive_rate.is_finite() && false_positive_rate > 0.0 {
            false_positive_rate.clamp(1e-6, 0.5)
        } else {
            DEFAULT_FALSE_POSITIVE_RATE
        };
        let rows = expected_rows.max(1) as f64;
        let ln2 = std::f64::consts::LN_2;
        let bits = (-(rows * rate.ln()) / (ln2 * ln2)).ceil() as u64;
        let bit_len = bits.max(8);
        let hashes = ((bit_len as f64 / rows) * ln2).round().clamp(1.0, 16.0) as u8;
        Self {
            bit_len,
            hashes,
            bits: vec![0; bit_len.div_ceil(8) as usize],
        }
    }

    /// Rebuilds a filter from serialized fields.
    pub fn from_raw(bit_len: u64, hashes: u8, bits: Vec<u8>) -> Result<Self, TableError> {
        if bit_len == 0 || hashes == 0 || hashes > 16 {
            return Err(TableError::corrupt("invalid Bloom filter parameters"));
        }
        if bits.len() as u64 != bit_len.div_ceil(8) {
            return Err(TableError::corrupt("Bloom filter bit length mismatch"));
        }
        Ok(Self {
            bit_len,
            hashes,
            bits,
        })
    }

    /// Number of bits in the filter.
    #[must_use]
    pub fn bit_len(&self) -> u64 {
        self.bit_len
    }

    /// Number of hash functions.
    #[must_use]
    pub fn hashes(&self) -> u8 {
        self.hashes
    }

    /// Raw bit array.
    #[must_use]
    pub fn bits(&self) -> &[u8] {
        &self.bits
    }

    fn indexes(&self, tag: u8, bytes: &[u8]) -> impl Iterator<Item = u64> + '_ {
        let first = hash_bytes(tag, bytes);
        let second = splitmix64(first ^ 0x9e37_79b9_7f4a_7c15) | 1;
        (0..u64::from(self.hashes))
            .map(move |index| first.wrapping_add(index.wrapping_mul(second)) % self.bit_len)
    }

    /// Inserts a tagged byte string.
    pub fn insert(&mut self, tag: u8, bytes: &[u8]) {
        let indexes: Vec<u64> = self.indexes(tag, bytes).collect();
        for index in indexes {
            let index = index as usize;
            self.bits[index / 8] |= 1 << (index % 8);
        }
    }

    /// Inserts a tagged `u64` in little-endian form.
    pub fn insert_u64(&mut self, tag: u8, value: u64) {
        self.insert(tag, &value.to_le_bytes());
    }

    /// Returns `false` only when the value is certainly absent.
    #[must_use]
    pub fn might_contain(&self, tag: u8, bytes: &[u8]) -> bool {
        self.indexes(tag, bytes).all(|index| {
            let index = index as usize;
            self.bits[index / 8] & (1 << (index % 8)) != 0
        })
    }

    /// Returns `false` only when the tagged `u64` is certainly absent.
    #[must_use]
    pub fn might_contain_u64(&self, tag: u8, value: u64) -> bool {
        self.might_contain(tag, &value.to_le_bytes())
    }

    /// Appends the serialized filter to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        crate::varint::write_u64(out, self.bit_len);
        out.push(self.hashes);
        crate::varint::write_u64(out, self.bits.len() as u64);
        out.extend_from_slice(&self.bits);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn has_no_false_negatives() {
        let mut bloom = BloomFilter::new(1000, 0.01);
        for value in 0..1000u64 {
            bloom.insert_u64(7, value);
        }
        for value in 0..1000u64 {
            assert!(bloom.might_contain_u64(7, value), "{value}");
        }
    }

    #[test]
    fn false_positive_rate_is_bounded() {
        let mut bloom = BloomFilter::new(1000, 0.01);
        for value in 0..1000u64 {
            bloom.insert_u64(1, value);
        }
        let false_positives = (1_000_000..1_010_000u64)
            .filter(|value| bloom.might_contain_u64(1, *value))
            .count();
        assert!(
            false_positives < 300,
            "false positives: {false_positives} of 10000"
        );
    }

    #[test]
    fn tags_separate_domains() {
        let mut bloom = BloomFilter::new(10, 0.01);
        bloom.insert_u64(1, 42);
        assert!(bloom.might_contain_u64(1, 42));
        assert!(!bloom.might_contain_u64(2, 42));
    }

    #[test]
    fn serialization_roundtrip() {
        let mut bloom = BloomFilter::new(100, 0.05);
        for value in 0..100u64 {
            bloom.insert_u64(3, value);
        }
        let mut bytes = Vec::new();
        bloom.encode(&mut bytes);
        let restored = BloomFilter::from_raw(bloom.bit_len, bloom.hashes, bloom.bits.clone())
            .expect("restore");
        assert_eq!(restored, bloom);
        assert!(BloomFilter::from_raw(1, 0, vec![0]).is_err());
        assert!(BloomFilter::from_raw(8, 1, vec![0, 0]).is_err());
    }

    #[test]
    fn text_values_roundtrip() {
        let mut bloom = BloomFilter::new(4, 0.01);
        bloom.insert(9, b"hello");
        assert!(bloom.might_contain(9, b"hello"));
        assert!(!bloom.might_contain(9, b"world"));
    }
}
