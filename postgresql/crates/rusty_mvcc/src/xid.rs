//! Transaction and command identifiers.
//!
//! [`TransactionId`] is a 32-bit counter that wraps around, exactly like
//! PostgreSQL's `TransactionId`. Naive numeric comparison is therefore wrong
//! across the wrap point; use [`TransactionId::is_older_than`] instead. The
//! first few values are reserved:
//!
//! | value | name |
//! |-------|------|
//! | 0 | [`TransactionId::INVALID`] |
//! | 1 | [`TransactionId::BOOTSTRAP`] |
//! | 2 | [`TransactionId::FROZEN`] |
//! | 3 | [`TransactionId::FIRST_NORMAL`] |
//!
//! Values below `FIRST_NORMAL` are "special": they never correspond to a real
//! transaction and are compared numerically. Normal values are compared modulo
//! 2^32, assuming the two ids are less than 2^31 apart.

use std::fmt;

use crate::error::MvccError;

/// A transaction identifier.
///
/// Ordering is intentionally *not* the MVCC order: the derived [`Ord`] is the
/// plain numeric order needed for collection keys. Use
/// [`TransactionId::is_older_than`] for wraparound-aware comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct TransactionId(u32);

impl TransactionId {
    /// The invalid transaction id (`InvalidTransactionId`, 0).
    pub const INVALID: Self = Self(0);
    /// The bootstrap transaction id (`BootstrapTransactionId`, 1).
    pub const BOOTSTRAP: Self = Self(1);
    /// The frozen transaction id (`FrozenTransactionId`, 2).
    pub const FROZEN: Self = Self(2);
    /// The first id that may denote a real transaction
    /// (`FirstNormalTransactionId`, 3).
    pub const FIRST_NORMAL: Self = Self(3);
    /// The largest representable id.
    pub const MAX: Self = Self(u32::MAX);

    /// Builds an id from its raw 32-bit representation.
    #[must_use]
    pub const fn from_u32(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the raw 32-bit representation.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0
    }

