//! WAL retention for replication slots.
//!
//! A replication slot pins the WAL from its `restart_lsn` onwards: a standby
//! that has not consumed a segment yet may still need it.  Recycling must stop
//! at the oldest slot, so [`ReplicationSlots::retained_segments`] reports every
//! segment from that point through the current end of WAL.

use std::collections::BTreeMap;

use crate::lsn::Lsn;
use crate::segment::SegmentNaming;

/// A named replication slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplicationSlot {
    /// Slot name.
    pub name: String,
    /// Oldest LSN the consumer may still need.
    pub restart_lsn: Lsn,
}

/// The set of replication slots known to the WAL reclaimer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplicationSlots {
    slots: BTreeMap<String, Lsn>,
}

impl ReplicationSlots {
    /// Creates an empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates or updates a slot.
    pub fn upsert(&mut self, name: impl Into<String>, restart_lsn: Lsn) -> Option<Lsn> {
        self.slots.insert(name.into(), restart_lsn)
    }

    /// Removes a slot, returning its old restart LSN.
    pub fn remove(&mut self, name: &str) -> Option<Lsn> {
        self.slots.remove(name)
    }

    /// A slot's restart LSN.
    pub fn get(&self, name: &str) -> Option<Lsn> {
        self.slots.get(name).copied()
    }

    /// Number of slots.
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// Whether there are no slots.
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Iterates over slots in name order.
    pub fn iter(&self) -> impl Iterator<Item = ReplicationSlot> + '_ {
        self.slots
            .iter()
            .map(|(name, restart_lsn)| ReplicationSlot {
                name: name.clone(),
                restart_lsn: *restart_lsn,
            })
    }

    /// The oldest restart LSN across all slots.
    pub fn min_restart_lsn(&self) -> Option<Lsn> {
        self.slots.values().copied().min()
    }

    /// The first segment that must be retained, if any slot exists.
    pub fn retained_from(&self, naming: &SegmentNaming) -> Option<u64> {
        self.min_restart_lsn().map(|lsn| naming.segment_number(lsn))
    }

    /// Segments from the oldest slot through `through`, inclusive.
    pub fn retained_segments(&self, naming: &SegmentNaming, through: u64) -> Vec<u64> {
        let Some(first) = self.retained_from(naming) else {
            return Vec::new();
        };
        if first > through {
            return Vec::new();
        }
        (first..=through).collect()
    }

    /// Whether `segment` may be recycled without breaking a slot.
    pub fn can_recycle(&self, naming: &SegmentNaming, segment: u64) -> bool {
        match self.retained_from(naming) {
            Some(first) => segment < first,
            None => true,
        }
    }
}

/// Retention combining `wal_keep_size` with replication slots.
///
/// `wal_keep_size` keeps at least that many bytes of the most recent WAL;
/// slots may pin older segments.  The effective floor is the older of the two.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetentionPolicy {
    wal_keep_size: u64,
    slots: ReplicationSlots,
}

impl RetentionPolicy {
    /// Creates a policy with a `wal_keep_size` minimum.
    pub fn new(wal_keep_size: u64) -> Self {
        Self {
            wal_keep_size,
            slots: ReplicationSlots::new(),
        }
    }

    /// Attaches replication slots.
    pub fn with_slots(mut self, slots: ReplicationSlots) -> Self {
        self.slots = slots;
        self
    }

    /// The configured `wal_keep_size`.
    pub fn wal_keep_size(&self) -> u64 {
        self.wal_keep_size
    }

    /// Changes `wal_keep_size`.
    pub fn set_wal_keep_size(&mut self, wal_keep_size: u64) {
        self.wal_keep_size = wal_keep_size;
    }

    /// The replication slots.
    pub fn slots(&self) -> &ReplicationSlots {
        &self.slots
    }

    /// Mutable access to the replication slots.
    pub fn slots_mut(&mut self) -> &mut ReplicationSlots {
        &mut self.slots
    }

    /// Replaces the replication slots.
    pub fn set_slots(&mut self, slots: ReplicationSlots) {
        self.slots = slots;
    }

    /// The oldest LSN the keep-size rule retains.
    pub fn keep_start(&self, current_lsn: Lsn) -> Lsn {
        Lsn::new(current_lsn.as_u64().saturating_sub(self.wal_keep_size))
    }

    /// The oldest LSN that must be retained, if anything is pinned.
    pub fn min_retained_lsn(&self, current_lsn: Lsn) -> Option<Lsn> {
        let slot = self.slots.min_restart_lsn();
        if self.wal_keep_size == 0 {
            return slot;
        }
        let keep = self.keep_start(current_lsn);
        Some(slot.map_or(keep, |slot| slot.min(keep)))
    }

    /// First segment that must be retained.
    pub fn retained_from(&self, naming: &SegmentNaming, current_lsn: Lsn) -> Option<u64> {
        self.min_retained_lsn(current_lsn)
            .map(|lsn| naming.segment_number(lsn))
    }

    /// Segments retained through `through`, inclusive.
    pub fn retained_segments(
        &self,
        naming: &SegmentNaming,
        current_lsn: Lsn,
        through: u64,
    ) -> Vec<u64> {
        let Some(first) = self.retained_from(naming, current_lsn) else {
            return Vec::new();
        };
        if first > through {
            return Vec::new();
        }
        (first..=through).collect()
    }

