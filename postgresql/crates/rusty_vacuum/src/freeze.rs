//! Freeze planning and catalog updates for `relfrozenxid` / `relminmxid`.
//!
//! [`plan_freezing`] takes the live-snapshot registry from [`rusty_mvcc`] and
//! the per-relation `relfrozenxid`/`relminmxid` inputs, and returns one
//! [`TableFreezePlan`] per relation that the MVCC freeze planner selected. A
//! plan carries the cutoff xid, whether the aggressive cutoff is in use, and
//! the horizon the vacuum driver should run with.
//!
//! The catalog is written through [`FreezeCatalog`], which the server
//! implements over its relation catalog. Updates only ever move forward:
//! a `relfrozenxid` or `relminmxid` that would go backward is ignored.

use std::collections::BTreeMap;

use rusty_mvcc::{
    FreezePlan as MvccFreezePlan, MultiXactId, RelationFrozenXid, SnapshotRegistry, TransactionId,
};

use crate::driver::VacuumOptions;
use crate::error::VacuumError;

/// Writes the per-relation freeze bounds to the catalog.
///
/// The server implements this over its `pg_class`-style relation entries.
pub trait FreezeCatalog {
    /// Returns the stored `relfrozenxid`, if the relation is known.
    fn relfrozenxid(&self, relation: u32) -> Option<TransactionId>;

    /// Returns the stored `relminmxid`, if the relation is known.
    fn relminmxid(&self, relation: u32) -> Option<MultiXactId>;

    /// Stores a new `relfrozenxid`.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError`] when the catalog write fails.
    fn set_relfrozenxid(
        &mut self,
        relation: u32,
        relfrozenxid: TransactionId,
    ) -> Result<(), VacuumError>;

    /// Stores a new `relminmxid`.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError`] when the catalog write fails.
    fn set_relminmxid(&mut self, relation: u32, relminmxid: MultiXactId)
    -> Result<(), VacuumError>;
}

/// An in-memory [`FreezeCatalog`] for tests and standalone callers.
#[derive(Debug, Clone, Default)]
pub struct MemoryFreezeCatalog {
    entries: BTreeMap<u32, (TransactionId, MultiXactId)>,
}

impl MemoryFreezeCatalog {
    /// Creates an empty catalog.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the bounds of `relation`.
    pub fn insert(&mut self, relation: u32, relfrozenxid: TransactionId, relminmxid: MultiXactId) {
        self.entries.insert(relation, (relfrozenxid, relminmxid));
    }

    /// Number of relations in the catalog.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when the catalog holds no relation.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl FreezeCatalog for MemoryFreezeCatalog {
    fn relfrozenxid(&self, relation: u32) -> Option<TransactionId> {
        self.entries.get(&relation).map(|entry| entry.0)
    }

    fn relminmxid(&self, relation: u32) -> Option<MultiXactId> {
        self.entries.get(&relation).map(|entry| entry.1)
    }

    fn set_relfrozenxid(
        &mut self,
        relation: u32,
        relfrozenxid: TransactionId,
    ) -> Result<(), VacuumError> {
        self.entries
            .entry(relation)
            .or_insert((TransactionId::INVALID, MultiXactId::INVALID))
            .0 = relfrozenxid;
        Ok(())
    }

    fn set_relminmxid(
        &mut self,
        relation: u32,
        relminmxid: MultiXactId,
    ) -> Result<(), VacuumError> {
        self.entries
            .entry(relation)
            .or_insert((TransactionId::INVALID, MultiXactId::INVALID))
            .1 = relminmxid;
        Ok(())
    }
}

/// One table's freeze plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableFreezePlan {
    /// Relation identifier.
    pub relation: u32,
    /// The relation's `relfrozenxid` before the pass.
    pub relfrozenxid: TransactionId,
    /// The relation's `relminmxid` before the pass.
    pub relminmxid: MultiXactId,
    /// Oldest xmin any live snapshot can see.
    pub oldest_xmin: TransactionId,
    /// Tuples with an xid older than this may be frozen.
    pub cutoff_xid: TransactionId,
    /// Whether the aggressive cutoff (the oldest xmin itself) is in use.
    pub aggressive: bool,
}

impl TableFreezePlan {
    /// Builds vacuum options that drive this plan.
    #[must_use]
    pub fn vacuum_options(&self, freeze_min_age: u32) -> VacuumOptions {
        VacuumOptions::default()
            .with_freeze_min_age(freeze_min_age)
            .with_relfrozenxid(self.relfrozenxid)
            .with_aggressive_freeze(self.aggressive)
    }

