//! Aggregation kernels over decoded value batches.

use crate::error::TableError;

/// Aggregates supported by the kernels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aggregate {
    /// Wrapping sum.
    Sum,
    /// Smallest value.
    Min,
    /// Largest value.
    Max,
    /// Number of non-null values.
    Count,
}

/// A null bitmap over a value batch (bit set means null).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NullMask {
    len: usize,
    bits: Vec<u8>,
}

impl NullMask {
    /// Creates a mask with no nulls.
    #[must_use]
    pub fn new(len: usize) -> Self {
        Self {
            len,
            bits: vec![0; len.div_ceil(8)],
        }
    }

    /// Builds a mask from packed bytes.
    pub fn from_bytes(len: usize, bytes: &[u8]) -> Result<Self, TableError> {
        if bytes.len() != len.div_ceil(8) {
            return Err(TableError::corrupt("null mask length mismatch"));
        }
        Ok(Self {
            len,
            bits: bytes.to_vec(),
        })
    }

    /// Number of values covered.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when no value is covered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Marks a position as null or not null.
    pub fn set(&mut self, index: usize, null: bool) {
        if index >= self.len {
            return;
        }
        if null {
            self.bits[index / 8] |= 1 << (index % 8);
        } else {
            self.bits[index / 8] &= !(1 << (index % 8));
        }
    }

    /// Returns `true` when the position is null.
    #[must_use]
    pub fn is_null(&self, index: usize) -> bool {
        index < self.len && self.bits[index / 8] & (1 << (index % 8)) != 0
    }

    /// Packed bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bits
    }

    /// Number of null positions, counted with the byte popcount kernel.
    #[must_use]
    pub fn count_nulls(&self) -> u64 {
        rusty_sys::simd::popcount(&self.bits)
    }
}

fn sum_non_null(values: &[u64], nulls: Option<&NullMask>) -> u64 {
    let Some(nulls) = nulls else {
        return rusty_sys::simd::sum_u64(values);
    };
    let mut total = 0u64;
    let mut start = 0usize;
    for index in 0..values.len() {
        if nulls.is_null(index) {
            total = total.wrapping_add(rusty_sys::simd::sum_u64(&values[start..index]));
            start = index + 1;
        }
    }
    total.wrapping_add(rusty_sys::simd::sum_u64(&values[start..]))
}

/// Evaluates one aggregate, skipping null positions.
///
/// `Sum` and `Count` return `Some` even for an empty or all-null input;
/// `Min` and `Max` return `None` when no non-null value exists.
#[must_use]
pub fn aggregate(values: &[u64], nulls: Option<&NullMask>, kind: Aggregate) -> Option<u64> {
    match kind {
        Aggregate::Count => Some(values.len() as u64 - nulls.map_or(0, NullMask::count_nulls)),
        Aggregate::Sum => Some(sum_non_null(values, nulls)),
        Aggregate::Min | Aggregate::Max => {
            let mut result: Option<u64> = None;
            for (index, &value) in values.iter().enumerate() {
                if nulls.is_some_and(|mask| mask.is_null(index)) {
                    continue;
                }
                result = Some(match (result, kind) {
                    (None, _) => value,
                    (Some(current), Aggregate::Min) => current.min(value),
                    (Some(current), Aggregate::Max) => current.max(value),
                    (Some(current), _) => current,
                });
            }
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mask(len: usize, nulls: &[usize]) -> NullMask {
        let mut mask = NullMask::new(len);
        for &index in nulls {
            mask.set(index, true);
        }
        mask
    }

    #[test]
    fn sum_skips_nulls() {
        let values = [1, 2, 3, 4, 5];
        let nulls = mask(5, &[1, 4]);
        assert_eq!(aggregate(&values, Some(&nulls), Aggregate::Sum), Some(8));
        assert_eq!(aggregate(&values, None, Aggregate::Sum), Some(15));
    }

    #[test]
    fn min_and_max_skip_nulls() {
        let values = [9, 2, 7, 4];
        let nulls = mask(4, &[0, 3]);
        assert_eq!(aggregate(&values, Some(&nulls), Aggregate::Min), Some(2));
        assert_eq!(aggregate(&values, Some(&nulls), Aggregate::Max), Some(7));
    }

    #[test]
    fn count_uses_the_null_bitmap() {
        let values = [1, 2, 3, 4];
        let nulls = mask(4, &[0, 2]);
        assert_eq!(aggregate(&values, Some(&nulls), Aggregate::Count), Some(2));
        assert_eq!(aggregate(&values, None, Aggregate::Count), Some(4));
    }

    #[test]
    fn all_null_batch() {
        let values = [1, 2, 3];
        let nulls = mask(3, &[0, 1, 2]);
        assert_eq!(aggregate(&values, Some(&nulls), Aggregate::Sum), Some(0));
        assert_eq!(aggregate(&values, Some(&nulls), Aggregate::Count), Some(0));
        assert_eq!(aggregate(&values, Some(&nulls), Aggregate::Min), None);
        assert_eq!(aggregate(&values, Some(&nulls), Aggregate::Max), None);
    }

    #[test]
    fn empty_batch_aggregates() {
        assert_eq!(aggregate(&[], None, Aggregate::Sum), Some(0));
        assert_eq!(aggregate(&[], None, Aggregate::Count), Some(0));
        assert_eq!(aggregate(&[], None, Aggregate::Min), None);
        assert_eq!(aggregate(&[], None, Aggregate::Max), None);
    }

    #[test]
    fn null_mask_roundtrip() {
        let mut nulls = NullMask::new(10);
        nulls.set(3, true);
        nulls.set(9, true);
        let restored = NullMask::from_bytes(10, nulls.as_bytes()).expect("mask");
        assert_eq!(restored, nulls);
        assert_eq!(nulls.count_nulls(), 2);
        assert!(NullMask::from_bytes(10, &[0]).is_err());
    }
}
