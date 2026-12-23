//! A 64-bit transaction id prototype.
//!
//! # Encoding
//!
//! [`Xid64`] packs an epoch in the high half and a 32-bit xid offset in the low
//! half:
//!
//! ```text
//! raw = (u64::from(epoch) << 32) | u64::from(xid)
//! ```
//!
//! The epoch is a counter that increments when the 32-bit offset wraps. Two
//! ids are ordered by comparing their raw `u64` values, so ordering is total
//! and never needs the wraparound window that [`TransactionId::is_older_than`]
//! requires.
//!
//! # Current runtime path
//!
//! The running system keeps using [`TransactionId`]: heap tuple headers,
//! snapshots, the commit log, subtransaction links and multixact members all
//! store 32 bits. [`Xid64`] is a separate prototype and does not change those
//! structures.
//!
//! # Migration
//!
//! The migration keeps 32-bit ids at the storage boundary and widens one layer
//! at a time:
//!
//! 1. Convert a 32-bit id to [`Xid64`] with [`Xid64::from_xid`] when it enters
//!    a long-lived in-memory structure (snapshot lists, transaction tables).
//! 2. Carry the epoch alongside the existing id so ordering inside that
//!    structure no longer depends on the 2^31-distance assumption.
//! 3. Convert back with [`Xid64::xid`] at tuple boundaries, where the on-disk
//!    format still stores a 32-bit `xmin`/`xmax`.
//! 4. Replace [`crate::xidgen::XidGen`] with [`Xid64Gen`] once every consumer
//!    can carry the epoch.
//!
//! Conversions at the boundary are lossy by design: the low 32 bits survive
//! and the epoch is dropped.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::xid::TransactionId;

/// A 64-bit transaction id made of an epoch and a 32-bit offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Xid64(u64);

impl Xid64 {
    /// The invalid 64-bit id (epoch 0, offset [`TransactionId::INVALID`]).
    pub const INVALID: Self = Self(0);

    /// Builds an id from its raw 64-bit representation.
    #[must_use]
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    /// Returns the raw 64-bit representation.
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }

    /// Combines an epoch with a 32-bit xid.
    #[must_use]
    pub const fn from_parts(epoch: u32, xid: TransactionId) -> Self {
        Self(((epoch as u64) << 32) | (xid.as_u32() as u64))
    }

    /// Returns the epoch (the high 32 bits).
    #[must_use]
    pub const fn epoch(self) -> u32 {
        (self.0 >> 32) as u32
    }

    /// Returns the 32-bit offset (the low 32 bits).
    #[must_use]
    pub const fn xid(self) -> TransactionId {
        TransactionId::from_u32(self.0 as u32)
    }

    /// Returns the 32-bit offset as a plain integer.
    #[must_use]
    pub const fn offset(self) -> u32 {
        self.0 as u32
    }

    /// Converts a 32-bit id into epoch 0.
    #[must_use]
    pub const fn from_xid(xid: TransactionId) -> Self {
        Self::from_parts(0, xid)
    }

    /// Converts a 32-bit id using an explicit epoch.
    #[must_use]
    pub const fn from_xid_with_epoch(xid: TransactionId, epoch: u32) -> Self {
        Self::from_parts(epoch, xid)
    }

    /// Returns the same offset in the next epoch.
    #[must_use]
    pub const fn next_epoch(self) -> Self {
        Self::from_parts(self.epoch().wrapping_add(1), self.xid())
    }

    /// Compares two ids by their raw 64-bit value, without wraparound.
    #[must_use]
    pub const fn is_older_than(self, other: Self) -> bool {
        self.0 < other.0
    }
}

impl From<TransactionId> for Xid64 {
    fn from(xid: TransactionId) -> Self {
        Self::from_xid(xid)
    }
}

impl From<Xid64> for TransactionId {
    fn from(xid: Xid64) -> Self {
        xid.xid()
    }
}

impl fmt::Display for Xid64 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.epoch(), self.xid())
    }
}

/// Prototype 64-bit id generator.
///
/// The counter is a single [`AtomicU64`], so the epoch increments naturally
/// when the low 32 bits wrap.
#[derive(Debug)]
pub struct Xid64Gen {
    next: AtomicU64,
}

impl Xid64Gen {
    /// Creates a generator starting at `start`.
    #[must_use]
    pub fn new(start: Xid64) -> Self {
        Self {
            next: AtomicU64::new(start.raw()),
        }
    }