    /// Returns `true` unless this is [`TransactionId::INVALID`].
    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.0 != Self::INVALID.0
    }

    /// Returns `true` when this id can denote a real transaction, i.e. it is
    /// at least [`TransactionId::FIRST_NORMAL`].
    #[must_use]
    pub const fn is_normal(self) -> bool {
        self.0 >= Self::FIRST_NORMAL.0
    }

    /// Returns `true` for the reserved ids below
    /// [`TransactionId::FIRST_NORMAL`].
    #[must_use]
    pub const fn is_special(self) -> bool {
        !self.is_normal()
    }

    /// Returns `true` when `self` precedes `other` in transaction order,
    /// accounting for wraparound.
    ///
    /// Two normal ids are compared as their signed 32-bit difference, which is
    /// correct as long as they are less than 2^31 apart. If either id is
    /// special, both are compared numerically.
    #[must_use]
    pub fn is_older_than(self, other: Self) -> bool {
        if self.is_normal() && other.is_normal() {
            (self.0.wrapping_sub(other.0) as i32) < 0
        } else {
            self.0 < other.0
        }
    }

    /// Returns the older of two ids, using wraparound-aware comparison.
    #[must_use]
    pub fn min(self, other: Self) -> Self {
        if other.is_older_than(self) {
            other
        } else {
            self
        }
    }

    /// Returns the newer of two ids, using wraparound-aware comparison.
    #[must_use]
    pub fn max(self, other: Self) -> Self {
        if self.is_older_than(other) {
            other
        } else {
            self
        }
    }

    /// Returns the next id, skipping the reserved values.
    ///
    /// This mirrors PostgreSQL's `TransactionIdAdvance`: wrapping past the
    /// maximum lands on [`TransactionId::FIRST_NORMAL`], never on a special id.
    #[must_use]
    pub fn next(self) -> Self {
        let mut next = self.0.wrapping_add(1);
        if next < Self::FIRST_NORMAL.0 {
            next = Self::FIRST_NORMAL.0;
        }
        Self(next)
    }

    /// Like [`TransactionId::next`], but reports wraparound as an error
    /// instead of silently continuing at [`TransactionId::FIRST_NORMAL`].
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Wrap`] when `self` is the maximum id.
    pub fn checked_next(self) -> Result<Self, MvccError> {
        if self == Self::MAX {
            return Err(MvccError::Wrap);
        }
        Ok(self.next())
    }

    /// Returns how many ids `self` is behind `now` (wrapping).
    #[must_use]
    pub fn age(self, now: Self) -> u32 {
        now.0.wrapping_sub(self.0)
    }

    /// Returns the id `distance` values ahead, skipping special values.
    #[must_use]
    pub fn offset(self, distance: u32) -> Self {
        let mut id = self;
        for _ in 0..distance {
            id = id.next();
        }
        id
    }
}

impl fmt::Display for TransactionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<u32> for TransactionId {
    fn from(raw: u32) -> Self {
        Self(raw)
    }
}

impl From<TransactionId> for u32 {
    fn from(xid: TransactionId) -> Self {
        xid.0
    }
}

/// A command identifier within a transaction.
///
/// Every statement in a transaction gets the next command id, so the executor
/// can tell "inserted earlier in this transaction" apart from "inserted by the
/// command currently running".
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct CommandId(u32);

impl CommandId {
    /// The invalid command id (0).
    pub const INVALID: Self = Self(0);
    /// The first command id of a transaction (`FirstCommandId`, 0).
    pub const FIRST: Self = Self(0);
    /// The largest representable command id.
    pub const MAX: Self = Self(u32::MAX);

    /// Builds a command id from its raw representation.
    #[must_use]
    pub const fn from_u32(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the raw 32-bit representation.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0
    }

    /// Returns the next command id, wrapping at the maximum.
    #[must_use]
    pub fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

impl fmt::Display for CommandId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<u32> for CommandId {
    fn from(raw: u32) -> Self {
        Self(raw)
    }
}

impl From<CommandId> for u32 {
    fn from(cid: CommandId) -> Self {
        cid.0
    }
}

#[cfg(test)]
mod tests {
    use super::{CommandId, TransactionId};
    use crate::error::MvccError;

    #[test]
    fn special_ids_have_postgresql_values() {
        assert_eq!(TransactionId::INVALID.as_u32(), 0);
        assert_eq!(TransactionId::BOOTSTRAP.as_u32(), 1);
        assert_eq!(TransactionId::FROZEN.as_u32(), 2);
        assert_eq!(TransactionId::FIRST_NORMAL.as_u32(), 3);
        assert!(TransactionId::FROZEN.is_special());
        assert!(TransactionId::FIRST_NORMAL.is_normal());
        assert!(!TransactionId::INVALID.is_valid());
        assert!(TransactionId::BOOTSTRAP.is_valid());
    }

    #[test]
    fn normal_xids_compare_numerically_without_wrap() {
        let a = TransactionId::from_u32(100);
        let b = TransactionId::from_u32(200);
        assert!(a.is_older_than(b));
        assert!(!b.is_older_than(a));
    }

    #[test]
    fn comparison_wraps_at_max() {
        let before_wrap = TransactionId::MAX;
        let after_wrap = TransactionId::from_u32(5);
        assert!(before_wrap.is_older_than(after_wrap));
        assert!(!after_wrap.is_older_than(before_wrap));
        assert!(
            TransactionId::from_u32(0x8000_0000)
                .is_older_than(TransactionId::from_u32(0x8000_0001))
        );
    }

    #[test]
    fn equal_xids_are_not_older() {
        let xid = TransactionId::from_u32(42);
        assert!(!xid.is_older_than(xid));
    }

    #[test]
    fn special_ids_compare_numerically() {
        assert!(TransactionId::FROZEN.is_older_than(TransactionId::FIRST_NORMAL));
        assert!(!TransactionId::MAX.is_older_than(TransactionId::INVALID));
        assert!(TransactionId::INVALID.is_older_than(TransactionId::BOOTSTRAP));
    }

    #[test]
    fn next_skips_reserved_values() {
        assert_eq!(TransactionId::INVALID.next(), TransactionId::FIRST_NORMAL);
        assert_eq!(TransactionId::BOOTSTRAP.next(), TransactionId::FIRST_NORMAL);
        assert_eq!(TransactionId::FROZEN.next(), TransactionId::FIRST_NORMAL);
        assert_eq!(
            TransactionId::MAX.next(),
            TransactionId::FIRST_NORMAL,
            "wrapping advances to the first normal id"
        );
        assert_eq!(
            TransactionId::from_u32(7).next(),
            TransactionId::from_u32(8)
        );
    }

    #[test]
    fn checked_next_reports_wrap() {
        assert!(matches!(
            TransactionId::MAX.checked_next(),
            Err(MvccError::Wrap)
        ));
        assert_eq!(
            TransactionId::from_u32(7).checked_next().unwrap(),
            TransactionId::from_u32(8)
        );
    }

    #[test]
    fn display_is_decimal() {
        assert_eq!(TransactionId::from_u32(1234).to_string(), "1234");
        assert_eq!(CommandId::from_u32(7).to_string(), "7");
    }

    #[test]
    fn age_wraps_around() {
        assert_eq!(
            TransactionId::from_u32(10).age(TransactionId::from_u32(15)),
            5
        );
        assert_eq!(TransactionId::MAX.age(TransactionId::from_u32(2)), 3);
    }

    #[test]
    fn offset_skips_special_ids() {
        assert_eq!(
            TransactionId::from_u32(1).offset(1),
            TransactionId::FIRST_NORMAL
        );
        assert_eq!(
            TransactionId::from_u32(7).offset(3),
            TransactionId::from_u32(10)
        );
    }

    #[test]
    fn command_id_advances() {
        assert_eq!(CommandId::FIRST.next(), CommandId::from_u32(1));
        assert_eq!(CommandId::MAX.next(), CommandId::FIRST);
        assert_eq!(CommandId::default(), CommandId::INVALID);
    }
}
