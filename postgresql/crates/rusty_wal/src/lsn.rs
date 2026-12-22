//! Log sequence numbers.
//!
//! An [`Lsn`] is a byte offset into the logical WAL stream.  Like PostgreSQL's
//! `XLogRecPtr`, it is printed as two uppercase hexadecimal halves
//! (`high/low`), for example `0/16B6C50`.

use std::fmt;
use std::ops::{Add, AddAssign, Sub, SubAssign};

/// A log sequence number: a byte offset into the WAL stream.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Lsn(u64);

impl Lsn {
    /// The first LSN in the log.
    pub const ZERO: Self = Self(0);

    /// Creates an LSN from a raw byte offset.
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Creates an LSN from a raw byte offset.
    pub const fn from_u64(value: u64) -> Self {
        Self(value)
    }

    /// Returns the raw byte offset.
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// The WAL segment number that contains this LSN.
    ///
    /// `segment_size` must be non-zero.
    pub const fn segment_number(self, segment_size: u64) -> u64 {
        self.0 / segment_size
    }

    /// The byte offset of this LSN inside its WAL segment.
    ///
    /// `segment_size` must be non-zero.
    pub const fn offset_in_segment(self, segment_size: u64) -> u64 {
        self.0 % segment_size
    }

    /// The first LSN of the segment that contains this LSN.
    pub const fn segment_start(self, segment_size: u64) -> Self {
        Self(self.segment_number(segment_size) * segment_size)
    }

    /// The number of bytes between `earlier` and `self`, or `None` when
    /// `earlier` is greater than `self`.
    pub const fn checked_distance(self, earlier: Self) -> Option<u64> {
        self.0.checked_sub(earlier.0)
    }

    /// Adds `amount`, returning `None` on overflow.
    pub const fn checked_add(self, amount: u64) -> Option<Self> {
        match self.0.checked_add(amount) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    /// Rounds up to the next multiple of `align`.
    ///
    /// A zero alignment leaves the value unchanged.  The result saturates at
    /// [`u64::MAX`] instead of overflowing.
    pub const fn align_up(self, align: u64) -> Self {
        if align == 0 {
            return self;
        }
        let remainder = self.0 % align;
        if remainder == 0 {
            self
        } else {
            Self(self.0.saturating_add(align - remainder))
        }
    }

    /// Returns `true` when the LSN is exactly zero.
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }
}

impl fmt::Display for Lsn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:X}/{:X}", self.0 >> 32, self.0 & 0xFFFF_FFFF)
    }
}

impl From<u64> for Lsn {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl From<Lsn> for u64 {
    fn from(lsn: Lsn) -> Self {
        lsn.0
    }
}

impl Add<u64> for Lsn {
    type Output = Self;

    fn add(self, rhs: u64) -> Self::Output {
        Self(self.0 + rhs)
    }
}

impl AddAssign<u64> for Lsn {
    fn add_assign(&mut self, rhs: u64) {
        self.0 += rhs;
    }
}

impl Sub<u64> for Lsn {
    type Output = Self;

    fn sub(self, rhs: u64) -> Self::Output {
        Self(self.0 - rhs)
    }
}

impl SubAssign<u64> for Lsn {
    fn sub_assign(&mut self, rhs: u64) {
        self.0 -= rhs;
    }
}

impl Sub for Lsn {
    type Output = u64;

    fn sub(self, rhs: Self) -> Self::Output {
        self.0 - rhs.0
    }
}

#[cfg(test)]
mod tests {
    use super::Lsn;

    #[test]
    fn display_uses_postgresql_hex_format() {
        assert_eq!(Lsn::ZERO.to_string(), "0/0");
        assert_eq!(Lsn::new(0x16B6C50).to_string(), "0/16B6C50");
        assert_eq!(Lsn::new(0x1_0000_0000).to_string(), "1/0");
        assert_eq!(Lsn::new(0x1_0000_0010).to_string(), "1/10");
    }

    #[test]
    fn add_and_sub_roundtrip() {
        let start = Lsn::new(0x2000);
        let end = start + 0x40;
        assert_eq!(end, Lsn::new(0x2040));
        assert_eq!(end - 0x40, start);
        assert_eq!(end - start, 0x40);
    }

    #[test]
    fn add_assign_and_sub_assign() {
        let mut lsn = Lsn::new(10);
        lsn += 5;
        assert_eq!(lsn, Lsn::new(15));
        lsn -= 3;
        assert_eq!(lsn, Lsn::new(12));
    }

    #[test]
    fn ordering_follows_numeric_value() {
        assert!(Lsn::new(1) < Lsn::new(2));
        assert!(Lsn::new(2) > Lsn::new(1));
        assert_eq!(Lsn::new(7), Lsn::new(7));
        let mut values = [Lsn::new(9), Lsn::new(1), Lsn::new(5)];
        values.sort();
        assert_eq!(values, [Lsn::new(1), Lsn::new(5), Lsn::new(9)]);
    }

    #[test]
    fn segment_number_and_offset() {
        let lsn = Lsn::new(250);
        assert_eq!(lsn.segment_number(100), 2);
        assert_eq!(lsn.offset_in_segment(100), 50);
        assert_eq!(lsn.segment_start(100), Lsn::new(200));
        assert_eq!(Lsn::new(200).offset_in_segment(100), 0);
    }

    #[test]
    fn align_up_rounds_to_multiple() {
        assert_eq!(Lsn::new(0).align_up(8), Lsn::new(0));
        assert_eq!(Lsn::new(1).align_up(8), Lsn::new(8));
        assert_eq!(Lsn::new(8).align_up(8), Lsn::new(8));
        assert_eq!(Lsn::new(9).align_up(8), Lsn::new(16));
        assert_eq!(Lsn::new(9).align_up(0), Lsn::new(9));
    }

    #[test]
    fn checked_helpers_report_overflow() {
        assert_eq!(Lsn::new(1).checked_add(2), Some(Lsn::new(3)));
        assert_eq!(Lsn::new(u64::MAX).checked_add(1), None);
        assert_eq!(Lsn::new(5).checked_distance(Lsn::new(3)), Some(2));
        assert_eq!(Lsn::new(3).checked_distance(Lsn::new(5)), None);
    }

    #[test]
    fn conversions_roundtrip() {
        let lsn: Lsn = 42u64.into();
        assert_eq!(lsn.as_u64(), 42);
        assert_eq!(lsn, Lsn::from_u64(42));
        assert!(!lsn.is_zero());
        assert!(Lsn::ZERO.is_zero());
        let raw: u64 = lsn.into();
        assert_eq!(raw, 42);
    }
}