    /// Whether `segment` may be recycled.
    pub fn can_recycle(&self, naming: &SegmentNaming, segment: u64, current_lsn: Lsn) -> bool {
        match self.retained_from(naming, current_lsn) {
            Some(first) => segment < first,
            None => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ReplicationSlots, RetentionPolicy};
    use crate::lsn::Lsn;
    use crate::segment::SegmentNaming;
    use crate::timeline::TimelineId;

    fn naming() -> SegmentNaming {
        SegmentNaming::new(TimelineId::FIRST, 64).unwrap()
    }

    #[test]
    fn no_slots_retain_nothing() {
        let slots = ReplicationSlots::new();
        assert!(slots.is_empty());
        assert_eq!(slots.min_restart_lsn(), None);
        assert_eq!(slots.retained_segments(&naming(), 10), Vec::<u64>::new());
        assert!(slots.can_recycle(&naming(), 0));
        assert!(slots.can_recycle(&naming(), 10));
    }

    #[test]
    fn oldest_slot_controls_retention() {
        let mut slots = ReplicationSlots::new();
        slots.upsert("standby_a", Lsn::new(128));
        slots.upsert("standby_b", Lsn::new(64));
        slots.upsert("standby_c", Lsn::new(256));
        assert_eq!(slots.len(), 3);
        assert_eq!(slots.min_restart_lsn(), Some(Lsn::new(64)));
        assert_eq!(slots.retained_from(&naming()), Some(1));
        assert_eq!(slots.retained_segments(&naming(), 4), vec![1, 2, 3, 4]);
        assert_eq!(slots.retained_segments(&naming(), 0), Vec::<u64>::new());
        assert!(slots.can_recycle(&naming(), 0));
        assert!(!slots.can_recycle(&naming(), 1));
        assert!(!slots.can_recycle(&naming(), 9));
        let listed: Vec<_> = slots.iter().map(|slot| slot.name).collect();
        assert_eq!(listed, ["standby_a", "standby_b", "standby_c"]);
    }

    #[test]
    fn updating_and_removing_slots_changes_retention() {
        let mut slots = ReplicationSlots::new();
        assert_eq!(slots.upsert("s", Lsn::new(10)), None);
        assert_eq!(slots.upsert("s", Lsn::new(100)), Some(Lsn::new(10)));
        assert_eq!(slots.get("s"), Some(Lsn::new(100)));
        assert_eq!(slots.remove("s"), Some(Lsn::new(100)));
        assert_eq!(slots.remove("s"), None);
        assert!(slots.can_recycle(&naming(), 1));
    }

    #[test]
    fn wal_keep_size_retains_recent_segments() {
        let policy = RetentionPolicy::new(200);
        let current = Lsn::new(1000);
        assert_eq!(policy.keep_start(current), Lsn::new(800));
        assert_eq!(policy.min_retained_lsn(current), Some(Lsn::new(800)));
        assert_eq!(policy.retained_from(&naming(), current), Some(12));
        assert_eq!(
            policy.retained_segments(&naming(), current, 14),
            vec![12, 13, 14]
        );
        assert!(policy.can_recycle(&naming(), 11, current));
        assert!(!policy.can_recycle(&naming(), 12, current));
    }

    #[test]
    fn slot_extends_retention_beyond_keep_size() {
        let mut slots = ReplicationSlots::new();
        slots.upsert("standby", Lsn::new(100));
        let policy = RetentionPolicy::new(64).with_slots(slots);
        let current = Lsn::new(1000);
        assert_eq!(policy.keep_start(current), Lsn::new(936));
        assert_eq!(policy.min_retained_lsn(current), Some(Lsn::new(100)));
        assert_eq!(policy.retained_from(&naming(), current), Some(1));
        assert!(!policy.can_recycle(&naming(), 1, current));
        assert!(!policy.can_recycle(&naming(), 20, current));
    }

    #[test]
    fn zero_keep_size_without_slots_recycles_everything() {
        let policy = RetentionPolicy::new(0);
        assert_eq!(policy.min_retained_lsn(Lsn::new(1000)), None);
        assert_eq!(
            policy.retained_segments(&naming(), Lsn::new(1000), 5),
            Vec::<u64>::new()
        );
        assert!(policy.can_recycle(&naming(), 5, Lsn::new(1000)));
    }

    #[test]
    fn keep_size_and_slots_expose_combined_listing() {
        let mut slots = ReplicationSlots::new();
        slots.upsert("a", Lsn::new(128));
        let mut policy = RetentionPolicy::new(128);
        policy.set_slots(slots);
        policy.set_wal_keep_size(128);
        let current = Lsn::new(512);
        assert_eq!(policy.wal_keep_size(), 128);
        assert_eq!(policy.slots().min_restart_lsn(), Some(Lsn::new(128)));
        assert_eq!(
            policy.retained_segments(&naming(), current, 8),
            vec![2, 3, 4, 5, 6, 7, 8]
        );
        policy.slots_mut().remove("a");
        assert_eq!(policy.retained_from(&naming(), current), Some(6));
    }

    #[test]
    fn slots_alone_control_retention_when_keep_size_is_zero() {
        let mut slots = ReplicationSlots::new();
        slots.upsert("s", Lsn::new(128));
        let policy = RetentionPolicy::new(0).with_slots(slots);
        assert_eq!(policy.min_retained_lsn(Lsn::new(1000)), Some(Lsn::new(128)));
        assert_eq!(policy.retained_from(&naming(), Lsn::new(1000)), Some(2));
        assert!(policy.can_recycle(&naming(), 1, Lsn::new(1000)));
        assert!(!policy.can_recycle(&naming(), 2, Lsn::new(1000)));
    }
}