    /// Writes the relation's new freeze bounds to `catalog`.
    ///
    /// Values never move backward: a bound older than the stored one is
    /// ignored.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError`] when a catalog write fails.
    pub fn apply(
        &self,
        catalog: &mut dyn FreezeCatalog,
        relfrozenxid: TransactionId,
        relminmxid: MultiXactId,
    ) -> Result<FreezeUpdate, VacuumError> {
        let current_xid = catalog
            .relfrozenxid(self.relation)
            .unwrap_or(TransactionId::INVALID);
        let target_xid =
            if current_xid == TransactionId::INVALID || current_xid.is_older_than(relfrozenxid) {
                relfrozenxid
            } else {
                current_xid
            };
        let xid_advanced = target_xid != current_xid;
        if xid_advanced {
            catalog.set_relfrozenxid(self.relation, target_xid)?;
        }

        let current_mxid = catalog
            .relminmxid(self.relation)
            .unwrap_or(MultiXactId::INVALID);
        let target_mxid = if current_mxid.is_older_than(relminmxid) {
            relminmxid
        } else {
            current_mxid
        };
        let mxid_advanced = target_mxid != current_mxid;
        if mxid_advanced {
            catalog.set_relminmxid(self.relation, target_mxid)?;
        }

        Ok(FreezeUpdate {
            relation: self.relation,
            relfrozenxid: target_xid,
            relminmxid: target_mxid,
            xid_advanced,
            mxid_advanced,
        })
    }
}

/// What [`TableFreezePlan::apply`] changed in the catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FreezeUpdate {
    /// Relation that was updated.
    pub relation: u32,
    /// Stored `relfrozenxid` after the update.
    pub relfrozenxid: TransactionId,
    /// Stored `relminmxid` after the update.
    pub relminmxid: MultiXactId,
    /// Whether `relfrozenxid` moved forward.
    pub xid_advanced: bool,
    /// Whether `relminmxid` moved forward.
    pub mxid_advanced: bool,
}

