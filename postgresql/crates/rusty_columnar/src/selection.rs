//! Selection vectors and vectorized mask evaluation.

/// A compact set of selected row positions.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SelectionVector {
    len: usize,
    bits: Vec<u8>,
}

impl SelectionVector {
    /// Creates an empty selection over `len` positions.
    #[must_use]
    pub fn new(len: usize) -> Self {
        Self {
            len,
            bits: vec![0; len.div_ceil(8)],
        }
    }

    /// Number of positions the selection can hold.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when the selection is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.count() == 0
    }

    /// Adds a position.
    pub fn push(&mut self, index: usize) {
        if index < self.len {
            self.bits[index / 8] |= 1 << (index % 8);
        }
    }

    /// Returns `true` when the position is selected.
    #[must_use]
    pub fn contains(&self, index: usize) -> bool {
        index < self.len && self.bits[index / 8] & (1 << (index % 8)) != 0
    }

    /// Number of selected positions, counted with the byte popcount kernel.
    #[must_use]
    pub fn count(&self) -> u64 {
        rusty_sys::simd::popcount(&self.bits)
    }

    /// Iterates over selected positions in ascending order.
    pub fn indices(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.len).filter(|index| self.contains(*index))
    }
}

/// Selects positions whose value equals `target`.
#[must_use]
pub fn eq_mask(values: &[u64], target: u64) -> SelectionVector {
    let mut selection = SelectionVector::new(values.len());
    for (chunk_index, chunk) in values.chunks(8).enumerate() {
        let mut mask = 0u8;
        for (offset, &value) in chunk.iter().enumerate() {
            if value == target {
                mask |= 1 << offset;
            }
        }
        while mask != 0 {
            let offset = mask.trailing_zeros() as usize;
            selection.push(chunk_index * 8 + offset);
            mask &= mask - 1;
        }
    }
    selection
}

/// Selects positions whose value lies in `[low, high]`.
#[must_use]
pub fn range_mask(values: &[u64], low: u64, high: u64) -> SelectionVector {
    let mut selection = SelectionVector::new(values.len());
    if low > high {
        return selection;
    }
    for (chunk_index, chunk) in values.chunks(8).enumerate() {
        let mut mask = 0u8;
        for (offset, &value) in chunk.iter().enumerate() {
            if value >= low && value <= high {
                mask |= 1 << offset;
            }
        }
        while mask != 0 {
            let offset = mask.trailing_zeros() as usize;
            selection.push(chunk_index * 8 + offset);
            mask &= mask - 1;
        }
    }
    selection
}

/// Selects code positions whose dictionary entry satisfies `predicate`.
///
/// The predicate runs once per dictionary entry, never once per row.
#[must_use]
pub fn dictionary_mask(
    dictionary: &[u64],
    codes: &[u64],
    predicate: impl Fn(u64) -> bool,
) -> SelectionVector {
    let keep: Vec<bool> = dictionary.iter().copied().map(predicate).collect();
    let mut selection = SelectionVector::new(codes.len());
    for (index, &code) in codes.iter().enumerate() {
        if usize::try_from(code)
            .ok()
            .and_then(|code| keep.get(code))
            .copied()
            .unwrap_or(false)
        {
            selection.push(index);
        }
    }
    selection
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equality_mask_matches_bruteforce() {
        let values = [1, 2, 2, 3, 2, 9, 2, 0, 2];
        let mask = eq_mask(&values, 2);
        let expected: Vec<usize> = values
            .iter()
            .enumerate()
            .filter(|(_, value)| **value == 2)
            .map(|(index, _)| index)
            .collect();
        assert_eq!(mask.indices().collect::<Vec<_>>(), expected);
        assert_eq!(mask.count(), expected.len() as u64);
    }

    #[test]
    fn range_mask_is_inclusive() {
        let values = [0, 1, 2, 3, 4, 5];
        let mask = range_mask(&values, 2, 4);
        assert_eq!(mask.indices().collect::<Vec<_>>(), vec![2, 3, 4]);
        assert!(range_mask(&values, 4, 2).is_empty());
    }

    #[test]
    fn dictionary_mask_filters_codes() {
        let dictionary = [100, 200, 300];
        let codes = [0, 1, 2, 1, 0];
        let mask = dictionary_mask(&dictionary, &codes, |value| value >= 200);
        assert_eq!(mask.indices().collect::<Vec<_>>(), vec![1, 2, 3]);
    }
}
