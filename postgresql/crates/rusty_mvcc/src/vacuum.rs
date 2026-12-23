//! Vacuum foundations: freeze horizons, freeze planning, xid age and
//! accounting.
//!
//! Vacuum may freeze a tuple once its inserting transaction is older than the
//! freeze horizon. Age is measured with wrapping arithmetic, exactly like
//! PostgreSQL's `TransactionIdAge`, so a horizon just past the wrap point
//! still works.
//!
//! [`FreezePlan`] combines the oldest xmin held by live snapshots with
//! `relfrozenxid`-style per-relation inputs, producing the list of relations a
//! vacuum pass should process and the cutoff below which tuples may freeze.

use crate::multixact::MultiXactId;
use crate::snapshot_registry::SnapshotRegistry;
use crate::xid::TransactionId;

/// The xid window below which tuples may be frozen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FreezeHorizon {
    oldest_xmin: TransactionId,
    freeze_limit: TransactionId,
}

impl FreezeHorizon {
    /// Builds a horizon from explicit bounds.
    ///
    /// Ids that precede `freeze_limit` are eligible for freezing; ids at or
    /// after it are not.
    #[must_use]
    pub fn new(oldest_xmin: TransactionId, freeze_limit: TransactionId) -> Self {
        Self {
            oldest_xmin,
            freeze_limit,
        }
    }

    /// Builds a horizon from the oldest visible xid and a freeze age.
    ///
    /// `freeze_limit` is `oldest_xmin - freeze_min_age` (wrapping). If that
    /// lands on a reserved id it is raised to [`TransactionId::FIRST_NORMAL`]
    /// so comparisons stay meaningful.
    #[must_use]
    pub fn from_age(oldest_xmin: TransactionId, freeze_min_age: u32) -> Self {
        let raw = oldest_xmin.as_u32().wrapping_sub(freeze_min_age);
        let limit = TransactionId::from_u32(raw);
        let freeze_limit = if limit.is_normal() {
            limit
        } else {
            TransactionId::FIRST_NORMAL
        };
        Self::new(oldest_xmin, freeze_limit)
    }

    /// The oldest xid still visible to any snapshot.
    #[must_use]
    pub fn oldest_xmin(&self) -> TransactionId {
        self.oldest_xmin
    }

    /// The first xid that must not be frozen.
    #[must_use]
    pub fn freeze_limit(&self) -> TransactionId {
        self.freeze_limit
    }

    /// Returns `true` when `xid` may be frozen under this horizon.
    #[must_use]
    pub fn can_freeze(&self, xid: TransactionId) -> bool {
        can_freeze(xid, self)
    }
}

/// Returns `true` when `xid` may be frozen under `horizon`.
///
/// Invalid and already-frozen ids return `false`; every other id older than
/// the horizon's freeze limit returns `true`.
#[must_use]
pub fn can_freeze(xid: TransactionId, horizon: &FreezeHorizon) -> bool {
    if !xid.is_valid() || xid == TransactionId::FROZEN {
        return false;
    }
    xid.is_older_than(horizon.freeze_limit)
}

/// Returns how many transaction ids have elapsed from `xid` to `now`.
///
/// The subtraction wraps, so the result stays correct across the 32-bit wrap
/// point as long as the two ids are less than 2^31 apart.
#[must_use]
pub fn xid_age(xid: TransactionId, now: TransactionId) -> u32 {
    now.as_u32().wrapping_sub(xid.as_u32())
}

/// Per-relation horizon inputs, mirroring `pg_class.relfrozenxid` and
/// `pg_class.relminmxid`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelationFrozenXid {
    /// Relation identifier.
    pub relation: u32,
    /// Oldest xid that may still appear in the relation.
    pub relfrozenxid: TransactionId,
    /// Oldest multixact that may still appear in the relation.
    pub relminmxid: MultiXactId,
}

impl RelationFrozenXid {
    /// Creates the input for one relation.
    #[must_use]
    pub const fn new(relation: u32, relfrozenxid: TransactionId, relminmxid: MultiXactId) -> Self {
        Self {
            relation,
            relfrozenxid,
            relminmxid,
        }
    }
}

