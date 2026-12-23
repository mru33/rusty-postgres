//! Key comparison.
//!
//! Index keys are stored as raw bytes so the on-page format matches
//! PostgreSQL-style tuple keys. Ordering is supplied by a [`KeyComparator`]
//! instead of being baked into the storage, which lets callers plug in
//! collations or type-aware binary comparisons without changing the tree.

use std::cmp::Ordering;

/// Compares two encoded index keys.
///
/// Implementations must define a total order: for any `a`, `b` and `c`,
/// `compare(a, a)` is [`Ordering::Equal`], and `compare(a, b)` is the reverse of
/// `compare(b, a)`. The B-tree relies on transitivity to keep pages sorted.
pub trait KeyComparator {
    /// Returns the order of `a` relative to `b`.
    fn compare(a: &[u8], b: &[u8]) -> Ordering;

    /// Returns a shortened upper-bound key that is still greater than both
    /// `left` and `right`, or `None` when the key cannot be shortened.
    ///
    /// `next` is the smallest key in the following subtree, when one exists;
    /// an implementation must not return a prefix greater than or equal to it.
    /// The default is no truncation, which is always correct for a custom
    /// comparator.
    fn separator_prefix(_left: &[u8], _right: &[u8], _next: Option<&[u8]>) -> Option<Vec<u8>> {
        None
    }
}

/// The default comparator: unsigned lexicographic byte order.
///
/// This is the natural order of `bytea`/`text` encoded with a consistent
/// collation, and it makes big-endian numeric encodings sort numerically.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OrdComparator;

impl KeyComparator for OrdComparator {
    fn compare(a: &[u8], b: &[u8]) -> Ordering {
        a.cmp(b)
    }

    fn separator_prefix(left: &[u8], right: &[u8], next: Option<&[u8]>) -> Option<Vec<u8>> {
        if left >= right {
            return None;
        }
        let mut position = 0usize;
        while position < left.len() && position < right.len() && left[position] == right[position] {
            position += 1;
        }
        if position >= right.len() {
            return None;
        }
        let mut prefix = right[..=position].to_vec();
        let mut carry = position;
        loop {
            if prefix[carry] < 0xFF {
                prefix[carry] += 1;
                prefix.truncate(carry + 1);
                break;
            }
            if carry == 0 {
                return None;
            }
            carry -= 1;
        }
        if prefix.as_slice() <= right {
            return None;
        }
        if let Some(next) = next {
            if prefix.as_slice() >= next {
                return None;
            }
        }
        Some(prefix)
    }
}

#[cfg(test)]
mod tests {
    use super::{KeyComparator, OrdComparator};
    use std::cmp::Ordering;

    #[test]
    fn lexicographic_order() {
        assert_eq!(OrdComparator::compare(b"abc", b"abd"), Ordering::Less);
        assert_eq!(OrdComparator::compare(b"abc", b"abc"), Ordering::Equal);
        assert_eq!(OrdComparator::compare(b"abd", b"abc"), Ordering::Greater);
        assert_eq!(OrdComparator::compare(b"ab", b"abc"), Ordering::Less);
        assert_eq!(OrdComparator::compare(b"", b"\0"), Ordering::Less);
    }
}
