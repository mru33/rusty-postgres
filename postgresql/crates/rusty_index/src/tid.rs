//! Heap tuple identifiers stored alongside index keys.

use std::fmt;

/// A heap tuple identifier: an opaque 64-bit value owned by the heap.
///
/// The index never interprets the value; it only stores it and returns it to
/// callers. A future heap can pack a block number and an offset number into
/// these bits the way PostgreSQL packs `ItemPointerData`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Tid(u64);

impl Tid {
    /// A sentinel used when no tuple is associated with a value.
    pub const INVALID: Self = Self(u64::MAX);

    /// Wraps a raw 64-bit tuple identifier.
    #[must_use]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Returns the raw 64-bit value.
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

impl fmt::Display for Tid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "({})", self.0)
    }
}

impl From<u64> for Tid {
    fn from(raw: u64) -> Self {
        Self(raw)
    }
}

impl From<Tid> for u64 {
    fn from(tid: Tid) -> Self {
        tid.0
    }
}

#[cfg(test)]
mod tests {
    use super::Tid;

    #[test]
    fn raw_roundtrip_and_ordering() {
        assert_eq!(Tid::new(7).raw(), 7);
        assert_eq!(u64::from(Tid::from(9)), 9);
        assert!(Tid::new(1) < Tid::new(2));
        assert_eq!(Tid::INVALID.raw(), u64::MAX);
        assert_eq!(Tid::new(3).to_string(), "(3)");
    }
}