    /// Creates a generator from a 32-bit start and an epoch.
    #[must_use]
    pub fn from_xid(start: TransactionId, epoch: u32) -> Self {
        Self::new(Xid64::from_parts(epoch, start))
    }

    /// Returns the next id that will be handed out.
    #[must_use]
    pub fn peek(&self) -> Xid64 {
        Xid64::from_raw(self.next.load(Ordering::Acquire))
    }

    /// Hands out the next 64-bit id.
    #[must_use]
    pub fn next_xid(&self) -> Xid64 {
        Xid64::from_raw(self.next.fetch_add(1, Ordering::AcqRel))
    }
}

#[cfg(test)]
mod tests {
    use super::{Xid64, Xid64Gen};
    use crate::xid::TransactionId;

    fn xid(raw: u32) -> TransactionId {
        TransactionId::from_u32(raw)
    }

    #[test]
    fn epoch_offset_encoding_roundtrips() {
        let id = Xid64::from_parts(7, xid(123));
        assert_eq!(id.raw(), (7u64 << 32) | 123);
        assert_eq!(id.epoch(), 7);
        assert_eq!(id.xid(), xid(123));
        assert_eq!(id.offset(), 123);
        assert_eq!(Xid64::from_raw(id.raw()), id);
    }

    #[test]
    fn encoding_uses_the_high_half_for_the_epoch() {
        let id = Xid64::from_parts(1, xid(0));
        assert_eq!(id.raw(), 1u64 << 32);
        assert_eq!(id.epoch(), 1);
        assert_eq!(Xid64::from_parts(u32::MAX, xid(u32::MAX)).raw(), u64::MAX);
    }

    #[test]
    fn ordering_crosses_the_32_bit_boundary() {
        let before = Xid64::from_parts(0, xid(u32::MAX));
        let after = Xid64::from_parts(1, xid(0));
        assert!(before.is_older_than(after));
        assert!(before < after);
        assert!(!after.is_older_than(before));
        assert!(Xid64::from_parts(1, xid(5)) < Xid64::from_parts(1, xid(6)));
        assert!(Xid64::from_parts(2, xid(0)) > Xid64::from_parts(1, xid(u32::MAX)));
    }

    #[test]
    fn generator_increments_the_epoch_on_overflow() {
        let generator = Xid64Gen::new(Xid64::from_parts(0, xid(u32::MAX)));
        assert_eq!(generator.peek(), Xid64::from_parts(0, xid(u32::MAX)));
        let last = generator.next_xid();
        let wrapped = generator.next_xid();
        assert_eq!(last.epoch(), 0);
        assert_eq!(last.xid(), xid(u32::MAX));
        assert_eq!(wrapped.epoch(), 1);
        assert_eq!(wrapped.xid(), xid(0));
        assert!(last.is_older_than(wrapped));
    }

    #[test]
    fn generator_hands_out_unique_increasing_ids() {
        let generator = Xid64Gen::from_xid(xid(100), 3);
        let mut previous = generator.next_xid();
        assert_eq!(previous.epoch(), 3);
        for _ in 0..100 {
            let current = generator.next_xid();
            assert!(previous.is_older_than(current));
            previous = current;
        }
    }

    #[test]
    fn conversion_at_tuple_boundaries_is_lossy_by_epoch() {
        let wide = Xid64::from_parts(9, xid(77));
        let narrow: TransactionId = wide.into();
        assert_eq!(narrow, xid(77));
        let back = Xid64::from(narrow);
        assert_eq!(back.epoch(), 0);
        assert_eq!(back.xid(), xid(77));
    }

    #[test]
    fn special_xids_survive_conversion() {
        assert_eq!(
            Xid64::from(TransactionId::INVALID).xid(),
            TransactionId::INVALID
        );
        assert_eq!(
            Xid64::from_parts(4, TransactionId::FROZEN).xid(),
            TransactionId::FROZEN
        );
        assert_eq!(
            Xid64::from_xid_with_epoch(TransactionId::FIRST_NORMAL, 2),
            Xid64::from_parts(2, TransactionId::FIRST_NORMAL)
        );
    }

    #[test]
    fn next_epoch_keeps_the_offset() {
        let id = Xid64::from_parts(5, xid(42));
        let next = id.next_epoch();
        assert_eq!(next.epoch(), 6);
        assert_eq!(next.xid(), xid(42));
        assert!(id.is_older_than(next));
    }

    #[test]
    fn display_shows_epoch_and_offset() {
        assert_eq!(Xid64::from_parts(2, xid(9)).to_string(), "2:9");
        assert_eq!(Xid64::default(), Xid64::INVALID);
    }
}