/// Work produced for a vacuum pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreezePlan {
    /// Relations that need a freeze pass, in input order.
    pub tables: Vec<u32>,
    /// Whether the aggressive cutoff (the oldest xmin itself) is in use.
    pub aggressive: bool,
    /// The normal freeze horizon.
    pub horizon: FreezeHorizon,
    /// Tuples with an xid older than this may be frozen.
    pub cutoff_xid: TransactionId,
}

impl FreezePlan {
    /// Computes a plan from live snapshots and relation horizons.
    ///
    /// Returns `None` when no snapshot is registered, because there is no
    /// horizon to plan against.
    #[must_use]
    pub fn compute(
        registry: &SnapshotRegistry,
        relations: &[RelationFrozenXid],
        freeze_min_age: u32,
        aggressive_age: u32,
    ) -> Option<Self> {
        let oldest_xmin = registry.oldest_xmin()?;
        Some(Self::compute_from(
            oldest_xmin,
            relations,
            freeze_min_age,
            aggressive_age,
        ))
    }

    /// Computes a plan from an explicit oldest xmin.
    #[must_use]
    pub fn compute_from(
        oldest_xmin: TransactionId,
        relations: &[RelationFrozenXid],
        freeze_min_age: u32,
        aggressive_age: u32,
    ) -> Self {
        let horizon = FreezeHorizon::from_age(oldest_xmin, freeze_min_age);
        let aggressive_horizon = FreezeHorizon::from_age(oldest_xmin, aggressive_age);
        let aggressive = relations.iter().any(|relation| {
            relation
                .relfrozenxid
                .is_older_than(aggressive_horizon.freeze_limit())
        });
        let cutoff_xid = if aggressive {
            oldest_xmin
        } else {
            horizon.freeze_limit()
        };
        let tables = relations
            .iter()
            .filter(|relation| relation.relfrozenxid.is_older_than(cutoff_xid))
            .map(|relation| relation.relation)
            .collect();
        Self {
            tables,
            aggressive,
            horizon,
            cutoff_xid,
        }
    }

    /// Returns `true` when `relation` is listed in this plan.
    #[must_use]
    pub fn needs_freeze(&self, relation: u32) -> bool {
        self.tables.contains(&relation)
    }
}

/// Counters collected by a vacuum pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VacuumStats {
    /// Heap pages examined.
    pub pages_scanned: u64,
    /// Heap tuples examined.
    pub tuples_scanned: u64,
    /// Tuples whose xmin was frozen.
    pub tuples_frozen: u64,
    /// Dead tuples removed.
    pub tuples_removed: u64,
    /// Dead line pointers pruned.
    pub dead_item_ids_pruned: u64,
    /// Whether the oldest-xmin horizon moved forward.
    pub horizon_advanced: bool,
}

impl VacuumStats {
    /// Creates zeroed counters.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one frozen tuple.
    pub fn record_frozen(&mut self) {
        self.tuples_frozen += 1;
    }

    /// Records one removed tuple.
    pub fn record_removed(&mut self) {
        self.tuples_removed += 1;
    }

    /// Adds another pass's counters into this one.
    pub fn merge(&mut self, other: &Self) {
        self.pages_scanned += other.pages_scanned;
        self.tuples_scanned += other.tuples_scanned;
        self.tuples_frozen += other.tuples_frozen;
        self.tuples_removed += other.tuples_removed;
        self.dead_item_ids_pruned += other.dead_item_ids_pruned;
        self.horizon_advanced |= other.horizon_advanced;
    }
}

#[cfg(test)]
mod tests {
    use super::{FreezeHorizon, FreezePlan, RelationFrozenXid, VacuumStats, can_freeze, xid_age};
    use crate::multixact::MultiXactId;
    use crate::snapshot::Snapshot;
    use crate::snapshot_registry::SnapshotRegistry;
    use crate::xid::{CommandId, TransactionId};

    fn xid(raw: u32) -> TransactionId {
        TransactionId::from_u32(raw)
    }

