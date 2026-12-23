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

#[cfg(test)]
mod tests {
    use super::ReplicationSlots;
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
}
