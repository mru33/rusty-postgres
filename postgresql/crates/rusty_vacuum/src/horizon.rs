//! Freeze horizons, `relfrozenxid` advancement and transaction-id age.
//!
//! Vacuum may freeze a tuple once its inserting transaction is older than the
//! freeze limit. The limit is derived from the oldest xid any live snapshot can
//! still see, minus `vacuum_freeze_min_age`. The relation's `relfrozenxid`
//! records the oldest xid that may still be present in a tuple, so it can only
//! move forward, never backward.
//!
//! Age is measured with wrapping arithmetic, exactly like PostgreSQL's
//! `TransactionIdAge`, so a horizon just past the 32-bit wrap point still
//! works.

use rusty_mvcc::{FreezeHorizon, TransactionId, xid_age as mvcc_xid_age};

/// Returns how many transaction ids have elapsed from `xid` to `now`.
///
/// The subtraction wraps, so the result stays correct across the wrap point as
/// long as the two ids are less than 2^31 apart.
#[must_use]
pub fn xid_age(xid: TransactionId, now: TransactionId) -> u32 {
    mvcc_xid_age(xid, now)
}

/// The freeze decision state of one vacuum run.
///
/// It combines the MVCC [`FreezeHorizon`] (which xids may be frozen) with the
/// relation's `relfrozenxid` (the oldest xid that may still be stored).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VacuumHorizon {
    horizon: FreezeHorizon,
    relfrozenxid: TransactionId,
}

impl VacuumHorizon {
    /// Builds a horizon from the oldest visible xid, the freeze minimum age and
    /// the relation's current `relfrozenxid`.
    #[must_use]
    pub fn new(
        oldest_xmin: TransactionId,
        freeze_min_age: u32,
        relfrozenxid: TransactionId,
    ) -> Self {
        Self {
            horizon: FreezeHorizon::from_age(oldest_xmin, freeze_min_age),
            relfrozenxid,
        }
    }

    /// Builds a horizon from an explicit freeze horizon and `relfrozenxid`.
    #[must_use]
    pub fn from_horizon(horizon: FreezeHorizon, relfrozenxid: TransactionId) -> Self {
        Self {
            horizon,
            relfrozenxid,
        }
    }

    /// The oldest xid still visible to any snapshot.
    #[must_use]
    pub fn oldest_xmin(&self) -> TransactionId {
        self.horizon.oldest_xmin()
    }

    /// The first xid that must not be frozen.
    #[must_use]
    pub fn freeze_limit(&self) -> TransactionId {
        self.horizon.freeze_limit()
    }

    /// The relation's current `relfrozenxid`.
    #[must_use]
    pub fn relfrozenxid(&self) -> TransactionId {
        self.relfrozenxid
    }

    /// The underlying MVCC horizon.
    #[must_use]
    pub fn freeze_horizon(&self) -> &FreezeHorizon {
        &self.horizon
    }

    /// Returns `true` when `xid` may be frozen under this horizon.
    #[must_use]
    pub fn can_freeze(&self, xid: TransactionId) -> bool {
        self.horizon.can_freeze(xid)
    }

    /// Returns the age of `relfrozenxid` at `now`, for wraparound protection.
    #[must_use]
    pub fn xid_age(&self, now: TransactionId) -> u32 {
        xid_age(self.relfrozenxid, now)
    }

    /// Returns `true` when `relfrozenxid` is within `max_age` of wrapping and a
    /// forced (anti-wraparound) vacuum is required.
    #[must_use]
    pub fn wraparound_protection_needed(&self, now: TransactionId, max_age: u32) -> bool {
        self.xid_age(now) >= max_age
    }

    /// Advances `relfrozenxid` to the oldest xid still stored in a tuple.
    ///
    /// `oldest_unfrozen` is the smallest xmin of any tuple that survived the
    /// pass and was not frozen; when every tuple was frozen or removed the
    /// caller passes `None` and the horizon's oldest xmin becomes the bound.
    /// Returns `true` when the value moved forward.
    pub fn advance(&mut self, oldest_unfrozen: Option<TransactionId>) -> bool {
        let candidate = oldest_unfrozen.unwrap_or_else(|| self.horizon.oldest_xmin());
        if candidate.is_special() {
            return false;
        }
        if self.relfrozenxid == TransactionId::INVALID || self.relfrozenxid.is_older_than(candidate)
        {
            self.relfrozenxid = candidate;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::{VacuumHorizon, xid_age};
    use rusty_mvcc::TransactionId;

    fn xid(raw: u32) -> TransactionId {
        TransactionId::from_u32(raw)
    }

    #[test]
    fn age_counts_forward_and_wraps() {
        assert_eq!(xid_age(xid(10), xid(15)), 5);
        assert_eq!(xid_age(TransactionId::MAX, xid(2)), 3);
    }

    #[test]
    fn horizon_limits_freezing() {
        let horizon = VacuumHorizon::new(xid(1000), 100, xid(1));
        assert_eq!(horizon.freeze_limit(), xid(900));
        assert!(horizon.can_freeze(xid(10)));
        assert!(!horizon.can_freeze(xid(950)));
    }

    #[test]
    fn relfrozenxid_advances_forward_only() {
        let mut horizon = VacuumHorizon::new(xid(1000), 100, xid(1));
        assert!(horizon.advance(Some(xid(400))));
        assert_eq!(horizon.relfrozenxid(), xid(400));
        assert!(!horizon.advance(Some(xid(300))), "must never move backward");
        assert_eq!(horizon.relfrozenxid(), xid(400));
        assert!(horizon.advance(Some(xid(600))));
        assert_eq!(horizon.relfrozenxid(), xid(600));
    }

    #[test]
    fn advance_without_unfrozen_tuples_uses_oldest_xmin() {
        let mut horizon = VacuumHorizon::new(xid(1000), 100, xid(1));
        assert!(horizon.advance(None));
        assert_eq!(horizon.relfrozenxid(), xid(1000));
    }

    #[test]
    fn advance_ignores_special_candidates() {
        let mut horizon = VacuumHorizon::new(xid(1000), 100, xid(1));
        assert!(!horizon.advance(Some(TransactionId::FROZEN)));
        assert_eq!(horizon.relfrozenxid(), xid(1));
    }

    #[test]
    fn wraparound_protection_uses_the_configured_max_age() {
        let horizon = VacuumHorizon::new(xid(1000), 100, xid(10));
        assert!(horizon.wraparound_protection_needed(xid(110), 100));
        assert!(!horizon.wraparound_protection_needed(xid(110), 101));
        assert_eq!(horizon.xid_age(xid(110)), 100);
    }
}