/// Computes per-table freeze plans from the snapshot registry.
///
/// Returns `None` when no snapshot is registered, because no horizon can be
/// derived. `aggressive_age` selects the age at which the aggressive cutoff is
/// used.
#[must_use]
pub fn plan_freezing(
    registry: &SnapshotRegistry,
    relations: &[RelationFrozenXid],
    freeze_min_age: u32,
    aggressive_age: u32,
) -> Option<Vec<TableFreezePlan>> {
    let plan = MvccFreezePlan::compute(registry, relations, freeze_min_age, aggressive_age)?;
    Some(
        relations
            .iter()
            .filter(|relation| plan.needs_freeze(relation.relation))
            .map(|relation| TableFreezePlan {
                relation: relation.relation,
                relfrozenxid: relation.relfrozenxid,
                relminmxid: relation.relminmxid,
                oldest_xmin: plan.horizon.oldest_xmin(),
                cutoff_xid: plan.cutoff_xid,
                aggressive: plan.aggressive,
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::{FreezeCatalog, MemoryFreezeCatalog, TableFreezePlan, plan_freezing};
    use crate::error::VacuumError;
    use rusty_mvcc::{
        CommandId, MultiXactId, RelationFrozenXid, Snapshot, SnapshotRegistry, TransactionId,
    };

    fn xid(raw: u32) -> TransactionId {
        TransactionId::from_u32(raw)
    }

    fn mxid(raw: u32) -> MultiXactId {
        MultiXactId::from_u32(raw)
    }

    fn snapshot(xmin: u32, xmax: u32) -> Snapshot {
        Snapshot::new(xid(xmin), xid(xmax), Vec::new(), CommandId::FIRST)
    }

    #[test]
    fn plan_uses_the_snapshot_registry() {
        let registry = SnapshotRegistry::new();
        let _a = registry.register(snapshot(50, 60));
        let _b = registry.register(snapshot(10, 70));
        let relations = [
            RelationFrozenXid::new(1, xid(5), mxid(1)),
            RelationFrozenXid::new(2, xid(100), mxid(2)),
        ];
        let plans = plan_freezing(&registry, &relations, 0, 5).unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].relation, 1);
        assert_eq!(plans[0].oldest_xmin, xid(10));
        assert_eq!(plans[0].cutoff_xid, xid(10));
        assert!(!plans[0].aggressive);
    }

    #[test]
    fn plan_becomes_aggressive_for_very_old_relations() {
        let registry = SnapshotRegistry::new();
        let _a = registry.register(snapshot(1000, 2000));
        let relations = [RelationFrozenXid::new(7, xid(1), mxid(3))];
        let plans = plan_freezing(&registry, &relations, 50, 100).unwrap();
        assert_eq!(plans.len(), 1);
        assert!(plans[0].aggressive);
        assert_eq!(plans[0].cutoff_xid, xid(1000));
        assert_eq!(plans[0].relminmxid, mxid(3));
    }

    #[test]
    fn empty_registry_plans_nothing() {
        let registry = SnapshotRegistry::new();
        let relations = [RelationFrozenXid::new(1, xid(1), mxid(1))];
        assert!(plan_freezing(&registry, &relations, 0, 0).is_none());
    }

    #[test]
    fn catalog_updates_only_move_forward() {
        let mut catalog = MemoryFreezeCatalog::new();
        catalog.insert(1, xid(500), mxid(5));
        let plan = TableFreezePlan {
            relation: 1,
            relfrozenxid: xid(400),
            relminmxid: mxid(3),
            oldest_xmin: xid(900),
            cutoff_xid: xid(900),
            aggressive: false,
        };
        let update = plan.apply(&mut catalog, xid(400), mxid(3)).unwrap();
        assert!(!update.xid_advanced);
        assert!(!update.mxid_advanced);
        assert_eq!(update.relfrozenxid, xid(500));
        assert_eq!(update.relminmxid, mxid(5));

        let update = plan.apply(&mut catalog, xid(600), mxid(7)).unwrap();
        assert!(update.xid_advanced);
        assert!(update.mxid_advanced);
        assert_eq!(catalog.relfrozenxid(1), Some(xid(600)));
        assert_eq!(catalog.relminmxid(1), Some(mxid(7)));
    }

    #[test]
    fn multixact_bound_advances_across_wraparound() {
        let mut catalog = MemoryFreezeCatalog::new();
        let near_wrap = MultiXactId::from_u32(u32::MAX - 9);
        catalog.insert(1, xid(500), near_wrap);
        let plan = TableFreezePlan {
            relation: 1,
            relfrozenxid: xid(500),
            relminmxid: mxid(4),
            oldest_xmin: xid(900),
            cutoff_xid: xid(900),
            aggressive: false,
        };
        let update = plan.apply(&mut catalog, xid(500), mxid(4)).unwrap();
        assert!(update.mxid_advanced);
        assert_eq!(catalog.relminmxid(1), Some(mxid(4)));

        // A bound from before the wrap must not move the catalog backward.
        let mut catalog = MemoryFreezeCatalog::new();
        catalog.insert(1, xid(500), mxid(4));
        let update = plan.apply(&mut catalog, xid(500), near_wrap).unwrap();
        assert!(!update.mxid_advanced);
        assert_eq!(catalog.relminmxid(1), Some(mxid(4)));
    }

    #[test]
    fn memory_catalog_roundtrips_bounds() {
        let mut catalog = MemoryFreezeCatalog::new();
        assert!(catalog.is_empty());
        assert_eq!(catalog.relfrozenxid(3), None);
        assert_eq!(catalog.relminmxid(3), None);
        catalog.set_relfrozenxid(3, xid(9)).unwrap();
        catalog.set_relminmxid(3, mxid(2)).unwrap();
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog.relfrozenxid(3), Some(xid(9)));
        assert_eq!(catalog.relminmxid(3), Some(mxid(2)));
    }

    #[test]
    fn vacuum_options_follow_the_plan() {
        let plan = TableFreezePlan {
            relation: 1,
            relfrozenxid: xid(20),
            relminmxid: mxid(0),
            oldest_xmin: xid(100),
            cutoff_xid: xid(100),
            aggressive: true,
        };
        let options = plan.vacuum_options(7);
        assert_eq!(options.freeze_min_age, 7);
        assert_eq!(options.relfrozenxid, xid(20));
        assert!(options.aggressive_freeze);
    }

    #[test]
    fn a_failing_catalog_write_is_reported() {
        struct Failing;
        impl FreezeCatalog for Failing {
            fn relfrozenxid(&self, _relation: u32) -> Option<TransactionId> {
                None
            }
            fn relminmxid(&self, _relation: u32) -> Option<MultiXactId> {
                None
            }
            fn set_relfrozenxid(
                &mut self,
                _relation: u32,
                _relfrozenxid: TransactionId,
            ) -> Result<(), VacuumError> {
                Err(VacuumError::Config("catalog is read-only".into()))
            }
            fn set_relminmxid(
                &mut self,
                _relation: u32,
                _relminmxid: MultiXactId,
            ) -> Result<(), VacuumError> {
                Ok(())
            }
        }
        let plan = TableFreezePlan {
            relation: 1,
            relfrozenxid: xid(1),
            relminmxid: mxid(0),
            oldest_xmin: xid(10),
            cutoff_xid: xid(10),
            aggressive: false,
        };
        let mut catalog = Failing;
        assert!(matches!(
            plan.apply(&mut catalog, xid(2), mxid(1)),
            Err(VacuumError::Config(_))
        ));
    }
}
