//! Key comparison.
//!
//! Index keys are stored as raw bytes so the on-page format matches future
//! PostgreSQL-style tuple keys. Ordering is supplied by a [`KeyComparator`]
//! instead of being baked into the storage, which lets a later version plug in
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