    #[test]
    fn xid_age_counts_forward() {
        assert_eq!(xid_age(xid(10), xid(15)), 5);
        assert_eq!(xid_age(xid(10), xid(10)), 0);
    }

    #[test]
    fn xid_age_wraps() {
        assert_eq!(xid_age(TransactionId::MAX, xid(2)), 3);
    }

    #[test]
    fn can_freeze_below_the_limit() {
        let horizon = FreezeHorizon::new(xid(1000), xid(100));
        assert!(can_freeze(xid(10), &horizon));
        assert!(can_freeze(xid(99), &horizon));
        assert!(horizon.can_freeze(xid(99)));
    }

    #[test]
    fn cannot_freeze_at_or_above_the_limit() {
        let horizon = FreezeHorizon::new(xid(1000), xid(100));
        assert!(!can_freeze(xid(100), &horizon));
        assert!(!can_freeze(xid(101), &horizon));
    }

    #[test]
    fn invalid_and_frozen_ids_are_not_freezable() {
        let horizon = FreezeHorizon::new(xid(1000), xid(100));
        assert!(!can_freeze(TransactionId::INVALID, &horizon));
        assert!(!can_freeze(TransactionId::FROZEN, &horizon));
    }

    #[test]
    fn horizon_from_age_subtracts_wrapping() {
        let horizon = FreezeHorizon::from_age(xid(1000), 100);
        assert_eq!(horizon.oldest_xmin(), xid(1000));
        assert_eq!(horizon.freeze_limit(), xid(900));

        let wrapped = FreezeHorizon::from_age(xid(50), 100);
        assert_eq!(
            wrapped.freeze_limit(),
            TransactionId::from_u32(50u32.wrapping_sub(100))
        );
    }

    #[test]
    fn freeze_plan_uses_a_long_lived_snapshot() {
        let registry = SnapshotRegistry::new();
        let _guard = registry.register(Snapshot::new(
            xid(100),
            xid(200),
            Vec::new(),
            CommandId::FIRST,
        ));
        let relations = [
            RelationFrozenXid::new(1, xid(50), MultiXactId::INVALID),
            RelationFrozenXid::new(2, xid(150), MultiXactId::INVALID),
        ];
        let plan = FreezePlan::compute(&registry, &relations, 10, 40).unwrap();
        assert_eq!(plan.horizon.oldest_xmin(), xid(100));
        assert_eq!(plan.horizon.freeze_limit(), xid(90));
        assert!(plan.aggressive, "xid 50 is older than the aggressive limit");
        assert_eq!(plan.cutoff_xid, xid(100));
        assert_eq!(plan.tables, vec![1]);
        assert!(plan.needs_freeze(1));
        assert!(!plan.needs_freeze(2));
    }

    #[test]
    fn freeze_plan_stays_non_aggressive_when_relations_are_recent() {
        let relations = [RelationFrozenXid::new(7, xid(80), MultiXactId::INVALID)];
        let plan = FreezePlan::compute_from(xid(100), &relations, 10, 40);
        assert!(!plan.aggressive);
        assert_eq!(plan.cutoff_xid, xid(90));
        assert_eq!(plan.tables, vec![7]);
    }

    #[test]
    fn freeze_plan_without_snapshots_is_empty() {
        assert!(FreezePlan::compute(&SnapshotRegistry::new(), &[], 10, 40).is_none());
    }

    #[test]
    fn vacuum_stats_accumulate() {
        let mut stats = VacuumStats::new();
        stats.pages_scanned = 3;
        stats.tuples_scanned = 10;
        stats.record_frozen();
        stats.record_frozen();
        stats.record_removed();
        assert_eq!(stats.tuples_frozen, 2);
        assert_eq!(stats.tuples_removed, 1);

        let mut other = VacuumStats::new();
        other.pages_scanned = 2;
        other.tuples_frozen = 5;
        other.horizon_advanced = true;
        stats.merge(&other);
        assert_eq!(stats.pages_scanned, 5);
        assert_eq!(stats.tuples_frozen, 7);
        assert!(stats.horizon_advanced);
    }
}
